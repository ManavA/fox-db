//! Passwords in shell commands. A command is read as a shell reads it, in words; its options and
//! its name then say which word is a password.

use super::{placeholder, shell_variable, value_like};
use std::ops::Range;

/// Options whose value is a password for these commands. `true`: also as the next word, not only
/// joined to the option as in `-psecret`.
const TOOLS: &[(&str, &str, bool)] = &[
    ("mysql*", "-p", false),
    ("mariadb*", "-p", false),
    ("7z*", "-p", false),
    ("rar", "-p", false),
    ("rar", "-hp", false),
    ("unrar", "-p", false),
    ("mongo*", "-p", true),
    ("sshpass", "-p", true),
    ("login", "-p", true),
    ("useradd", "-p", true),
    ("security", "-p", true),
    ("security", "-w", true),
    ("ldap*", "-w", true),
    ("sqlcmd", "-P", true),
    ("bcp", "-P", true),
    ("isql", "-P", true),
    ("tsql", "-P", true),
    ("zip", "-P", true),
    ("unzip", "-P", true),
    ("ipmitool", "-P", true),
    ("redis-cli", "-a", true),
    ("snmp*", "-A", true),
    ("snmp*", "-X", true),
    ("openssl", "-k", true),
    ("openssl", "-K", true),
    ("ssh", "-pw", true),
    ("scp", "-pw", true),
    ("sftp", "-pw", true),
    ("plink", "-pw", true),
    ("pscp", "-pw", true),
    ("psftp", "-pw", true),
    ("putty", "-pw", true),
    ("kitty", "-pw", true),
];

/// Commands that take `-u NAME` or `-p` for something else.
const OTHER: &[&str] =
    &["docker", "podman", "nerdctl", "kubectl", "git", "cp", "rsync", "diff", "sort", "python", "python3", "ps", "patch", "tar", "ssh"];

/// The next word of a sentence that names an option: `zip -P for the old archive`.
const PROSE: &[&str] = &[
    "a", "an", "and", "as", "asks", "at", "because", "but", "by", "can", "does", "flag", "for", "from", "has", "if", "in", "instead", "is",
    "it", "means", "needs", "of", "on", "option", "or", "reads", "so", "takes", "that", "the", "then", "to", "wants", "when", "which",
    "will", "with",
];

/// Commands that read a password from their input.
const READERS: &[&str] = &["chpasswd", "passwd", "smbpasswd", "kinit", "cryptsetup"];

struct Word<'a> {
    at: usize,
    text: &'a str,
}

impl Word<'_> {
    /// The name of a command: without its folder, `.exe` and what quotes or brackets it.
    fn name(&self) -> String {
        let name = self.text.trim_matches(['"', '\'', '$', '(', ')', ',', '.', ':', '{', '[']);
        let name = name.rsplit(['/', '\\', ';']).next().unwrap_or(name).to_ascii_lowercase();
        name.strip_suffix(".exe").map(String::from).unwrap_or(name)
    }

    fn span(&self, from: usize) -> Range<usize> {
        self.at + from..self.at + self.text.len()
    }

    fn is_option(&self) -> bool {
        self.text.starts_with('-') && self.text.len() > 1
    }
}

/// The commands of a line, each with whether the one before is piped into it. Quoted text with a
/// space in it can be a command of its own and goes to `inner`.
fn commands<'a>(line: &'a str, base: usize, inner: &mut Vec<Range<usize>>) -> Vec<(bool, Vec<Word<'a>>)> {
    let bytes = line.as_bytes();
    let mut out = vec![(false, vec![])];
    let mut start: Option<usize> = None;
    let mut i = 0;
    while i <= bytes.len() {
        let c = bytes.get(i).copied().unwrap_or(b' ');
        let end = c.is_ascii_whitespace()
            || matches!(c, b'|' | b'\x60')
            || c == b';' && bytes.get(i + 1).is_none_or(u8::is_ascii_whitespace)
            || c == b'&' && bytes.get(i + 1) == Some(&b'&');
        if end {
            if let Some(from) = start.take() {
                let text = &line[from..i];
                let quoted = text.strip_prefix(['"', '\'']).and_then(|t| t.strip_suffix(['"', '\''])).filter(|t| t.starts_with('-'));
                let word = quoted.map_or(Word { at: base + from, text }, |text| Word { at: base + from + 1, text });
                out.last_mut().expect("a command").1.push(word);
            }
            if !c.is_ascii_whitespace() {
                let piped = c == b'|' && bytes.get(i + 1) != Some(&b'|');
                i += usize::from(c != b'\x60' && bytes.get(i + 1) == Some(&c));
                out.push((piped, vec![]));
            }
            i += 1;
            continue;
        }
        let from = *start.get_or_insert(i);
        // The apostrophe of `don't` opens nothing.
        let opens = matches!(c, b'"' | b'\'') && (from == i || bytes[from] == b'-' || !bytes[i - 1].is_ascii_alphabetic());
        if opens && let Some(close) = closing(&bytes[i + 1..], c) {
            let text = i + 1..i + 1 + close;
            if line[text.clone()].contains(' ') {
                inner.push(base + text.start..base + text.end);
            }
            i = text.end;
        }
        i += 1;
    }
    out
}

fn closing(rest: &[u8], quote: u8) -> Option<usize> {
    let mut i = 0;
    while i < rest.len() {
        match rest[i] {
            b'\\' if quote == b'"' => i += 1,
            c if c == quote => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

/// Whether a word names where the password is: a variable, after a name as in `root:$PW` or alone.
fn reference(word: &str) -> bool {
    let bare = word.trim_matches('"');
    let value =
        bare.split_once([':', '%']).filter(|(name, value)| !name.contains('$') && !value.is_empty()).map_or(bare, |(_, value)| value);
    let format = |s: &str| matches!(s.trim_matches(['"', '\'']), "%s" | "%s\\n" | "\\n" | "");
    [bare, value].into_iter().any(|v| shell_variable(v) || placeholder(v) || format(v) || v.starts_with("$(") && !v.contains("echo "))
        || PROSE.contains(&word)
}

/// A port, a published port or a folder.
fn port_or_path(value: &str) -> bool {
    let value = value.trim_matches(['"', '\'']);
    value.len() <= 5 && value.bytes().all(|b| b.is_ascii_digit())
        || value.contains(':') && value.bytes().all(|b| b.is_ascii_digit() || b == b':' || b == b'.')
        || value.starts_with(['/', '.', '~'])
}

fn matches_name(pattern: &str, name: &str) -> bool {
    pattern.strip_suffix('*').map_or(pattern == name, |start| name.starts_with(start))
}

/// Whether the option `word` is named for a password: `-storepass`, `--passphrase`.
fn password_option(word: &str) -> bool {
    let name = word.trim_start_matches('-').to_ascii_lowercase();
    word.starts_with('-')
        && ["pass", "password", "passwd", "passphrase"].iter().any(|end| name.ends_with(end))
        && !["bypass", "compass", "no-pass", "no-password"].iter().any(|other| name.ends_with(other))
}

fn in_command(words: &[Word], found: &mut Vec<Range<usize>>) {
    // `sudo -u app command`: the account is not the command's.
    let mut from = 0;
    while let Some(at) = words[from..].iter().position(|w| w.name() == "sudo") {
        from += at + 1;
        while words.get(from).is_some_and(Word::is_option) {
            from += if matches!(words[from].text, "-u" | "-g") { 2 } else { 1 };
        }
        from = from.min(words.len());
    }
    let words = &words[from..];
    let names: Vec<String> = words.iter().map(|w| if w.is_option() { String::new() } else { w.name() }).collect();
    let has = |name: &str| names.iter().any(|n| n == name);
    // An option belongs to the nearest command before it: `sshpass -e ssh -p 22`.
    let owner = |at: usize| {
        let command = |n: &&String| OTHER.contains(&n.as_str()) || TOOLS.iter().any(|t| matches_name(t.0, n));
        names[..at].iter().rev().find(command).map_or("", String::as_str)
    };
    let mut secret = |word: &Word, from: usize| {
        if !reference(&word.text[from..]) {
            found.push(word.span(from));
        }
    };
    let named_user = words.iter().enumerate().any(|(i, w)| {
        let next = words.get(i + 1).is_some_and(|next| !next.is_option());
        matches!(w.text, "-u" | "-U" | "-user" | "-username" | "--user" | "--username") && next
            || w.text.len() > 2 && w.text.starts_with("-u") && w.text.bytes().skip(1).all(|b| b.is_ascii_alphanumeric())
            || ["--user=", "--username=", "/u:"].iter().any(|start| w.text.starts_with(start))
    }) && (has("login") || !OTHER.iter().any(|name| has(name)));
    let known = names.iter().any(|n| TOOLS.iter().any(|t| matches_name(t.0, n)))
        || ["keytool", "jarsigner", "gpg", "usermod", "curl", "wget"].iter().any(|name| has(name));

    for (i, word) in words.iter().enumerate() {
        let next = words.get(i + 1);
        let plain = next.filter(|next| !next.is_option());
        if let Some((.., spaced)) = TOOLS.iter().find(|(name, option, _)| word.text == *option && matches_name(name, owner(i))) {
            if let Some(next) = next.filter(|next| *spaced || value_like(next.text.trim_matches(['"', '\'']))) {
                secret(next, 0);
            }
        } else if let Some((_, option, _)) = TOOLS.iter().find(|(name, option, _)| {
            *option != "-pw" && word.text.len() > option.len() && word.text.starts_with(option) && matches_name(name, owner(i))
        }) {
            let long = word.text.trim_start_matches('-').bytes().all(|b| b.is_ascii_lowercase()) && password_option(word.text);
            if long && plain.is_some() {
                secret(next.expect("a word"), 0);
            } else if !matches!(*option, "-k" | "-K" | "-a" | "-A" | "-X") || value_like(&word.text[option.len()..]) {
                secret(word, option.len());
            }
        } else if matches!(word.text, "-p" | "-P") && named_user {
            if let Some(next) = plain.filter(|next| !port_or_path(next.text)) {
                secret(next, 0);
            }
        } else if named_user && word.text.starts_with("/p:") {
            secret(word, 3);
        } else if password_option(word.text) {
            let sure = known || named_user || word.text.ends_with("storepass") || word.text.ends_with("keypass");
            let source = |w: &str| ["env:", "file:", "fd:", "pass:", "stdin"].iter().any(|start| w.starts_with(start));
            if let Some(next) = plain.filter(|next| !source(next.text) && (sure || value_like(next.text.trim_matches(['"', '\''])))) {
                secret(next, 0);
            }
        } else if matches!(word.text, "-U" | "--user" | "-u")
            && let Some(next) = next
            && let Some(at) = next.text.find(if has("lftp") { ',' } else { '%' }).filter(|_| word.text != "-u" || has("lftp"))
        {
            secret(next, at + 1);
        }
    }
    positional(words, &names, &mut secret);
}

/// Commands that take the password as a word at a fixed place.
fn positional(words: &[Word], names: &[String], secret: &mut impl FnMut(&Word, usize)) {
    for (i, name) in names.iter().enumerate() {
        let rest = &words[i + 1..];
        let args: Vec<&Word> = rest.iter().filter(|w| !w.is_option()).collect();
        let arg = |n: usize| args.get(n).copied();
        let follows = |word: &str| args.first().is_some_and(|w| w.text == word);
        let flags: String = rest.iter().take_while(|w| w.is_option()).map(|w| w.text).collect();
        let found = match name.as_str() {
            "htpasswd" if flags.contains('b') => arg(if flags.contains('n') { 1 } else { 2 }),
            "wpa_passphrase" => arg(1),
            "mkpasswd" => rest.iter().rposition(|w| w.text == "-m").map_or_else(|| arg(0), |_| arg(1)),
            "openssl" if follows("passwd") => arg(1),
            "vault" if follows("login") => arg(1).filter(|w| w.text.bytes().any(|b| b.is_ascii_digit())),
            "aws" if follows("configure") && arg(2).is_some_and(|w| w.text.contains("secret") || w.text.contains("token")) => arg(3),
            "rabbitmqctl" if follows("add_user") || follows("change_password") => arg(2),
            "net" if follows("user") && rest.iter().any(|w| w.text.trim_end_matches([':', ',', '.']).eq_ignore_ascii_case("/add")) => {
                arg(2)
            }
            "nmcli" => args.iter().position(|w| w.text == "password").and_then(|at| arg(at + 1)),
            _ => None,
        };
        if let Some(word) = found {
            secret(word, 0);
        }
        if name == "sqlplus"
            && let Some(login) = arg(0)
            && let Some(at) = login.text.find('/').filter(|at| *at > 0)
        {
            secret(login, at + 1);
        }
    }
}

/// Whether a command reads a password from its input.
fn reads_password(words: &[Word]) -> bool {
    let sudo = words.iter().position(|w| w.name() == "sudo");
    let first = words.iter().enumerate().skip(sudo.map_or(0, |at| at + 1)).find(|(_, w)| !w.is_option());
    first.is_some_and(|(_, w)| READERS.contains(&w.name().as_str()))
        || sudo.is_some_and(|at| words[at + 1..].iter().take_while(|w| w.is_option()).any(|w| w.text == "-S"))
        || words.iter().any(|w| {
            let word = w.text.trim_end_matches([':', ',', '.', ')', '"', '\'']);
            matches!(word, "--with-token" | "--passphrase-fd" | "stdin") || word.starts_with("--") && word.ends_with("-stdin")
        })
}

/// Every password that a shell command in `text` holds.
pub(super) fn command_secrets(text: &str) -> Vec<Range<usize>> {
    let mut found = vec![];
    let mut at = 0;
    let mut parts: Vec<Range<usize>> = vec![];
    for line in text.split_inclusive('\n') {
        parts.push(at..at + line.len());
        at += line.len();
    }
    while let Some(part) = parts.pop() {
        let commands = commands(&text[part.clone()], part.start, &mut parts);
        for (i, (piped, words)) in commands.iter().enumerate() {
            in_command(words, &mut found);
            let here = words.iter().position(|w| w.text.starts_with("<<<"));
            let reader = here.is_some() && words.iter().any(|w| READERS.contains(&w.name().as_str()));
            if !reader && !reads_password(words) {
                continue;
            }
            if *piped && let Some(echo) = commands[i - 1].1.iter().position(|w| matches!(w.name().as_str(), "echo" | "printf")) {
                let said = commands[i - 1].1[echo + 1..].iter().filter(|w| !w.is_option() && !reference(w.text));
                found.extend(said.map(|w| w.span(0)));
            }
            if let Some(here) = here {
                let word = if words[here].text.len() > 3 { Some((&words[here], 3)) } else { words.get(here + 1).map(|w| (w, 0)) };
                found.extend(word.filter(|(w, from)| !reference(&w.text[*from..])).map(|(w, from)| w.span(from)));
            }
        }
    }
    found
}

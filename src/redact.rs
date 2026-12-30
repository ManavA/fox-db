//! Best-effort secret redaction for text foxdb stores on purpose: memory notes, handoffs, subagent
//! reports and session digests.
use regex::Regex;
use std::net::IpAddr;
use std::sync::OnceLock;

fn patterns() -> &'static [Regex] {
    static P: OnceLock<Vec<Regex>> = OnceLock::new();
    P.get_or_init(|| {
        [
            r"-----BEGIN [A-Z ]*PRIVATE KEY(?: BLOCK)?-----[\s\S]*?(-----END [A-Z ]*PRIVATE KEY(?: BLOCK)?-----|$)",
            r"(?:AKIA|ASIA|ABIA|ACCA)[0-9A-Z]{16}",
            r"\bsk-[A-Za-z0-9_\-]{16,}",
            r"\b[sr]k_(live|test)_[A-Za-z0-9]{16,}",
            r"\bglpat-[A-Za-z0-9_\-]{20,}",
            r"\bgh[pousr]_[A-Za-z0-9]{20,}",
            r"\bxox[abprs]-[A-Za-z0-9\-]{10,}",
            r"\beyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}",
            r"(?i)\bbearer\s+[A-Za-z0-9._~+/=\-]{16,}",
            r"\b(?:github_pat_|npm_)[A-Za-z0-9_-]{16,}",
            r"\bAIza[A-Za-z0-9_-]{30,}",
            r"(?i)\b(?:https?|ftp|sftp|postgres(?:ql)?|mysql|redis|mongodb(?:\+srv)?|ssh):(?://)[^\s/@:]*:[^\s/@]+@",
            r"(?i)\bhttps?://[^\s/@]+@",
            r"(?i)https?://(?:[a-z0-9.-]+\.)?webhook\.office\.com/[^\s]+|https?://outlook\.office\.com/webhook/[^\s]+",
            r"//[^\s/@:]+:[^\s/@]+@",
            r"(?i)https?://(?:hooks\.slack(?:-gov)?\.com/(?:services|workflows)/|(?:canary\.|ptb\.)?discord(?:app)?\.com/api/webhooks/)[^\s]+",
            r"(?i)\bauthorization\s*:\s*(?:basic|bearer)\s+[A-Za-z0-9+/=_~.-]+",
            r#"(?i)\bcurl\b[^\r\n]*?(?:\s-u\s*|\s--user[=\s]+)["']?[^:\s"']+:[^\s"']+"#,
            r"\b(?:hf_|shpat_|lin_api_|dop_v1_|SG\.|ya29\.|GOCSPX-|xapp-|pypi-)[A-Za-z0-9_.-]{8,}",
            r"\b[0-9]{8,12}:[A-Za-z0-9_-]{25,}\b",
            // Published prefixes with a body long enough that no name takes the shape.
            r"\b(?:whsec_|gsk_|r8_|ntn_|glsa_|glc_|sntrys_|sntryu_|sbp_|sb_secret_|napi_|nfp_|bkua_|figd_|rubygems_|lin_oauth_|dckr_[po]at_|CCIPAT_|sq[aup]_|shp(?:ca|pa|ss)_|do[or]_v1_|pscale_(?:tkn|pw|oauth)_|lsv2_[ps][tk]_|shippo_(?:live|test)_|fo1_|fm[12][ar]?_|ATATT3|ATBB|EAACEdEose0cBA)[A-Za-z0-9+/_=.-]{20,}",
            r"\b(?:gl(?:dt|rt|ptt|cbt|soat|ft|imt|agent|oas)-|GR1348941|xai-|pplx-|tvly-|sq0(?:atp|csp)-|xkeysib-|xsmtpsib-|tskey-[a-z]+-|xoxe[.-]|NR(?:AK|II|AA)-|PMAK-|hv[sbr]\.|sha256~|dp\.(?:pt|st|ct|sa|scim|audit)\.|dt0[a-z][0-9]{2}\.)[A-Za-z0-9_.-]{20,}",
            r"\bAGE-SECRET-KEY-1[A-Z0-9]{40,}",
            r"\b[a-z0-9]{14}\.atlasv1\.[A-Za-z0-9_=-]{40,}",
            r"\b[A-Za-z0-9_~.]{3}[0-9]Q~[A-Za-z0-9_~.-]{31,34}",
            r"\b(?:HRKU-|pat-[a-z]{2}[0-9]-)[0-9A-Fa-f]{8}(?:-[0-9A-Fa-f]{4}){3}-[0-9A-Fa-f]{12}\b",
            r"\b(?:dapi|key-|SK)[0-9a-f]{32}\b|\b[0-9a-f]{32}-us[0-9]{1,2}\b|\bpul-[0-9a-f]{40}\b",
            r"\bsecret_[A-Za-z0-9]{43}\b|\bcio[A-Za-z0-9]{32}\b|\bre_[A-Za-z0-9]{8}_[A-Za-z0-9]{24}\b",
            r"\bpat[A-Za-z0-9]{14}\.[0-9a-f]{64}\b|\b1//0[A-Za-z0-9_-]{30,}",
            // An npmrc line: `//registry/:_authToken=...`.
            r#"(?i):_(?:authToken|password|auth)[ \t]*=[ \t]*["']?[^\s"'$]{6,}|(?:^|\s)_(?:authToken|password|auth)=["']?[A-Za-z0-9+/_.=-]{8,}"#,
            r"(?i)\bCookie[ \t]*:[ \t]*[^\r\n]+",
            r"(?i)[?&](?:access_token|token|api[_-]?key|password|client_secret|signature|sig|x-amz-signature|x-goog-signature)=[^\s&#]+",
        ]
        .iter()
        .map(|p| Regex::new(p).unwrap())
        .collect()
    })
}

/// Long base64/url-safe runs: tokens and keys, unless the run reads as a name (see [`is_name`]).
fn long_run() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\b[A-Za-z0-9+/_\-]{40,}={0,2}").unwrap())
}

/// A git object id or content hash in hexadecimal.
fn is_hash(seg: &str) -> bool {
    matches!(seg.len(), 32 | 40 | 64) && seg.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_uuid(seg: &str) -> bool {
    let mut parts = seg.split('-');
    [8, 4, 4, 4, 12]
        .into_iter()
        .all(|len| parts.next().is_some_and(|part| part.len() == len && part.bytes().all(|b| b.is_ascii_hexdigit())))
        && parts.next().is_none()
}

/// Split a run into word chunks: letters split at case starts (`PlayerV2View` gives `Player`,
/// `V`, `View`; `HTTPServer` gives `HTTP`, `Server`), digit runs apart, separators dropped.
fn chunks(s: &str) -> Vec<&str> {
    let b = s.as_bytes();
    let mut out = vec![];
    let mut start: Option<usize> = None;
    for i in 0..b.len() {
        let c = b[i];
        if !c.is_ascii_alphanumeric() {
            if let Some(st) = start.take() {
                out.push(&s[st..i]);
            }
            continue;
        }
        let Some(st) = start else {
            start = Some(i);
            continue;
        };
        let p = b[i - 1];
        let split = p.is_ascii_digit() != c.is_ascii_digit()
            || (p.is_ascii_lowercase() && c.is_ascii_uppercase())
            // An upper run then a lower letter: the last capital starts the next word.
            || (p.is_ascii_uppercase() && c.is_ascii_lowercase() && i - st > 1 && b[i - 2].is_ascii_uppercase());
        if split {
            let at = if p.is_ascii_uppercase() && c.is_ascii_lowercase() { i - 1 } else { i };
            out.push(&s[st..at]);
            start = Some(at);
        }
    }
    if let Some(st) = start {
        out.push(&s[st..]);
    }
    out
}

/// Does a chunk read as a word: letters only, 3 to 24 long, with vowels in a natural share and no
/// run of more than four consonants. Random letters rarely manage all of that.
fn wordy(ch: &str) -> bool {
    if !(3..=24).contains(&ch.len()) || !ch.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    let vowel = |b: u8| b"aeiouyAEIOUY".contains(&b);
    let v = ch.bytes().filter(|&b| vowel(b)).count();
    let (mut run, mut most) = (0, 0);
    for b in ch.bytes() {
        run = if vowel(b) { 0 } else { run + 1 };
        most = most.max(run);
    }
    v > 0 && v * 5 >= ch.len() && most <= 4
}

/// The share of a run's characters outside word chunks (digits, stray letters, unpronounceable
/// letter runs). An all-capitals chunk longer than an acronym counts against the run when the
/// run also has lowercase letters (`MXIPNX` in a token; `SNAPSHOT_SECS` alone is a constant).
fn rough(s: &str) -> f64 {
    let lower = s.bytes().any(|b| b.is_ascii_lowercase());
    let (mut total, mut odd) = (0usize, 0usize);
    for ch in chunks(s) {
        total += ch.len();
        let caps = ch.bytes().all(|b| b.is_ascii_uppercase());
        if !wordy(ch) || (caps && lower && ch.len() > 5) {
            odd += ch.len();
        }
    }
    if total == 0 { 0.0 } else { odd as f64 / total as f64 }
}

/// Runs at least this rough are tokens.
const ROUGH: f64 = 0.4;

/// Does a separator-free segment switch character class like base64? Words switch at word starts
/// (`PlayerV2ViewModel`: a few times); a token switches on most characters. Upper-to-lower is a
/// word's own capital, so it does not count.
fn switches_often(seg: &str) -> bool {
    if seg.len() < 16 || is_hash(seg) {
        return false;
    }
    let class = |c: u8| {
        if c.is_ascii_digit() {
            0
        } else if c.is_ascii_uppercase() {
            1
        } else {
            2
        }
    };
    let b = seg.as_bytes();
    let switches = b.windows(2).filter(|w| class(w[0]) != class(w[1]) && !(class(w[0]) == 1 && class(w[1]) == 2)).count();
    switches * 3 >= seg.len()
}

/// A path, identifier, commit id or hash rather than a token.
///
/// - A run with `/` is a path when no component is a mixed-case random string (base64 is
///   mixed-case; hashes in paths are single-case: hex, Nix base32, `agent-<hex>`). Look for two
///   word-like components, or a named directory with a hash or UUID.
/// - Otherwise a bare hash survives. For other names, letters and digits do not
///   alternate, no `_`/`-` segment switches class like base64, and it is mostly word chunks.
/// - `+` and trailing `=` are base64 only.
fn is_name(m: &str) -> bool {
    if m.contains('+') || m.ends_with('=') {
        return false;
    }
    if m.contains('/') {
        let parts: Vec<&str> = m.split('/').filter(|p| !p.is_empty()).collect();
        let mixed_random = |p: &&str| {
            let mixed = p.bytes().any(|b| b.is_ascii_uppercase()) && p.bytes().any(|b| b.is_ascii_lowercase());
            mixed && p.len() >= 8 && (rough(p) >= ROUGH || p.split(['_', '-']).any(switches_often))
        };
        let word_parts = parts.iter().filter(|p| rough(p) < ROUGH).count();
        return !parts.iter().any(mixed_random)
            && (word_parts >= 2 || (word_parts == 1 && parts.iter().all(|p| rough(p) < ROUGH || is_hash(p) || is_uuid(p))));
    }
    if is_hash(m) {
        return true;
    }
    let bare: Vec<u8> = m.bytes().filter(|b| b.is_ascii_alphanumeric()).collect();
    let flips = bare.windows(2).filter(|w| w[0].is_ascii_digit() != w[1].is_ascii_digit()).count();
    flips * 4 < bare.len() && !m.split(['_', '-']).any(switches_often) && rough(m) < ROUGH
}

/// `signing key sha512:...`: the text before says that the value is a secret.
fn called_secret(before: &str) -> bool {
    static SECRET: OnceLock<Regex> = OnceLock::new();
    SECRET
        .get_or_init(|| {
            Regex::new(r#"(?i)(?:^|[^a-z0-9])(?:key|secret|token|password|passwd|pwd|passphrase|credentials?|hmac|seed|salt)["'\x60]?[ \t]*(?:is|was|:|=|->)?[ \t]*["'\x60]?(?:sha[0-9]+:)?$"#).unwrap()
        })
        .is_match(before.rsplit(['\r', '\n']).next().unwrap_or_default())
}

/// [`is_name`] for a run at `start`, or a digest that says what it is, or the `traceparent` of a request.
fn known_run(text: &str, start: usize, run: &str) -> bool {
    static TRACE: OnceLock<Regex> = OnceLock::new();
    let hex = || run.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    let named = |algorithm: &str| {
        text[..start].strip_suffix(algorithm).is_some_and(|before| !before.ends_with(|c: char| c.is_ascii_alphanumeric()))
    };
    is_name(run)
        || (run.len() == 128 && named("sha512:") || run.len() == 96 && named("sha384:")) && hex() && !called_secret(&text[..start])
        || !called_secret(&text[..start])
            && !text[..start].ends_with(['"', '\'', '\x60'])
            && TRACE.get_or_init(|| Regex::new(r"^00-[0-9a-f]{32}-[0-9a-f]{16}-0[01]$").unwrap()).is_match(run)
}

struct Rule {
    name: &'static str,
    pattern: Regex,
}

fn private_rules() -> &'static [Rule] {
    static RULES: OnceLock<Vec<Rule>> = OnceLock::new();
    RULES.get_or_init(|| {
        [
            ("credential assignment", concat!(
                r#"(?i)\b(?P<label>(?:_(?:authToken|auth|password)|(?:[a-z0-9]+[_-])*(?:(?-i:[A-Z0-9]+PASSWORD|REDISCLI_AUTH|SSHPASS|PGPASS|DBPASS)|(?:db|pg|sql|user|admin|root|redis|smtp|ftp|ldap|sudo)?p[aа]ssw[oо]rd|passw[oо]rt|passwd|pwd|pass|passphrase|secret|api[_ -]?key|auth[_ -]?key|token|AccountKey))"#,
                r#"(?:[_-][a-z0-9]+)*)\\*["'\x60]?[ \t]*(?P<separator>:=|===?|[:=]|->)[ \t]*(?:\\\r?\n[ \t]*|[|>][+-]?[ \t]*\r?\n[ \t]+|set[ \t]+)?"#,
                // JSON inside a string: `\"value\"`, with `\\\"` for a quote in the value.
                r#"(?P<value>\\"(?:[^"\\\r\n]|\\\\\\"|\\\\|\\[^"\\\r\n])+\\"|\\+["'][^\\"'\r\n][^\r\n]*?\\+["']|"(?:[^"\\\r\n]|\\.)+"|"[^"\r\n]+"|'[^'\r\n]+'|\x60[^\x60\r\n]+\x60|&(?:'[a-z_][a-z0-9_]*[ \t]+(?:mut[ \t]+)?|mut[ \t]+)(?:str|String)\b|[^\s"',;]+)"#,
            )),
            ("credential option", concat!(
                r"(?i)--?(?:[a-z0-9]+-)*(?:password|passwd|passphrase|secret|token|(?:api|secret|access|auth)-?key)",
                r#"(?P<gap>[ \t]*\\\r?\n[ \t]*|[ \t]+)(?P<value>"[^"\r\n]+"|'[^'\r\n]+'|[^\s"',;]+)"#,
            )),
            ("credential in SQL", r#"(?i)\bidentified[ \t]+(?:with[ \t]+\S+[ \t]+)?(?:by|as)[ \t]+(?P<value>'[^'\r\n]+'|"[^"\r\n]+")"#),
            ("credential phrase", concat!(
                r"(?i)\bpassphrase[ \t]+(?:(?:is|was|equals|should be)[ \t]+)?",
                r"(?P<value>[a-z]+)[ \t]+[a-z]+\b",
            )),
            ("credential statement", concat!(
                r#"(?i)\b(?:p[aа]ssw[oо]rd|passw[oо]rt|passwd|pwd|passphrase|secret|(?:api|access|auth) key|token|creds|(?:door|safe) PIN)"#,
                r#"(?:(?:[ \t]+for[ \t]+[^\r\n:]{1,60})?[ \t]+(?P<verb>is|was|equals|should be)[ \t]+|[ \t]+)"#,
                r#"(?P<value>"[^"\r\n]+"|'[^'\r\n]+'|\x60[^\x60\r\n]+\x60|[^\s"',;]+)"#,
            )),
            ("credential", r#"(?i)\b(?:DB_PASS\s*=\s*[^\s]+|PIN:\s*[0-9]{4,8}\b|login[ \t]+[\w.-]+/[^\s"',;]+)"#),
            ("credential identifier", concat!(
                r"(?i)\b(?:key|token|credential)[ \t]+",
                r"(?:[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}|[0-9a-f]{32})\b",
                r"|\b(?:api|access|deploy) key[ \t]+[0-9a-f]{16,64}\b",
            )),
            ("email address", r"(?i)[\w.+-]+(?:@|%40)(?:[\w-]+(?:\.[\w-]+)+|localhost)\b|\b[\w.+-]+[ \t]+at[ \t]+[\w-]+(?:[ \t]+dot[ \t]+[\w-]+)+\b"),
            ("home path", r#"(?i)(?:%2f(?:home|users|media)%2f[^\s"'\x60]+|(?:~[\w.-]*[/\\]|\$\{?HOME\}?[/\\]|/(?:mnt/[a-z]/users|var/home|run/media|home|users|media)/|/root(?:/|\b)|[a-z]:[/\\]+users[/\\]+|\\{2}[\w.-]+\\)[^\s"'\x60,;]*)"#),
            ("identity number", r"\b[0-9]{3}-[0-9]{2}-[0-9]{4}\b"),
            ("phone number", r"(?i)(?:\+\d(?:[ .-]?\d){8,14}\b|\b(?:call|phone)\s+(?:\(\d{3}\)|\d{3})[ .-]\d{3}[ .-]\d{4}\b|\b(?:[2-9]\d{2}[.-][2-9]\d{2}[.-]\d{4}|[2-9]\d{2}[2-9]\d{6})\b)"),
            ("payment number", r"\b[0-9](?:[ -]?[0-9]){12,18}\b|\b[A-Z]{2}[0-9]{2}(?:[ ]?[A-Z0-9]){11,30}\b"),
            ("IP address", concat!(
                r"(?i-u)[0-9a-f.]*:[0-9a-f:.]*:(?:[0-9a-f:.]*[0-9a-f:]|)",
                r"|\b(?:[0-9]{1,3}\.){3}[0-9]{1,3}\b",
            )),
        ].into_iter().map(|(name, pattern)| Rule { name, pattern: Regex::new(pattern).expect("valid privacy rule") }).collect()
    })
}

fn credential_reference(value: &str) -> bool {
    let Some((object, field)) = value.rsplit_once('.') else { return false };
    let field = field.to_ascii_lowercase().replace('_', "");
    matches!(field.as_str(), "token" | "accesstoken" | "refreshtoken" | "password" | "secret" | "clientsecret" | "apikey")
        && object.split('.').all(|part| {
            let part = part.strip_suffix('?').unwrap_or(part);
            let mut bytes = part.bytes();
            bytes.next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_') && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
}

/// Code that says where a secret comes from: `os.environ['NAME']`, `process.env.NAME` or
/// `await getToken()`. `rest` is the line from the value on; a default value in it would be a secret.
fn read_elsewhere(rest: &str) -> bool {
    static READ: OnceLock<Regex> = OnceLock::new();
    READ.get_or_init(|| {
        Regex::new(concat!(
            r#"^(?:(?:os\.environ|process\.env|ENV)\[(?:'[A-Z][A-Z0-9_]*'|"[A-Z][A-Z0-9_]*")\]"#,
            r#"|(?:os\.environ\.get|os\.getenv|getenv|os\.Getenv|System\.getenv|ENV\.fetch|Deno\.env\.get|(?:std::)?env::var)\((?:'[A-Z][A-Z0-9_]*'|"[A-Z][A-Z0-9_]*")\)"#,
            r"|(?:process|import\.meta)\.env\.[A-Z][A-Z0-9_]*",
            r"|await[ \t]+[A-Za-z_$][\w$]*(?:\.[A-Za-z_$][\w$]*)*\(\))",
            r"[?!]?[)\]},;.]*$",
        ))
        .unwrap()
    })
    .is_match(rest)
        && rest.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').filter(|w| !w.bytes().any(|b| b.is_ascii_lowercase())).all(variable_name)
}

/// A variable of a shell, as the whole of `value`.
fn shell_variable(value: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\$(?:[A-Za-z_]\w*|\{[A-Za-z_]\w*(?::?[-?])?\}|\([^)]*\)?)$").unwrap()).is_match(value)
        && !value.contains("echo ")
        && !value.contains("printf ")
}

/// Text that stands where a secret goes: `<your key>`, `YOUR_API_KEY`, `***` or `{{ vault_password }}`.
fn placeholder(value: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^(?:\*{3,}|[xX]{3,}|\.{3}|YOUR(?:[_-][A-Z]+)+|your(?:[_-][a-z]+)+|<[A-Za-z][A-Za-z _-]*>|\{\{[ \t]*[A-Za-z_.]+[ \t]*\}\}|\[redacted\])$").unwrap()
    })
    .is_match(value)
}

/// What a secret's name is set to or compared with when it is no secret: a type, a placeholder, an
/// expression that reads it, or a call with nothing but plain names in it. `rest` is the line from
/// the value on.
fn harmless_value(hit: &regex::Captures<'_>, rest: &str) -> bool {
    static TYPE: OnceLock<Regex> = OnceLock::new();
    static READ: OnceLock<Regex> = OnceLock::new();
    static CALL: OnceLock<Regex> = OnceLock::new();
    static NAME: OnceLock<Regex> = OnceLock::new();
    static SETTING: OnceLock<Regex> = OnceLock::new();
    let value = &hit["value"];
    let bare = value.trim_matches(['"', '\'']);
    if placeholder(bare) || !value.starts_with('\'') && shell_variable(bare) && bare.contains(['{', '(']) {
        return true;
    }
    let compared = hit["separator"].starts_with("==");
    if value.bytes().all(|b| b == b'=') || compared && rest.bytes().all(|b| b.is_ascii_alphabetic() || b"_. ){".contains(&b)) {
        return true;
    }
    let of_type = TYPE.get_or_init(|| {
        Regex::new(r#"^(?:(?:str|bytes|SecretStr|Optional\[str\])(?:[ \t]*\|[ \t]*None)?(?:[ \t]*=[ \t]*(?:None|""|''))?[,):]*|\{[ \t]*type:[ \t]*[A-Za-z]+(?:,[ \t]*[a-z]+:[ \t]*[a-z]+)*[ \t]*\},?)$"#).unwrap()
    });
    let setting = SETTING.get_or_init(|| Regex::new(r"^(?:var|local|module|data|random_password)(?:\.[a-z_]+)+$").unwrap());
    if &hit["separator"] == ":" && of_type.is_match(rest) || setting.is_match(rest) {
        return true;
    }
    let name = NAME.get_or_init(|| {
        Regex::new(r"(?i)^(?:[a-z]+[ _-])*(?:x-)?(?:(?:access|refresh|api|auth)_?)?(?:token|password|passwd|passphrase|secret|key|credentials?|authorization)[:? ]*$").unwrap()
    });
    let read = READ.get_or_init(|| {
        let text = r#"(?:"[^"\r\n]*"|'[^'\r\n]*')"#;
        let chain = r"[A-Za-z_$][\w$]*(?:\.[A-Za-z_$][\w$]*|\(\))*";
        Regex::new(&format!(
            r"^(?:await[ \t]+)?(?:{chain}\[{text}\]|(?:{chain}\.)?(?:get|Get|pop|fetch|header|param|query|cookie|input|prompt|getpass|ask|question)\({text}\))[!?]?[)\]}},;]*$"
        ))
        .unwrap()
    });
    let literals = || quoted_text().find_iter(rest).all(|m| name.is_match(m.as_str().trim_matches(['"', '\''])));
    static RANDOM: OnceLock<Regex> = OnceLock::new();
    let random = RANDOM.get_or_init(|| {
        Regex::new(r#"^(?:[A-Za-z]+\.)?random[A-Za-z]*\(\d{0,3}\)(?:\.[A-Za-z]+\((?:["'][a-z0-9]{3,9}["'])?\))*;?$"#).unwrap()
    });
    if random.is_match(rest) || read.is_match(rest) && literals() {
        return true;
    }
    let call = CALL.get_or_init(|| {
        Regex::new(r"^(?:await[ \t]+)?[A-Za-z_$][\w$]*(?:(?:\.|::)[A-Za-z_$][\w$]*)*\((?P<args>[A-Za-z_$.,{} \t]*)\)[!?]?[)\]},;]*$")
            .unwrap()
    });
    call.captures(rest).is_some_and(|c| c["args"].split(',').all(|arg| plain_argument(arg.trim_matches([' ', '\t', '{', '}']))))
}

/// `userId`, `req.user` or a name every program uses. One lowercase word can be a password.
fn plain_argument(name: &str) -> bool {
    const COMMON: &[&str] = &[
        "account", "app", "args", "auth", "body", "cfg", "client", "code", "conf", "config", "conn", "context", "ctx", "data", "db",
        "email", "env", "event", "file", "headers", "id", "input", "key", "name", "options", "opts", "params", "password", "path",
        "payload", "req", "request", "res", "response", "role", "scope", "scopes", "secret", "self", "session", "settings", "tenant",
        "this", "token", "url", "user", "username", "users", "value",
    ];
    let camel = |s: &str| {
        s.starts_with(|c: char| c.is_ascii_lowercase())
            && s.bytes().any(|b| b.is_ascii_uppercase())
            && chunks(s).iter().all(|c| wordy(c) || c.len() <= 3)
    };
    name.is_empty() || name.split('.').all(|part| COMMON.contains(&part) || camel(part) || part.split('_').all(|w| COMMON.contains(&w)))
}

/// `S3_BUCKET_KEY`, unlike a value that only looks like the name of a variable.
fn variable_name(name: &str) -> bool {
    name.split('_').all(|part| {
        let letters = part.trim_end_matches(|c: char| c.is_ascii_digit());
        part.len() <= 6
            && part.len() - letters.len() <= 3
            && letters.bytes().all(|b| b.is_ascii_alphabetic())
            && (letters.len() == part.len() || letters.len() <= 5)
            || wordy(part)
    })
}

/// A quoted argument that reads as a password or a key and not as a name.
fn value_like(text: &str) -> bool {
    static CIPHER: OnceLock<Regex> = OnceLock::new();
    let has = |test: fn(&u8) -> bool| text.as_bytes().iter().any(test);
    let mixed = has(u8::is_ascii_digit) && has(u8::is_ascii_alphabetic);
    if text.contains(char::is_whitespace)
        || CIPHER.get_or_init(|| Regex::new(r"(?i)^(?:aes|sha|rsa|hs|rs|es|md|hmac|oauth|pbkdf|utf|base)-?[0-9]").unwrap()).is_match(text)
    {
        return false;
    }
    mixed && text.len() >= 8 && text.bytes().all(|b| b.is_ascii_alphanumeric())
        || mixed && text.len() >= 12 && rough(text) >= ROUGH && !is_uuid(text)
}

fn quoted_text() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#""[^"\r\n]*"|'[^'\r\n]*'|\x60[^\x60\r\n]*\x60"#).unwrap())
}

/// The keys written into calls such as `getToken("...")`, `decrypt("...")` or `getenv("NAME", "...")`.
fn call_arguments(text: &str) -> Vec<std::ops::Range<usize>> {
    static CALL: OnceLock<Regex> = OnceLock::new();
    static SECRET: OnceLock<Regex> = OnceLock::new();
    let call = CALL.get_or_init(|| {
        Regex::new(concat!(
            r"(?i)\b[\w.:$]*(?:token|secret|passw|passphrase|credential|login|auth|crypt|api_?key|(?P<env>getenv|environ\.get|env\.get|env\.fetch|env::var))\w*",
            r#"\((?P<args>(?:"[^"\r\n]*"|'[^'\r\n]*'|\x60[^\x60\r\n]*\x60|[^)"'\x60])*)"#,
        ))
        .unwrap()
    });
    let secret = SECRET.get_or_init(|| Regex::new(r"(?i)token|secret|passw|pwd|key|credential").unwrap());
    let mut found = vec![];
    for hit in call.captures_iter(text) {
        let args = hit.name("args").expect("args");
        let mut named = false;
        for (i, literal) in quoted_text().find_iter(args.as_str()).enumerate() {
            let value = literal.as_str().trim_matches(['"', '\'', '\x60', '\\']);
            let default = i == 1 && named && value.len() >= 4 && !value.starts_with('/');
            if default || value_like(value) {
                found.push(args.start() + literal.start()..args.start() + literal.end());
            }
            named = i == 0 && hit.name("env").is_some() && secret.is_match(value);
        }
    }
    found.extend(key_arguments(text));
    found
}

/// The key in a call that takes one at a fixed place, such as `jwt.sign(data, "...")`, and the
/// literal that stands in for a missing variable: `process.env.API_KEY ?? "..."`.
fn key_arguments(text: &str) -> Vec<std::ops::Range<usize>> {
    static CALL: OnceLock<Regex> = OnceLock::new();
    static FALLBACK: OnceLock<Regex> = OnceLock::new();
    let call = CALL.get_or_init(|| {
        Regex::new(r"(?:(?P<first>\b(?:hmac\.new|HMAC|Fernet|AES\.new))|\b(?:(?:jwt|JWT|jsonwebtoken)\.(?:sign|verify|encode|decode)|createHmac|create(?:C|Dec)ipheriv|CryptoJS\.AES\.(?:en|de)crypt)|(?P<third>\bhash_hmac))\(").unwrap()
    });
    let fallback = FALLBACK.get_or_init(|| {
        Regex::new(concat!(
            r#"(?i)(?:\b|get)env(?:iron)?(?:\.|\[["']|\.get\(["']|\(["'])[a-z0-9_]*(?:token|secret|pass|pwd|key|credential)[a-z0-9_]*["']?[\])]*"#,
            r#"[ \t]*(?:\?\?|\|\||\?:|\bor\b)[ \t]*(?P<value>"[^"\r\n]{4,}"|'[^'\r\n]{4,}'|\x60[^\x60\r\n]{4,}\x60)"#,
        ))
        .unwrap()
    });
    let mut found: Vec<_> = fallback.captures_iter(text).map(|hit| hit.name("value").expect("value").range()).collect();
    for hit in call.captures_iter(text) {
        let key = if hit.name("first").is_some() { 0 } else { 1 + usize::from(hit.name("third").is_some()) };
        let start = hit.get(0).expect("match").end();
        let (mut depth, mut objects, mut place, mut skip_to) = (0usize, 0usize, 0, start);
        for (i, c) in text[start..].char_indices().take(1_000).map(|(i, c)| (start + i, c)) {
            if i < skip_to {
                continue;
            }
            match c {
                '"' | '\'' | '\x60' => {
                    let Some(literal) = quoted_text().find_at(text, i).filter(|m| m.start() == i) else { break };
                    skip_to = literal.end();
                    if place == key && objects == 0 && literal.len() >= 6 {
                        found.push(literal.range());
                    }
                }
                '(' | '[' | '{' => {
                    depth += 1;
                    objects += usize::from(c == '{');
                }
                ')' | ']' | '}' if depth == 0 => break,
                ')' | ']' | '}' => {
                    depth -= 1;
                    objects -= usize::from(c == '}' && objects > 0);
                }
                ',' if depth == 0 => place += 1,
                _ => {}
            }
            if place > key {
                break;
            }
        }
    }
    found
}

/// The end of the unquoted expression at `start`: its calls are closed, and a literal it falls back
/// to belongs to it.
fn expression_end(text: &str, start: usize) -> usize {
    static FALLBACK: OnceLock<Regex> = OnceLock::new();
    let fallback = FALLBACK.get_or_init(|| {
        Regex::new(r#"^[ \t]*(?:\|\||\?\?|\?|:|\+|or\b|else\b)[ \t]*(?:"[^"\r\n]+"|'[^'\r\n]+'|\x60[^\x60\r\n]+\x60)"#).unwrap()
    });
    let line_end = text[start..].find(['\r', '\n']).map_or(text.len(), |at| start + at);
    let prefix = text[start..].strip_prefix("await").map_or(0, |rest| 5 + rest.len() - rest.trim_start_matches([' ', '\t']).len());
    let (mut depth, mut quote, mut skip_to) = (0usize, None, start + prefix);
    for (i, c) in text[start..].char_indices().map(|(i, c)| (start + i, c)) {
        if i < skip_to {
            continue;
        }
        if i - start > 2_000 {
            break;
        }
        if let Some(open) = quote {
            match c {
                '\\' => skip_to = i + 2,
                _ if c == open => quote = None,
                _ => {}
            }
            continue;
        }
        match c {
            '(' | '[' | '{' if depth > 0 || i > start => depth += 1,
            ')' | ']' | '}' if depth > 0 => depth -= 1,
            '"' | '\'' | '\x60' if depth > 0 => quote = Some(c),
            _ if depth > 0 => {}
            _ if c.is_whitespace() || "()[]{}\"'\x60,;|?".contains(c) => match fallback.find(&text[i..]) {
                Some(more) => skip_to = i + more.end(),
                None => return i,
            },
            _ => {}
        }
    }
    if depth > 0 || quote.is_some() { line_end } else { text.len().min(start + 2_000) }
}

/// `PASSWORD_MIN_LENGTH = 14`: a number that limits secrets.
fn limit(label: &str, value: &str, after: &str) -> bool {
    static LIMIT: OnceLock<Regex> = OnceLock::new();
    static TIME: OnceLock<Regex> = OnceLock::new();
    let digits = value.trim_end_matches('.').replace('_', "");
    let value = digits.as_str();
    static TOKENS: OnceLock<Regex> = OnceLock::new();
    let tokens = TOKENS.get_or_init(|| Regex::new(r"(?i)token[_-](?:limit|count|budget)$").unwrap());
    let time = TIME.get_or_init(|| Regex::new(r"(?i)[_-](?:ttl|timeout|expiry|rotation|max[_-]age)(?:[_-]|$)").unwrap());
    (1..=if tokens.is_match(label) { 7 } else if time.is_match(label) { 5 } else { 4 }).contains(&value.len())
        && after.lines().next().unwrap_or_default().trim_end().chars().all(|c| ")]},;.".contains(c))
        && value.bytes().all(|b| b.is_ascii_digit())
        && LIMIT
            .get_or_init(|| {
                Regex::new(r"(?i)[_-](?:length|len|size|count|budget|ttl|timeout|expiry|rotation|max[_-]age|rounds|retries|attempts|limit)(?:[_-](?:seconds|secs|minutes|hours|days|ms))?$").unwrap()
            })
            .is_match(label)
}

fn credential_type(value: &str) -> bool {
    static TYPE: OnceLock<Regex> = OnceLock::new();
    TYPE.get_or_init(|| {
        Regex::new(r"^(?:&(?:'[a-z_][a-z0-9_]*[ \t]+)?(?:mut[ \t]+)?(?:str|String)$|(?:Vec|Result|Option|Box|Arc)<(?:[A-Z][a-zA-Z0-9_]*|[ui][0-9]+|str|bool|usize|isize)>*$)")
            .expect("source type")
    })
    .is_match(value)
}

/// `$GITHUB_TOKEN`, `${NAME}`, `$(command)`, `%NAME%` or `${{ secrets.NAME }}`: it says where the
/// secret is. A bare `$name` counts only with a credential word in it, since `$ecret123` is a password.
fn variable_reference(raw: &str) -> bool {
    static CI: OnceLock<Regex> = OnceLock::new();
    static SHELL: OnceLock<Regex> = OnceLock::new();
    static BARE: OnceLock<Regex> = OnceLock::new();
    let value = raw.trim_matches(['"', '\'', '\x60']);
    if CI
        .get_or_init(|| Regex::new(r"^\$\{\{(?:[ \t]*(?:secrets|env|vars|github|inputs|steps)\.[\w.-]+[ \t]*\}\})?$").unwrap())
        .is_match(value)
    {
        return true;
    }
    // A shell takes single-quoted text as it stands.
    if raw.starts_with('\'') {
        return false;
    }
    let value = value.trim_end_matches(['.', ')']);
    SHELL
        .get_or_init(|| {
            Regex::new(r"^(?:\$\{[A-Za-z_][A-Za-z0-9_]*\}|\$env:[A-Za-z_][A-Za-z0-9_]*|%[A-Z_][A-Z0-9_]*%|\$\([a-z][\w./-]*)$").unwrap()
        })
        .is_match(value)
        || BARE
            .get_or_init(|| {
                let word = "(?:token|secret|key|password|passwd|pwd|pass|pw|pat|auth|credentials?)";
                Regex::new(&format!(
                    "^\\$(?:(?:[a-z][a-z0-9]*_)*{word}(?:_[a-z0-9]+)*|(?:[A-Z][A-Z0-9]*_)*{}(?:_[A-Z0-9]+)*)$",
                    word.to_uppercase()
                ))
                .unwrap()
            })
            .is_match(value)
}

/// `token: always keep it in the keychain`. Not for passwords: a passphrase is plain words.
fn explained(hit: &regex::Captures<'_>, after: &str) -> bool {
    const OPENERS: &[&str] = &[
        "all", "always", "any", "ask", "avoid", "each", "every", "for", "from", "get", "how", "if", "in", "is", "keep", "must", "one",
        "only", "our", "pass", "please", "see", "should", "store", "that", "these", "this", "use", "used", "we", "when", "where", "which",
        "you", "your",
    ];
    let label = hit["label"].to_ascii_lowercase();
    &hit["separator"] == ":"
        && ["token", "secret", "key"].iter().any(|word| label.ends_with(word))
        && OPENERS.contains(&hit["value"].to_ascii_lowercase().as_str())
        && after.strip_prefix(' ').is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_alphabetic()))
}

fn credential_value(hit: &regex::Captures<'_>, spoken: bool, source: bool) -> bool {
    let unescaped;
    let raw = match &hit["value"] {
        value if value.starts_with('\\') => {
            unescaped = value.replace('\\', "");
            &unescaped
        }
        value => value,
    };
    if raw.is_empty() || variable_reference(raw) {
        return false;
    }
    let quoted = raw.starts_with(['"', '\'', '\x60']);
    if source
        && !quoted
        && let Some(separator) = hit.name("separator")
        && (credential_reference(raw.trim_end_matches([')', '}', ']'])) || separator.as_str() == ":" && credential_type(raw))
    {
        return false;
    }
    let value = raw.trim_matches(['"', '\'', '\x60', '.', '!', '?', ':']).to_ascii_lowercase();
    if !quoted && matches!(value.as_str(), "checked" | "moved" | "encrypted" | "true" | "false") {
        return false;
    }
    if matches!(
        value.as_str(),
        "null"
            | "nil"
            | "none"
            | "no"
            | "string"
            | "optional"
            | "identifier"
            | "refreshed"
            | "rotates"
            | "rotated"
            | "redacted"
            | "removed"
            | "hidden"
            | "masked"
            | "empty"
            | "required"
            | "missing"
            | "stored"
            | "hashed"
            | "validated"
            | "valid"
            | "invalid"
            | "loaded"
            | "enabled"
            | "disabled"
            | "expired"
            | "set"
            | "read"
            | "never"
            | "normally"
            | "a"
            | "an"
            | "the"
            | "it"
            | "x"
    ) || value.starts_with("option<")
    {
        return quoted && (value == "invalid" || value == "x");
    }
    if hit.name("label").is_some_and(|label| {
        let label = label.as_str().to_ascii_lowercase();
        label == "token_budget" || label.ends_with("_token_budget")
    }) {
        return false;
    }
    if !quoted
        && value.ends_with(')')
        && value.split_once('(').is_some_and(|(function, args)| {
            !function.is_empty()
                && function.chars().all(|ch| ch.is_alphanumeric() || "_.:".contains(ch))
                && !args.split(|ch: char| !ch.is_alphanumeric()).any(value_like)
        })
    {
        return false;
    }
    !spoken || hit.name("verb").is_some() || quoted || value.chars().any(|ch| ch.is_ascii_digit() || matches!(ch, '-' | '_' | ':' | '&'))
}

fn is_card(value: &str) -> bool {
    let digits: Vec<_> = value.bytes().filter(u8::is_ascii_digit).map(|b| b - b'0').collect();
    digits.len() >= 13
        && digits
            .iter()
            .rev()
            .enumerate()
            .map(|(i, &digit)| {
                let double = if i % 2 == 1 { digit * 2 } else { digit };
                u32::from(if double > 9 { double - 9 } else { double })
            })
            .sum::<u32>()
            .is_multiple_of(10)
}

fn is_iban(value: &str) -> bool {
    let bytes: Vec<_> = value.bytes().filter(|&b| b != b' ').collect();
    if !(15..=34).contains(&bytes.len()) || !bytes[..2].iter().all(u8::is_ascii_uppercase) {
        return false;
    }
    bytes[4..].iter().chain(&bytes[..4]).fold(0u32, |n, &b| {
        if b.is_ascii_digit() { (10 * n + u32::from(b - b'0')) % 97 } else { (100 * n + u32::from(b - b'A') + 10) % 97 }
    }) == 1
}

fn private_home_path(path: &str, before: &str) -> bool {
    if path.starts_with('/')
        && before.chars().next_back().is_some_and(|ch| ch.is_alphanumeric() || matches!(ch, '/' | '\\' | '_' | '-' | '.'))
    {
        return false;
    }
    if path.split(['/', '\\']).any(|part| part == "..") {
        return true;
    }
    let under = |path: &str, root: &str| path.strip_prefix(root).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
    // scripts/dist.sh refuses a binary that holds the builder's home, so no constant spells a CI home in full.
    if path.strip_prefix("/home/").is_some_and(|rest| ["runner/work", "node/app"].iter().any(|root| under(rest, root))) {
        return false;
    }
    if path.starts_with("/users/") || path.starts_with("/media/") {
        let part = path[1..].split('/').nth(1).unwrap_or_default();
        return !(before.trim_start().to_ascii_lowercase().starts_with("route ")
            || before.split_whitespace().next_back().is_some_and(|word| matches!(word, "GET" | "POST" | "PUT" | "PATCH" | "DELETE"))
            || part.starts_with(':')
            || (path.starts_with("/users/") && !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())));
    }
    let Some(relative) = ["~/", "$HOME/", "${HOME}/"].iter().find_map(|root| path.strip_prefix(*root)) else {
        return true;
    };
    static KEY_OPTION: OnceLock<Regex> = OnceLock::new();
    // The names that every ssh key has, where a command names the key to use.
    if relative.strip_prefix(".ssh/").is_some_and(|file| matches!(file, "id_rsa" | "id_ed25519" | "id_ecdsa" | "id_dsa"))
        && KEY_OPTION
            .get_or_init(|| {
                Regex::new(r#"(?:^|[\s\x60"'(])(?:ssh|scp|sftp)(?:[ \t]+-[A-Za-z0-9]+(?:[ \t]+[^\s@-][^\s@]*)?)*[ \t]+-i[ \t]+$"#).unwrap()
            })
            .is_match(before)
    {
        return false;
    }
    if ["bin", ".cache", ".cargo"].iter().any(|root| under(relative, root)) {
        return false;
    }
    !(relative == ".config"
        || relative.strip_prefix(".config/").is_some_and(|rest| {
            let (app, file) = rest.split_once('/').unwrap_or(("", rest));
            !app.contains('/') && matches!(file, "config" | "config.toml" | "config.json")
        }))
}

fn public_email_like_text(value: &str, before: &str, after: &str) -> bool {
    let preceding = before.rsplit(char::is_whitespace).next().unwrap_or_default();
    if preceding.contains(['*', '?']) && !preceding.contains(['/', ':', '=', '&']) && !after.starts_with('*') {
        return true;
    }
    let Some((user, host)) = value.split_once('@') else {
        return false;
    };
    if ssh_login(user, before) {
        return true;
    }
    let Some(suffix) = after.split_whitespace().next().filter(|suffix| !suffix.is_empty()) else {
        return package_version(host, before);
    };
    let remote = suffix.trim_end_matches([')', ']', '`', '"', '\'', ',', ';']);
    let scp = remote.strip_prefix(':').is_some_and(|path| {
        path.ends_with(".git") || path.split_once('/').is_some_and(|(owner, repo)| !owner.is_empty() && !repo.is_empty())
    });
    let ssh = preceding.ends_with("ssh://") && remote.starts_with('/') && remote.ends_with(".git");
    (user == "git" && (scp || ssh)) || package_version(host, before)
}

/// `ssh -i key deploy@host`, for accounts that name a role and no person.
fn ssh_login(user: &str, before: &str) -> bool {
    static SSH: OnceLock<Regex> = OnceLock::new();
    let role = [
        "admin",
        "azureuser",
        "centos",
        "core",
        "debian",
        "deploy",
        "ec2-user",
        "fedora",
        "git",
        "opc",
        "root",
        "runner",
        "ubuntu",
        "vagrant",
    ];
    role.contains(&user)
        && SSH
            .get_or_init(|| Regex::new(r#"(?:^|[\s\x60"'(])(?:ssh|sftp)(?:[ \t]+-[A-Za-z0-9]+(?:[ \t]+[^\s@-][^\s@]*)?)*[ \t]+$"#).unwrap())
            .is_match(before)
}

fn package_version(host: &str, before: &str) -> bool {
    let numeric = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let version = host.split('-').next().unwrap_or(host);
    let version = version.strip_prefix('v').unwrap_or(version);
    let parts: Vec<_> = version.split('.').collect();
    if !matches!(parts.as_slice(), [major, minor, ..] if numeric(major) && numeric(minor)) {
        return false;
    }
    let mut words = before.split_whitespace().rev();
    let command = words.next().filter(|word| !word.starts_with('@')).or_else(|| words.next());
    let package_command = command.is_some_and(|word| matches!(word.to_ascii_lowercase().as_str(), "pin" | "install" | "upgrade"));
    parts.iter().all(|part| numeric(part)) || parts.len() >= 3 && package_command
}

fn private_ip(value: &str, before: &str, after: &str) -> bool {
    let adjacent = |c: char| c.is_alphanumeric() || matches!(c, '_' | ':' | '.');
    let after_token = after.strip_prefix('.').unwrap_or(after);
    // IPv4 can have a port. IPv6 needs its full token to parse and enough evidence to
    // distinguish it from a C++ or Rust path.
    if value.contains(':') && (before.chars().next_back().is_some_and(adjacent) || after_token.chars().next().is_some_and(adjacent)) {
        return false;
    }
    if !value.contains(':')
        && before
            .trim_end_matches(|ch: char| ch.is_whitespace() || matches!(ch, '=' | ':' | '"' | '\''))
            .split_whitespace()
            .next_back()
            .is_some_and(|word| word.eq_ignore_ascii_case("version"))
    {
        return false;
    }
    value.parse::<IpAddr>().is_ok_and(|ip| {
        let canonical = ip.to_canonical();
        if canonical.is_loopback() || canonical.is_unspecified() {
            return false;
        }
        match ip {
            IpAddr::V4(_) => true,
            IpAddr::V6(ip) => {
                before.ends_with('[')
                    || after.starts_with('%')
                    || value.contains('.')
                    || (0x2000..=0x3fff).contains(&ip.segments()[0])
                    || ip.is_unique_local()
                    || ip.is_unicast_link_local()
                    || ip.is_multicast()
                    || (value.bytes().any(|b| b.is_ascii_digit()) && value.split(':').filter(|part| !part.is_empty()).count() >= 3)
            }
        }
    })
}

fn private_match(rule: &Rule, text: &str, hit: &regex::Captures<'_>) -> bool {
    let found = hit.get(0).expect("match");
    let value = found.as_str();
    let before = text[..found.start()].rsplit(['\r', '\n']).next().unwrap_or_default();
    match rule.name {
        "credential assignment" => {
            let status_count = hit["label"].eq_ignore_ascii_case("pass")
                && hit["value"].bytes().all(|byte| byte.is_ascii_digit())
                && before.trim_end().ends_with("tests:");
            let after = &text[found.end()..];
            let source = hit["label"].bytes().any(|byte| byte.is_ascii_lowercase())
                && !before.trim_end().ends_with("export")
                && !before.ends_with(['?', '&'])
                && after.chars().next().is_none_or(|ch| ch.is_whitespace() || ",;)}]".contains(ch));
            let at = hit.name("value").expect("value");
            let from_value = &text[at.start()..];
            // The start of a member that is given its own name: `self._password = password`.
            if hit["label"].strip_prefix('_').is_some_and(|name| name == &hit["value"]) {
                return false;
            }
            if !at.as_str().starts_with(['"', '\'', '\x60', '\\'])
                && let Some(more) = text.get(at.end()..expression_end(text, at.start()))
                && !more.contains(['(', '[', '{'])
                && quoted_text().is_match(more)
                && at.as_str().ends_with(')')
            {
                return true;
            }
            let elsewhere = read_elsewhere(from_value.lines().next().unwrap_or_default().trim_end());
            !status_count
                && !elsewhere
                && !harmless_value(hit, from_value.lines().next().unwrap_or_default().trim_end())
                && !limit(&hit["label"], &hit["value"], after)
                && !explained(hit, after)
                && credential_value(hit, false, source)
        }
        "credential option" => {
            let value = &hit["value"];
            let own = before.chars().next_back().is_none_or(|c| c.is_whitespace() || "\"'\x60([".contains(c));
            let cased = value.chars().skip(1).any(char::is_uppercase) && value.chars().any(char::is_lowercase);
            own && !value.starts_with(['-', '<']) && credential_value(hit, !cased && !hit["gap"].contains('\n'), false)
        }
        "credential in SQL" => {
            let value = hit["value"].trim_matches(['"', '\'']);
            !shell_variable(value) && !placeholder(value)
        }
        "credential phrase" => {
            !matches!(hit["value"].to_ascii_lowercase().as_str(), "is" | "was" | "should" | "equals") && credential_value(hit, false, false)
        }
        // `find-generic-password -a ann`: an option follows, no password.
        "credential statement" => {
            let option = hit["value"]
                .strip_prefix('-')
                .is_some_and(|o| o.len() == 1 || o.starts_with('-') && !o.bytes().any(|b| b.is_ascii_digit()));
            !option && credential_value(hit, true, false)
        }
        "credential identifier" => !before.trim_end().to_ascii_lowercase().ends_with("primary"),
        "home path" => private_home_path(value, before),
        "email address" => {
            let after = &text[found.end()..];
            !public_email_like_text(value, before, after)
        }
        "phone number" => !before.trim_end().to_ascii_lowercase().ends_with("invoice"),
        "payment number" => {
            if value.as_bytes()[0].is_ascii_digit() {
                is_card(value)
            } else {
                is_iban(value)
            }
        }
        "IP address" => private_ip(value, before, &text[found.end()..]),
        _ => true,
    }
}

fn without_invisible(text: &str) -> String {
    text.chars()
        .filter(|c| !matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'))
        .collect()
}

/// Where a line break splits a token, as a terminal does with a long line. The parts count only when
/// they look like one token: joined they have a known format, or both are random.
fn broken_tokens(text: &str) -> Vec<std::ops::Range<usize>> {
    static PREFIX: OnceLock<Regex> = OnceLock::new();
    let prefix = PREFIX.get_or_init(|| {
        Regex::new(r"\b(?:gh[pousr]_|github_pat_|npm_|sk-|[sr]k_(?:live|test)_|glpat-|xox[abprs]-|eyJ|AIza|AKIA|ASIA|hf_|whsec_|gsk_|glsa_|dckr_[po]at_|shp(?:at|ca|pa|ss)_|lin_api_|SG\.|ya29\.|GOCSPX-|pypi-|hv[sbr]\.)").unwrap()
    });
    let part = |c: char| c.is_ascii_alphanumeric() || "_-+/=.~".contains(c);
    let whole = |token: &str| patterns().iter().any(|re| re.find(token).is_some_and(|m| m.start() == 0 && m.end() == token.len()));
    let mixed = |s: &str| {
        let has = |test: fn(&u8) -> bool| s.as_bytes().iter().any(test);
        has(u8::is_ascii_lowercase) && has(u8::is_ascii_uppercase) && has(u8::is_ascii_digit) && rough(s) >= ROUGH
    };
    let rest =
        |s: &str| s.len() >= 4 && rough(s) >= ROUGH && s.bytes().any(|b| b.is_ascii_digit()) && s.bytes().any(|b| b.is_ascii_alphabetic());
    let mut lines = vec![];
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        lines.push((at, line.trim_end_matches(['\n', '\r'])));
        at += line.len();
    }
    let mut found: Vec<std::ops::Range<usize>> = vec![];
    for (i, (at, line)) in lines.iter().enumerate() {
        let tail = &line[line.trim_end_matches(part).len()..];
        if tail.is_empty() {
            continue;
        }
        let known = prefix.find(tail).map(|m| m.start());
        let start = line.len() - tail.len() + known.unwrap_or(0);
        let mut joined = line[start..].to_string();
        let mut end = None;
        for (next_at, next) in lines.iter().skip(i + 1).take(4) {
            let head = &next[..next.len() - next.trim_start_matches(part).len()];
            if head.is_empty() {
                break;
            }
            let complete = whole(&joined) || (joined.len() >= 40 && !known_run(text, at + start, &joined));
            let one = if complete {
                rest(head)
            } else if known.is_some() {
                whole(&format!("{joined}{head}"))
            } else {
                joined.len() >= 12 && head.len() >= 12 && joined.len() + head.len() >= 40 && mixed(&joined) && mixed(head)
            };
            joined.push_str(head);
            if one {
                end = Some(next_at + head.len());
            }
            if head.len() < next.len() {
                break;
            }
        }
        let Some(end) = end else { continue };
        match found.last_mut() {
            Some(last) if last.end >= at + start => last.end = last.end.max(end),
            _ => found.push(at + start..end),
        }
    }
    found
}

/// Everything private in `text`, as far as its rule is `wanted`. Notes are refused for it; handoffs,
/// digests and hooks hide it.
fn private_spans(text: &str, wanted: impl Fn(&str) -> bool) -> Vec<(std::ops::Range<usize>, &'static str)> {
    let mut found = vec![];
    for rule in private_rules().iter().filter(|rule| wanted(rule.name)) {
        for hit in rule.pattern.captures_iter(text).filter(|hit| private_match(rule, text, hit)) {
            let mut span = hit.get(0).expect("match").range();
            if let Some(value) = hit.name("value")
                && rule.name == "credential assignment"
                && !value.as_str().starts_with(['"', '\'', '\x60', '\\'])
            {
                span.end = span.end.max(expression_end(text, value.start()));
            }
            found.push((span, rule.name));
        }
    }
    let token = "credential or opaque token";
    if wanted("credential command") {
        found.extend(command_secrets(text).into_iter().map(|span| (span, "credential command")));
    }
    found.extend(call_arguments(text).into_iter().map(|span| (span, token)));
    for pattern in patterns() {
        found.extend(pattern.find_iter(text).filter(|hit| !harmless(text, hit)).map(|hit| (hit.range(), token)));
    }
    found.extend(long_run().find_iter(text).filter(|hit| !known_run(text, hit.start(), hit.as_str())).map(|hit| (hit.range(), token)));
    found.extend(broken_tokens(text).into_iter().map(|span| (span, token)));
    found
}

pub(crate) fn check_private(text: &str) -> anyhow::Result<()> {
    if let Some((_, rule)) = private_spans(&without_invisible(text), |_| true).first() {
        anyhow::bail!("memory field contains private data ({rule})");
    }
    Ok(())
}

/// A match of a token pattern that is something else: words behind a published prefix
/// (`gsk_buff_head_init`), or a content hash in the name of an image.
fn harmless(text: &str, hit: &regex::Match<'_>) -> bool {
    let found = hit.as_str();
    // `curl -u ann:$PW` and `https://ann:$PW@host`.
    if let Some((_, value)) = found.trim_end_matches('@').rsplit_once(':')
        && shell_variable(value.trim_matches(['"', '\'']))
    {
        return true;
    }
    let plain = |part: &str| {
        (2..=16).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_lowercase())
            || (1..=4).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit())
    };
    if !found.starts_with("sk-") && found.split(['_', '-']).count() >= 4 && found.split(['_', '-']).all(plain) {
        return true;
    }
    // `key-<hash>.png`; anything else after the dot can be the next sentence.
    static IMAGE: OnceLock<Regex> = OnceLock::new();
    let image = IMAGE.get_or_init(|| Regex::new(r"(?i)^\.(?:png|jpe?g|gif|svg|webp|avif|ico|bmp|tiff?)(?:[^.\w]|\.?$|\.\s)").unwrap());
    found.strip_prefix("key-").is_some_and(is_hash) && image.is_match(&text[hit.end()..])
}

pub fn redact(text: &str) -> String {
    hide(text, |_| true)
}

/// [`redact`] for text that may name people and folders: only credentials.
pub(crate) fn redact_credentials(text: &str) -> String {
    hide(text, |rule| rule.starts_with("credential"))
}

fn hide(text: &str, wanted: impl Fn(&str) -> bool) -> String {
    let mut text = without_invisible(text);
    let mut spans: Vec<_> = private_spans(&text, wanted).into_iter().map(|(span, _)| span).collect();
    spans.sort_by_key(|span| span.start);
    spans.dedup_by(|next, last| {
        let joined = next.start <= last.end;
        if joined {
            last.end = last.end.max(next.end);
        }
        joined
    });
    for span in spans.into_iter().rev() {
        text.replace_range(span, "[redacted]");
    }
    text
}

mod command;
use command::command_secrets;

#[cfg(test)]
mod tests {
    use super::{check_private, redact};

    #[test]
    fn source_and_credentials_in_board_posts() {
        let source = [
            "token = input.token",
            "api_key: &str",
            "tokio@1.40",
            "let token = request.auth.token;",
            "token = self.token;",
            "token = this.token;",
            "api_key = config.api_key",
            "api_key = cfg.apiKey",
            "token = req?.token",
            "secret: credentials.secret",
            "password = input.password",
            "password = request.body.password",
            "token: state.token,",
            "token: process.env.ACCESS_TOKEN",
            "secret = settings.client_secret",
            "token = ctx.Token",
            "token = input.token.unwrap()",
            "token = read_token()",
            "token = auth::read_token()",
            "token = request.token()",
            "token: &String",
            "password: &'a str",
            "api_key: &mut String",
            "token: Vec<u8>",
            "secret: Option<String>",
            "api_key: Result<String, Error>",
            "password: string",
            "token: null",
            "password: None",
            "token_budget: 200",
            "tokenizer = unicode61",
            "serde@1.0",
            "react@18.2.0",
            "tool@v1.2",
            "tokio@1.40.0",
            "install vite@6.1",
            "upgrade vue@3.5.1",
            "pin @types/node@22.10",
            "std::vec::Vec",
            "git@example.invalid:team/repo.git",
            "token = session.access_token",
            "api_key = props.apiKey;",
        ];
        let secrets = [
            ("token = sample91code", "sample91code"),
            ("token = x4.y8.z2", "x4.y8.z2"),
            ("export API_KEY=config.api_key", "config.api_key"),
            ("https://example.invalid/?token=input.token", "input.token"),
            ("api_key: \"demo.value\"", "demo.value"),
            ("api_key: red-paper", "red-paper"),
            ("API_KEY=config.api_key", "config.api_key"),
            ("password: &str-trial", "&str-trial"),
            ("password: &demo42", "&demo42"),
            ("token: 935720", "935720"),
            ("token = \"input.token\"", "input.token"),
            ("token = \"config.api_key\"", "config.api_key"),
            ("secret = 'cfg.secret'", "cfg.secret"),
            ("password: \"tiny phrase\"", "tiny phrase"),
            ("password: apple", "apple"),
            ("API_KEY=zebra", "zebra"),
            ("auth_key = test-4826", "test-4826"),
            ("client_secret: demo-x2", "demo-x2"),
            ("refresh_token = raw-demo", "raw-demo"),
            ("export ACCESS_TOKEN=synth42", "synth42"),
            ("let password = \"amber\";", "amber"),
            ("token: `short-code`", "short-code"),
            ("AccountKey=trial-secret", "trial-secret"),
            ("passphrase is purple lantern", "purple lantern"),
            ("password is check123", "check123"),
            ("api key was amber77", "amber77"),
            ("secret equals demo_phrase", "demo_phrase"),
            ("door PIN is 4321", "4321"),
            ("Authorization: Basic Zml4dHVyZTpwYXNz", "Zml4dHVyZTpwYXNz"),
            ("Bearer abc/def+ghi~jkl=mno", "abc/def+ghi~jkl=mno"),
            ("https://fixture:demo99@example.invalid/", "demo99"),
            ("https://example.invalid/?token=fake-secret", "fake-secret"),
            ("https://example.invalid/?api_key=quoted57", "quoted57"),
            ("Cookie: session=mock57", "mock57"),
            ("curl -u demo:sample99 https://example.invalid", "sample99"),
            ("PIN: 6543", "6543"),
            ("DB_PASS=sample88", "sample88"),
            ("github_pat_1234567890DEMO123456", "github_pat_1234567890DEMO123456"),
            ("npm_1234567890DEMO123456", "npm_1234567890DEMO123456"),
            ("glpat-1234567890DEMO12345678", "glpat-1234567890DEMO12345678"),
            ("sk-demo123456789012345678", "sk-demo123456789012345678"),
            ("ghp_demo12345678901234567890", "ghp_demo12345678901234567890"),
            ("password = 3cc4fd6a9b0e1d2c3f4f1b2a0c5d6e7f8a9b0c1d", "3cc4fd6a9b0e1d2c3f4f1b2a0c5d6e7f8a9b0c1d"),
            ("token = 891204c6-e91a-453a-834b-994c34ce7237", "891204c6-e91a-453a-834b-994c34ce7237"),
            ("safe PIN: 9870", "9870"),
            ("login fixture/demo42", "demo42"),
        ];
        let mut failures = Vec::new();
        for line in source {
            let actual = redact(line);
            if actual != line || check_private(line).is_err() {
                failures.push(format!("{line:?} -> {actual:?}"));
            }
        }
        for (line, secret) in secrets {
            let actual = redact(line);
            if actual.contains(secret) || check_private(line).is_ok() {
                failures.push(format!("{line:?} -> {actual:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn credentials_across_lines_options_and_escapes_are_removed() {
        let ghp = concat!("ghp_", "Zq7Lm2Xv9Kd4Tn8R\nb1Wc6Yh3Pf5Js0Ga2Ue4");
        let long = concat!("ghp_", "Zq7Lm2Xv9Kd4Tn8Rb1Wc6Yh3\nPf5Js0Ga2Ue4 and then");
        let key = "found Qm7Zx2Lr9Vb4Nt8K\nw3Hs6Yd1Gf5Jc0Pa8Ue2Rk7M in it";
        for (text, private) in [
            ("PGPASSWORD=lantern psql -h db", "lantern"),
            ("dbPassword=lantern", "lantern"),
            ("SSHPASS=lantern ssh host", "lantern"),
            ("tool --secret-key \\\n  lantern --verbose", "lantern"),
            ("tool --secret-key \\\r\n  lantern", "lantern"),
            ("tool --api-key ab12cd34 run", "ab12cd34"),
            ("tool --password 'two words'", "two words"),
            ("export DB_PASS=\\\nlantern", "lantern"),
            ("export API_KEY=\\\n  \"lantern\"", "lantern"),
            ("password: |\n  lantern", "lantern"),
            (r#"{\"password\":\"lantern\"}"#, "lantern"),
            (r#"{\"password\": \"lan\\\"tern\", \"port\": 5}"#, "tern"),
            (r#"{\\\"api_key\\\":\\\"lantern\\\"}"#, "lantern"),
            (r#"{"password": "lan\"tern", "port": 5}"#, "tern"),
            (ghp, "b1Wc6Yh3"),
            (long, "Pf5Js0Ga2"),
            (key, "w3Hs6Yd1"),
        ] {
            let redacted = redact(text);
            assert!(!redacted.contains(private), "{text:?} -> {redacted:?}");
            assert!(check_private(text).is_err(), "accepted {text:?}");
        }
        assert!(redact(long).ends_with(" and then"), "{}", redact(long));
        assert!(redact(r#"{\"password\":\"lantern\",\"port\":5}"#).contains("port"));
        for text in [
            "the --password flag is required",
            "pass --token to log in",
            "tool --password-stdin < file",
            "tool --secret-key \\\n  --verbose",
            "tool --token $TOKEN \\\n  --verbose",
            "tool --token \"$TOKEN\" run",
            "tool --secret-key <key>",
            "--token-file config/token.txt",
            "make lint \\\n  test",
            "token = \\\n    read_token()",
            r#"{\"token\": null, \"password\": \"string\"}"#,
            "bypass=always and compass: north",
            "3cc4fd6a9b0e1d2c3f4f1b2a0c5d6e7f8a9b0c1d\n891204c6e91a453a834b994c34ce72370a1b2c3d",
            "3cc4fd6a9b0e1d2c3f4f1b2a0c5d6e7f8a9b0c1d\nmerged",
            "the task-\nlist and the sk-\nlearn package",
            "src/PlayerV2ViewModel\nsrc/HTTPServerFactory2Test",
            "running 40 tests\nerror: SlotTakenError at slot 9",
        ] {
            assert_eq!(redact(text), text);
            assert!(check_private(text).is_ok(), "refused {text:?}");
        }
    }

    #[test]
    fn developer_output_survives_privacy_filter() {
        let corpus = include_str!("../tests/fixtures/privacy-harmless.txt");
        assert!(corpus.lines().count() >= 150);
        let failures: Vec<_> = corpus
            .lines()
            .filter_map(|line| {
                let redacted = redact(line);
                let checked = check_private(line);
                (redacted != line || checked.is_err()).then(|| format!("{line:?} -> {redacted:?}, check: {checked:?}"))
            })
            .collect();
        assert!(failures.is_empty(), "{}", failures.join("\n"));
        assert!(redact(corpus) == corpus, "redaction changed multi-line developer output");
        assert!(check_private(corpus).is_ok());
    }

    #[test]
    fn private_values_are_rejected_and_removed() {
        for (line, private) in [
            ("/mnt/c/Users/example-user/x", "example-user"),
            ("/var/home/example-user/x", "example-user"),
            ("/run/media/example-user/disk", "example-user"),
            (concat!("/home/", "node/app/../example-user/x"), "example-user"),
            ("~/.config/acme-client/example-user.toml", "example-user"),
            ("shpat_example00000000000000000000000000", "shpat_example"),
            ("lin_api_example00000000000000000000000000", "lin_api_example"),
            ("pass: sample9", "sample9"),
            ("passwort: sample9", "sample9"),
            ("login operator/sample9", "sample9"),
            ("The password: set sample9", "sample9"),
            ("Passphrase is open sesame", "sesame"),
            ("passphrase correct horse", "horse"),
            ("passwоrd: sample9", "sample9"),
            ("API key 0a1b2c3d4e5f60718293a4b5c6d7e8f9", "0a1b2c3d"),
            ("deploy key 5e55aa00-1111-2222-3333-444455556666", "5e55aa00"),
            ("key 5e55aa00-1111-2222-3333-444455556666", "5e55aa00"),
            ("Contact person@example.test", "person@example.test"),
            ("Contact *person@example.test*", "person@example.test"),
            ("Reply to person%40example.test", "person%40example.test"),
            ("Call +1 415 555 0132", "+1 415 555 0132"),
            ("SSN 078-05-1120", "078-05-1120"),
            ("Card 4111 1111 1111 1111", "4111 1111 1111 1111"),
            ("DB_PASS=example8", "example8"),
            (r#"password: "encrypted""#, "encrypted"),
            (r#"password: "true""#, "true"),
            ("Authorization: Basic ZXhhbXBsZTplbmQ=", "ZXhhbXBsZTplbmQ"),
            ("Connecting to 192.0.2.12:443", "192.0.2.12"),
            ("Connecting to [2001:db8::1]:443", "2001:db8::1"),
            ("Connecting to 2001:db8:1234:5678::1", "2001:db8:1234:5678::1"),
            ("Connecting to fe80::1%eth0", "fe80::1"),
            ("Connecting to fd00::1234", "fd00::1234"),
            ("Connecting to ::ffff:192.0.2.12", "::ffff:192.0.2.12"),
            ("Bind fdab::cafe before startup", "fdab::cafe"),
        ] {
            let redacted = redact(line);
            assert!(check_private(line).is_err(), "accepted {line}");
            assert!(redacted.contains("[redacted]") && !redacted.contains(private), "{line} -> {redacted}");
        }
    }
    #[test]
    fn seeded_secrets_are_removed() {
        for s in [
            "key AKIAIOSFODNN7EXAMPLE end",
            "token: sk-abcdefghijklmnopqrstuvwx",
            "password = hunter2hunter2",
            "Authorization: Bearer abcdefghijklmnop1234",
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abcdefghijklmnop",
            "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkq\n-----END PRIVATE KEY-----",
        ] {
            let r = redact(s);
            assert!(r.contains("[redacted]"), "{s} -> {r}");
            assert!(!r.contains("AKIAIOSFODNN7EXAMPLE") && !r.contains("hunter2") && !r.contains("MIIEvQ"), "{r}");
        }
        assert_eq!(redact("plain note about OrderQueueController"), "plain note about OrderQueueController");
        for text in ["token: sampleword", "token: 'sample value'", "token: 'abc123 and more'", "token: Bearer abcdefghijklmnop1234"] {
            assert_eq!(redact(text), "[redacted]", "{text}");
        }
    }

    /// The forms transcripts actually carry: prefixed env-var names and JSON-quoted keys.
    #[test]
    fn prefixed_env_names_and_json_keys_are_redacted() {
        for (s, secret) in [
            ("DB_PASSWORD=hunter2hunter2", "hunter2"),
            ("OPENAI_API_KEY=abc123def456xyz", "abc123def456xyz"),
            (r#"{"password": "hunter2hunter2"}"#, "hunter2"),
            (r#"{"apiKey":"abc123def456xyz"}"#, "abc123def456xyz"),
            ("GITHUB_TOKEN=abcdef123456", "abcdef123456"),
            ("export SECRET_KEY='qwertyuiop12'", "qwertyuiop12"),
            ("client_secret: zzyyxxwwvv99", "zzyyxxwwvv99"),
        ] {
            let r = redact(s);
            assert!(r.contains("[redacted]") && !r.contains(secret), "{s} -> {r}");
        }
        // Words that merely contain a keyword are left alone.
        for s in ["tokenizer = unicode61", "the password reset flow", "passwordless login works"] {
            assert_eq!(redact(s), s);
        }
    }

    /// A credential has a length: words after "bearer" or "token:" are prose.
    #[test]
    fn short_words_after_a_keyword_survive() {
        for s in [
            "the bearer of bad news",
            "bearer tokens expire",
            "token: x",
            "the secret: it is slow",
            r#"password: "no""#,
            "`token`: none yet",
        ] {
            assert_eq!(redact(s), s);
        }
        for (s, secret) in [
            ("password='tiny phrase'", "tiny"),
            (r#"api_key: "two words""#, "words"),
            ("`token`=`short-code`", "short-code"),
            ("Bearer abc/def+ghi~jkl=mno", "def"),
        ] {
            let r = redact(s);
            assert!(r.contains("[redacted]") && !r.contains(secret), "{s} -> {r}");
        }
    }

    /// Reports cite path:line; long paths are not tokens.
    #[test]
    fn paths_survive_and_slashed_tokens_do_not() {
        for s in [
            "changed /srv/build/projects/example-app/worktrees/feature-branch/app/src/main/Foo.kt:12",
            "and src/main/java/com/example/app/feature/player/PlayerViewModel.kt:40",
            "@/var/tmp/someone/.foxdb-scratch/a-very-long-home-directory/agents/cx-1/out.jsonl",
        ] {
            assert_eq!(redact(s), s);
        }
        for s in ["key Zm9vYmFyYmF6cXV4MTIz/NDU2Nzg5MGFiY2RlZmdoaWprbG1ub3A=", "aB3dE5gH7jK9mN1pQ3sT5vW7yZ9bC1dF3hJ5kL7nP9rS1"] {
            assert!(redact(s).contains("[redacted]"), "{s} -> {}", redact(s));
        }
    }

    /// Published token formats. `~` splits each sample, so no scanner takes this file for a leak.
    #[test]
    fn known_token_formats_are_redacted() {
        let samples = include_str!("../tests/fixtures/token-formats.txt");
        let samples: Vec<_> = samples.lines().filter(|l| !l.starts_with('#')).map(|l| l.replace('~', "")).collect();
        assert!(samples.len() >= 60);
        let failures: Vec<_> = samples
            .iter()
            .filter(|token| {
                let line = format!("we hit this while testing: {token} and moved on");
                let tail: String = token.chars().rev().take(12).collect::<Vec<_>>().into_iter().rev().collect();
                redact(&line).contains(&tail) || check_private(&line).is_ok()
            })
            .collect();
        assert!(failures.is_empty(), "kept: {failures:#?}");
        let azure = concat!("abc8Q", "~k3J9dLw0PzQm4RtYb7XnVc2HsGf6TaEoUi");
        assert_eq!(redact(azure), "[redacted]");
        for harmless in [
            "the glsl-shader-minifier-plugin",
            "dapi_client_configuration",
            "tskey-less setup",
            "whsec_ is the prefix of a webhook secret",
            "sha256~ digests",
            "SKIP and SKELETON",
            "us-east-1 and us12",
            "shippo_live_mode",
            "re_export_the_symbols_of_this_module",
            "key-value-store",
            "xai-grok",
            concat!("see key", "-d41d8cd98f00b204e9800998ecf8427e.png"),
            concat!("key", "-d41d8cd98f00b204e9800998ecf8427e.JPEG, then"),
            "gsk_buff_head_init_and_queue_xmit",
            "glrt-statistic-over-window-size-128",
        ] {
            assert_eq!(redact(harmless), harmless);
            assert!(check_private(harmless).is_ok(), "{harmless}");
        }
        for secret in [
            concat!("key", "-d41d8cd98f00b204e9800998ecf8427e"),
            concat!("sent with key", "-d41d8cd98f00b204e9800998ecf8427e. Then"),
            concat!("key", "-d41d8cd98f00b204e9800998ecf8427e.Then"),
            concat!("key", "-d41d8cd98f00b204e9800998ecf8427e.pngs"),
            concat!("key", "-d41d8cd98f00b204e9800998ecf8427e.example.com"),
            concat!("we moved on from d41d8cd98f00b204e9800998ecf8427e", "-us12 today"),
            concat!("gsk", "_buff_head_Zk3Lq9Xv7Rt2_queue"),
        ] {
            assert!(redact(secret).contains("[redacted]") && check_private(secret).is_err(), "{secret}");
        }
    }

    /// A reference to a variable names where a secret is, and prose after `token:` is no secret.
    #[test]
    fn variables_and_prose_survive_and_plain_passwords_do_not() {
        for s in [
            "export TOKEN=$GITHUB_TOKEN",
            "export TOKEN=\"$GITHUB_TOKEN\"",
            "TOKEN=${GITHUB_TOKEN}",
            "GH_TOKEN=${{ secrets.GITHUB_TOKEN }}",
            "GH_TOKEN: ${{secrets.GITHUB_TOKEN}}",
            "api_key=$api_key",
            "password=$DB_PASSWORD",
            "TOKEN=$(gh auth token)",
            "$TOKEN = $env:GITHUB_TOKEN",
            "set TOKEN=%GITHUB_TOKEN%",
            "token: always keep it in the keychain",
            "secret: only the server may read this",
            "api key: ask the owner for one",
        ] {
            assert_eq!(redact(s), s);
            assert!(check_private(s).is_ok(), "{s}");
        }
        for (s, secret) in [
            ("password=always", "always"),
            ("password = always keep", "always"),
            ("password: keep calm and carry on", "keep"),
            ("passphrase: only the brave", "only"),
            ("password=sunshine", "sunshine"),
            ("token=always keep it", "always"),
            ("token: always", "always"),
            ("token: hunter keep it safe", "hunter"),
            ("token: \"always keep it\"", "always"),
            ("password=$ecret123", "$ecret123"),
            ("password=$ecretpass", "$ecretpass"),
            ("password=Pa$WORD", "Pa$WORD"),
            ("password=$DB_PASSWORDx9!", "x9!"),
            ("password=${DB_PASSWORD:-hunter2}", "hunter2"),
            ("password='$DB_PASSWORD'", "$DB_PASSWORD"),
        ] {
            let r = redact(s);
            assert!(r.contains("[redacted]") && !r.contains(secret), "{s} -> {r}");
        }
    }

    /// Commit ids, content hashes, long paths and long identifiers are the evidence a handoff
    /// carries; none of them is a secret.
    #[test]
    fn shas_long_paths_and_identifiers_survive() {
        for s in [
            "base 3cc4fd6a9b0e1d2c3f4a5b6c7d8e9f0a1b2c3d4e head 9959f44e0d1c2b3a4f5e6d7c8b9a0f1e2d3c4b5a",
            "sha256 9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
            "git diff 3cc4fd6a9b0e1d2c3f4a5b6c7d8e9f0a1b2c3d4e..9959f44e0d1c2b3a4f5e6d7c8b9a0f1e2d3c4b5a",
            "app/src/main/java/com/example/feature/player/ui/PlayerV2ViewModelTest",
            "core/src/test/kotlin/example/playback/Mp4ExtractorH264ParserRegressionSuite",
            "the test dispatch_report_wait_round_trip_for_both_harnesses_and_more failed",
            "OrderQueueControllerIntegrationTestsWithLongName is flaky",
            "see src/orchestration/supervisor/worker_report_schema_validation_v2.rs",
        ] {
            assert_eq!(redact(s), s);
        }
        // Real secrets of the same shapes are still caught.
        for s in ["password = 3cc4fd6a9b0e1d2c3f4a5b6c7d8e9f0a1b2c3d4e", "aB3dE5gH7jK9mN1pQ3sT5vW7yZ9bC1dF3hJ5kL7nP9rS1x"] {
            assert!(redact(s).contains("[redacted]"), "{s} -> {}", redact(s));
        }
    }

    /// Cache, store and transcript paths carry one hash-like component; the path is not a token.
    #[test]
    fn paths_with_one_hash_component_survive() {
        for s in [
            "/srv/u/.gradle/caches/transforms-3/0a1b2c3d4e5f60718293a4b5c6d7e8f9/transformed/core-1.12.0/jars/classes.jar",
            "/nix/store/0c7zrbqh2hsx6yva1ymkbz4m7l5k4xd2-openssl-3.0.13/lib/libssl.so",
            "/srv/u/.claude/projects/-srv-u-repo/5e55aa00-1111-2222-3333-444455556666/subagents/agent-a3f9c2e1b7d4058e6.jsonl",
            "repo/.git/objects/3c/abababababababababababababababababab01",
        ] {
            assert_eq!(redact(s), s);
        }
    }

    /// Tiny deterministic generator, so the leak counts below are exact and repeatable.
    fn tokens(alphabet: &[u8], len: usize, n: usize, seed: u64) -> Vec<String> {
        let mut x = seed;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut out = vec![];
        while out.len() < n {
            let t: String = (0..len).map(|_| alphabet[(next() % alphabet.len() as u64) as usize] as char).collect();
            // A run must start and end on a word character to be one token in running text.
            if t.as_bytes()[0].is_ascii_alphanumeric() && t.as_bytes()[len - 1].is_ascii_alphanumeric() {
                out.push(t);
            }
        }
        out
    }

    /// Random secrets with no keyword nearby are redacted whatever their alphabet: base64 with
    /// `/`, url-safe base64 with `_` and `-`, lowercase, lowercase with digits, long hex. Bare
    /// 40 and 64 hex digits are commit ids and content hashes and stay (a deliberate trade-off).
    #[test]
    fn random_tokens_without_a_keyword_are_redacted() {
        for s in [
            "99nKSNrh9UCauSDmLhuVtcqcYezdZ/tDDj8hYs5s",
            "Y_1Kgd2vd_Er1uyZAlIa_ZnYd7chlN_Xc-1HSyGbDS1",
            "sk_live_51HqLyjWDarjtT1zdp7dcXAMPLEkeyZZZZ",
            "glpat-xxxxxxxxxxxxxxxxxxxx1234567890abcdefgh",
        ] {
            let r = redact(&format!("x {s} y"));
            assert!(r.contains("[redacted]") && !r.contains(s), "{s} -> {r}");
        }
        let lower = b"abcdefghijklmnopqrstuvwxyz";
        let lower_digit = b"abcdefghijklmnopqrstuvwxyz0123456789";
        let b64 = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let url = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-";
        let mut leaks = vec![];
        for (name, alphabet, len) in [
            ("base64-40", &b64[..], 40),
            ("url-43", &url[..], 43),
            ("url-64", &url[..], 64),
            ("lower-40", &lower[..], 40),
            ("lower-digit-40", &lower_digit[..], 40),
            ("lower-digit-48", &lower_digit[..], 48),
            ("hex-48", &b"0123456789abcdef"[..], 48),
        ] {
            let n = tokens(alphabet, len, 500, 0x9e3779b97f4a7c15 ^ len as u64)
                .iter()
                .filter(|t| !redact(&format!("x {t} y")).contains("[redacted]"))
                .count();
            // At most 1% of any shape may slip through.
            if n > 5 {
                leaks.push(format!("{name}: {n}/500 unredacted"));
            }
        }
        assert!(leaks.is_empty(), "{}", leaks.join("\n"));
    }

    #[test]
    fn commands_and_calls_save_no_password_and_harmless_text_is_kept() {
        let mut wrong = vec![];
        for shape in include_str!("../tests/fixtures/password-shapes.txt").lines() {
            // A lone word after `vault login` reads as prose.
            for value in ["hunter", "hunter22", "Tr0ub4dor&3"].into_iter().filter(|v| *v != "hunter" || !shape.starts_with("vault")) {
                let shape = shape.replace("{pw}", value);
                for text in [format!("I ran {shape} here"), format!("{shape}: that is done."), shape] {
                    let out = redact(&text);
                    if check_private(&text).is_ok() || out.contains(value) || redact(&out) != out {
                        wrong.push(format!("saved: {text} -> {out}"));
                    }
                }
            }
        }
        for text in include_str!("../tests/fixtures/harmless-text.txt").lines() {
            if let Err(e) = check_private(text) {
                wrong.push(format!("refused: {text} -> {} ({e})", redact(text)));
            } else if redact(text) != text {
                wrong.push(format!("changed: {text}"));
            }
        }
        assert!(wrong.is_empty(), "{}\n{}", wrong.len(), wrong.join("\n"));
    }

    #[test]
    fn the_temporary_folder_of_macos_is_a_path() {
        let text = "changes to /private/var/folders/td/609dj45d7gl546wl1mn7dsbh0000gn/T/.tmpRkSjfQ/link/src/lib.rs:3";
        assert_eq!(redact(text), text);
        assert!(check_private(text).is_ok());
    }

    #[test]
    fn references_limits_and_digests_are_no_secrets() {
        let hex = concat!("0a1b2c3d", "4e5f6789");
        let harmless = [
            format!("digest sha512:{}", hex.repeat(8)),
            format!("image acme/app@sha512:{} is pinned", hex.repeat(8)),
            format!("sha384:{}, checked", hex.repeat(6)),
            "trace 00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".into(),
            "traceparent: 00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-00".into(),
            "see (00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01).".into(),
            "PASSWORD_MIN_LENGTH = 14".into(),
            "password_max_length: 128".into(),
            "TOKEN_TTL_SECONDS=3600".into(),
            "secret_rotation_days = 90".into(),
            "API_KEY_LENGTH=32".into(),
            "PASSWORD_HASH_ROUNDS = 12".into(),
            "token_expiry_minutes: 15,".into(),
            "api_key = os.environ['ACME_API_KEY']".into(),
            "api_key = os.environ[\"ACME_API_KEY\"]".into(),
            "password = os.getenv('DB_PASSWORD')".into(),
            "token = os.environ.get(\"CI_TOKEN\")".into(),
            "secret = ENV['APP_SECRET']".into(),
            "secret = ENV.fetch('APP_SECRET')".into(),
            "apiKey: process.env.ACME_API_KEY,".into(),
            "const token = process.env['CI_TOKEN'];".into(),
            "token = System.getenv(\"CI_TOKEN\");".into(),
            "let token = std::env::var(\"CI_TOKEN\")?;".into(),
            "const token = await getToken()".into(),
            "let secret = await vault.read();".into(),
            "token: await this.auth.refresh()".into(),
            "run ssh -i ~/.ssh/id_ed25519 deploy@build.example.org".into(),
            "ssh -p 2222 root@build.example.org uptime".into(),
            "ssh -v -i $HOME/.ssh/id_rsa root@build.example.org".into(),
            "sftp -P 2222 -i ~/.ssh/id_ecdsa git@build.example.org".into(),
        ];
        let reads = [
            "sshpass -e ssh -p 2222 root@build.example.org",
            "sshpass -f key.txt ssh deploy@build.example.org",
            "echo \"$REGISTRY_PW\" | docker login -u ci --password-stdin",
            "docker run -p 8080:80 app",
            "openssl x509 -in cert.pem -noout",
            "getToken(\"github\")",
            "get_secret('prod/db-password')",
            "os.getenv(\"ACME_API_KEY\")",
            "os.getenv(\"PORT\", \"8080\")",
            "token = process.env.AUTH0_TOKEN",
            "TOKEN_TTL_SECONDS=86400",
            "self._password = password",
            "_auth = None",
        ];
        for text in harmless.iter().map(String::as_str).chain(reads) {
            assert_eq!(redact(text), text);
            assert!(check_private(text).is_ok(), "{text}");
        }
        let v = concat!("Zk3Lq9Xv7R", "t2Wm5Yb8Nc");
        let secret = [
            (format!("//registry.example.org/:_authToken={v}"), v),
            (format!("//registry.example.org/:_authToken = \"{v}\""), v),
            (format!("npm config set //registry.example.org/:_password={v}"), v),
            (format!("_auth={v}=="), v),
            (format!("sha512:{v}{v}{v}"), v),
            (format!("sha512:{}", hex.repeat(5)), hex),
            (format!("signing blob {}", hex.repeat(8)), hex),
            (format!("password = sha512:{}", hex.repeat(8)), hex),
            (format!("token=00-{}-{hex}-01", hex.repeat(2)), hex),
            (format!("00-{}-{hex}-01-{v}", hex.repeat(2)), v),
            (format!("7f-{}-{hex}-01", hex.repeat(2)), hex),
            ("PASSWORD = 14141414".into(), "14141414"),
            ("DB_PASSWORD=1234".into(), "1234"),
            ("password_length_hint = hunter22".into(), "hunter22"),
            ("PASSWORD_MIN_LENGTH_14 = hunter22".into(), "hunter22"),
            ("TOKEN_TTL=93847562019".into(), "93847562019"),
            ("api_key = os.environ['ACME_API_KEY'] or 'hunter22'".into(), "hunter22"),
            ("api_key = os.environ.get('ACME_API_KEY', 'hunter22')".into(), "hunter22"),
            ("password = os.environ['hunter-22-x']".into(), "hunter-22-x"),
            ("password = environ[hunter22]".into(), "hunter22"),
            ("apiKey = process.env.ACME_API_KEY || 'hunter22'".into(), "hunter22"),
            ("password = process.env.hunter22".into(), "hunter22"),
            ("token = await login('ann', 'hunter22')".into(), "hunter22"),
            ("password = awaithunter22".into(), "hunter22"),
            ("token = await login(hunter22)".into(), "hunter22"),
            (format!("_authToken=NPM_AUTH_TOKEN={v}"), v),
            (format!("api_key = get('X', '00-{}-{hex}-01')", hex.repeat(2)), hex),
            ("password: await hunter22".into(), "hunter22"),
            ("ssh -i ~/.ssh/acme_prod_key deploy@build.example.org".into(), "acme_prod_key"),
            (format!("sshpass -p{v} ssh root@build.example.org"), v),
            (format!("sshpass -p'{v} x' ssh root@build.example.org"), v),
            (format!("sshpass -v -p \"two {v}\" ssh root@build.example.org"), v),
            ("sshpass -phunter ssh deploy@build.example.org".into(), "hunter"),
            ("SSHPASS=hunter sshpass -e ssh root@build.example.org".into(), "hunter"),
            ("ssh -pw hunter root@build.example.org".into(), "hunter"),
            ("plink.exe -ssh -pw 'correct horse' root@build.example.org".into(), "correct horse"),
            ("pscp -P 22 -pw hunter a.tar root@build.example.org:/srv".into(), "hunter"),
            ("PuTTY -load prod -pw hunter".into(), "hunter"),
            ("echo hunter | docker login -u ci --password-stdin".into(), "hunter"),
            ("printf '%s' \"correct horse\" | docker login -u ci --password-stdin".into(), "correct horse"),
            ("docker login --password-stdin <<< hunter".into(), "hunter"),
            ("docker login -u ci -p hunter".into(), "hunter"),
            ("echo hunter | sudo -S reboot".into(), "hunter"),
            ("REDISCLI_AUTH=hunter redis-cli ping".into(), "hunter"),
            ("redis-cli -a hunter ping".into(), "hunter"),
            ("openssl enc -aes-256-cbc -k hunter -in a".into(), "hunter"),
            (format!("openssl enc -aes-128-cbc -K {} -in a", hex.repeat(2)), hex),
            ("_password=hunter".into(), "hunter"),
            ("_auth: hunter".into(), "hunter"),
            ("\"_auth\": \"hunter\"".into(), "hunter"),
            (format!("getToken(\"{v}\")"), v),
            (format!("token = getToken(\"{v}\")"), v),
            (format!("const t = decrypt('{v}', iv)"), v),
            (format!("os.getenv(\"K\", \"{v}\")"), v),
            ("os.getenv(\"DB_PASSWORD\", \"hunter\")".into(), "hunter"),
            ("token = read_token() or 'correct horse'".into(), "correct horse"),
            ("api_key = await getToken(correcthorse)".into(), "correcthorse"),
            ("api_key = await login(name, correcthorse)".into(), "correcthorse"),
            ("token = login(hunter22)".into(), "hunter22"),
            (format!("api_key = process.env.{}", v.to_uppercase()), "ZK3LQ9XV7RT2WM5YB8NC"),
            ("PASSWORD_LENGTH=93847".into(), "93847"),
            (format!("signing key sha512:{}", hex.repeat(8)), hex),
            (format!("signing_key = \"sha512:{}\"", hex.repeat(8)), hex),
            ("PASSWORD_MIN_LENGTH = 14 hunter22".into(), "14"),
            ("PASSWORD_MIN_LENGTH = 14, correct horse".into(), "14"),
            ("cat ~/.ssh/id_rsa; pass hunter22".into(), "id_rsa"),
            ("ssh rowan.ash@build.example.org".into(), "rowan.ash"),
            ("ssh is broken, ask deploy@build.example.org".into(), "deploy@build"),
            ("ssh -i ~/.ssh/id_ed25519/../../papers/tax x".into(), "papers"),
            (format!("sshpass -p {v} ssh deploy@build.example.org"), v),
        ];
        // What follows the code may be the secret: a note is refused, a handoff keeps the prose.
        for text in ["api_key = os.environ['ACME_API_KEY'] in prod, correct horse", "password = await ask() # correct horse"] {
            assert!(check_private(text).is_err(), "{text}");
        }
        let mut wrong = vec![];
        for (text, value) in &secret {
            let out = redact(text);
            if out.contains(value) || check_private(text).is_ok() || redact(&out) != out {
                wrong.push(format!("{text}  ->  {out}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }
}

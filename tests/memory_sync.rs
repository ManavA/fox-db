//! Memory sync through the `fox` program: two computers, each with its own home and store.
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct Computer {
    home: PathBuf,
    repo: PathBuf,
}

impl Computer {
    fn fox(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_fox"));
        c.env_clear().env("PATH", std::env::var_os("PATH").unwrap());
        c.current_dir(&self.repo).env("HOME", &self.home).env("FOXDB_HOME", self.home.join("store")).args(args);
        c.env("FOXDB_CLAUDE_PROJECTS", self.home.join("none"));
        c
    }

    /// Run as a person: memory commands refuse a process that an agent started, so the launcher
    /// exits first and leaves no agent above it.
    fn person(&self, args: &[&str], stdin: &str) -> Result<String, String> {
        let dir = tempfile::tempdir_in(&self.home).unwrap();
        let at = |name: &str| dir.path().join(name);
        std::fs::write(at("in"), stdin).unwrap();
        let fox = self.fox(args);
        let script = r#"d=$1; shift
            ( while [ ! -e "$d/go" ]; do sleep 0.01; done
              "$@" < "$d/in" > "$d/out" 2> "$d/err"; echo $? > "$d/code.tmp"; mv "$d/code.tmp" "$d/code" ) &"#;
        let done = Command::new("sh")
            .env_clear()
            .envs(fox.get_envs().filter_map(|(k, v)| Some((k, v?))))
            .current_dir(&self.repo)
            .args(["-c", script, "person"])
            .arg(dir.path())
            .arg(fox.get_program())
            .args(fox.get_args())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(done.success());
        std::fs::write(at("go"), "").unwrap();
        let started = std::time::Instant::now();
        while !at("code").exists() {
            assert!(started.elapsed().as_secs() < 60, "{args:?} did not end");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let read = |name: &str| std::fs::read_to_string(at(name)).unwrap();
        if read("code").trim() == "0" { Ok(read("out")) } else { Err(read("err")) }
    }

    fn run(&self, args: &[&str]) -> String {
        self.person(args, "").unwrap_or_else(|e| panic!("{args:?}: {e}"))
    }

    fn take(&self, packet: &str) -> Value {
        serde_json::from_str(&self.person(&["mem", "sync", "apply", "--peer", "other", "--name", "Desk"], packet).unwrap()).unwrap()
    }

    fn write(&self) -> String {
        self.run(&["mem", "sync", "changes", "--peer", "other", "--json"])
    }
}

fn git(repo: &Path, args: &[&str]) {
    let done = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(done.status.success(), "{args:?}: {}", String::from_utf8_lossy(&done.stderr));
}

fn pair(tmp: &Path) -> [Computer; 2] {
    let [a, b] = ["one", "two"].map(|name| Computer { home: tmp.join(name), repo: tmp.join(name).join("app") });
    std::fs::create_dir_all(&a.repo).unwrap();
    std::fs::create_dir_all(&b.home).unwrap();
    std::fs::write(a.repo.join("a.rs"), "fn a() {}\n").unwrap();
    git(&a.repo, &["init", "-q", "-b", "main"]);
    git(&a.repo, &["add", "."]);
    git(&a.repo, &["commit", "-qm", "first"]);
    git(tmp, &["clone", "-q", a.repo.to_str().unwrap(), b.repo.to_str().unwrap()]);
    git(&b.repo, &["remote", "remove", "origin"]);
    [a, b]
}

fn sync(a: &Computer, b: &Computer) {
    for _ in 0..8 {
        let (there, back) = (b.take(&a.write()), a.take(&b.write()));
        if there["again"] == false && back["again"] == false {
            return;
        }
    }
    panic!("sync does not come to rest");
}

#[test]
fn a_note_reaches_the_other_computers_brief_and_recall() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = pair(tmp.path());
    let saved = a.run(&["mem", "note", "Release builds need the blue flag", "--kind", "how-to", "--file", "a.rs"]);
    let handle = saved.split_whitespace().nth(1).unwrap().to_string();
    // Off until the person turns it on.
    assert!(!a.write().contains("blue flag") && a.write().contains("\"projects\":[]"));
    for c in [&a, &b] {
        assert!(c.run(&["mem", "sync", "on"]).contains("memory sync on for app"));
    }
    sync(&a, &b);
    let list = b.run(&["mem", "list"]);
    assert!(list.contains("active") && list.contains("Release builds need the blue flag"), "{list}");
    assert!(list.contains("person at \"Desk\""), "{list}");
    assert!(b.run(&["find", "blue flag", "--kind", "recall"]).contains("person at \"Desk\""));
    b.run(&["index", "--quiet", "--no-global"]);
    let brief = b.run(&["mem", "brief"]);
    assert!(brief.contains("blue flag") && brief.contains("person at \"Desk\""), "{brief}");
    let status: Value = serde_json::from_str(&b.run(&["mem", "sync", "status", "--json"])).unwrap();
    assert_eq!(
        (&status["projects"][0]["notes"], &status["projects"][0]["peers"][0], &status["all"]["on"]),
        (&1.into(), &"other".into(), &false.into())
    );

    a.run(&["mem", "edit", &handle, "Release builds need the green flag"]);
    sync(&a, &b);
    let list = b.run(&["mem", "list"]);
    assert!(list.contains("green flag") && !list.contains("blue flag"), "{list}");
    let raw = |c: &Computer, word: &str| {
        ["fox.db", "fox.db-wal"]
            .iter()
            .any(|f| std::fs::read(c.home.join("store").join(f)).unwrap_or_default().windows(word.len()).any(|w| w == word.as_bytes()))
    };
    assert!(!raw(&a, "blue flag") && !raw(&b, "blue flag"), "an edit leaves the old text in a store");
    b.run(&["mem", "delete", list.split_whitespace().next().unwrap()]);
    sync(&a, &b);
    assert_eq!(a.run(&["mem", "list"]), "");
    assert!(!raw(&a, "green flag") && !raw(&b, "green flag"), "a deletion leaves the text in a store");
}

#[test]
fn sync_commands_need_a_person_and_valid_input() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, _] = pair(tmp.path());
    a.run(&["mem", "sync", "on"]);
    let agent = a.fox(&["mem", "sync", "changes", "--peer", "other"]).env("FOXDB_HARNESS", "codex").output().unwrap();
    assert!(!agent.status.success() && String::from_utf8_lossy(&agent.stderr).contains("requires a person"));
    for (args, input, why) in [
        (&["mem", "sync", "changes"][..], "", "--peer is required"),
        (&["mem", "sync", "changes", "--peer", "a/b"], "", "peer id"),
        (&["mem", "sync", "changes", "--peer", "b", "--max", "0"], "", "--max"),
        (&["mem", "sync", "apply", "--peer", "b"], "", "packet is empty"),
        (&["mem", "sync", "apply", "--peer", "b"], "{\"type\":\"shell\"}\n", "line 1 is not valid"),
        (&["mem", "sync", "on", "--scope", "machine"], "", "never leave"),
        (&["mem", "sync", "on", "missing"], "", "unknown project"),
    ] {
        let error = a.person(args, input).unwrap_err();
        assert!(error.contains(why), "{args:?}: {error}");
    }
}

#[test]
fn only_the_local_status_names_folders() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = pair(tmp.path());
    let root = tmp.path().canonicalize().unwrap();
    for c in [&a, &b] {
        c.run(&["mem", "sync", "on"]);
        let file = c.repo.join("a.rs");
        let text = format!("The entry point is {} here", file.display());
        c.run(&["mem", "note", &text, "--kind", "how-to", "--reason", &format!("Seen in {}", c.repo.display()), "--file", "a.rs"]);
    }
    let mut packets = vec![];
    for _ in 0..3 {
        for (from, to) in [(&a, &b), (&b, &a)] {
            let packet = from.write();
            to.take(&packet);
            packets.push(packet);
        }
    }
    let packets = packets.concat();
    assert!(packets.contains("The entry point is [path] here"));
    for folder in [tmp.path(), &root] {
        assert!(!packets.contains(folder.to_str().unwrap()), "{packets}");
    }
    let format = serde_json::from_str::<Value>(packets.lines().next().unwrap()).unwrap()["format"].clone();
    for c in [&a, &b] {
        let status: Value = serde_json::from_str(&c.run(&["mem", "sync", "status", "--json"])).unwrap();
        let folder = Path::new(status["projects"][0]["folder"].as_str().unwrap());
        assert!(folder.is_absolute());
        assert_eq!(folder.canonicalize().unwrap(), c.repo.canonicalize().unwrap());
        assert!(status["protocol"].is_u64());
        assert_eq!(status["protocol"], format);
        assert!(!c.run(&["mem", "sync", "status"]).contains(root.to_str().unwrap()));
    }
}

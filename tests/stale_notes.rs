use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

#[path = "support/http.rs"]
mod test_http;

struct Lab(tempfile::TempDir);

impl Lab {
    fn new() -> Self {
        let lab = Self(tempfile::tempdir().unwrap());
        std::fs::create_dir(lab.0.path().join("project")).unwrap();
        lab.fox(&["index", "--quiet", "--no-global"]);
        lab
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_fox"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", self.0.path())
            .env("FOXDB_HOME", self.0.path().join("store"))
            .env("FOXDB_NO_DAEMON", "1")
            .env("FOXDB_NO_GLOBAL", "1")
            .current_dir(self.0.path().join("project"));
        command
    }

    fn fox(&self, args: &[&str]) -> String {
        success(self.command().args(args).output().unwrap())
    }

    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.0.path().join("store/fox.db")).unwrap()
    }

    fn note(&self, text: &str, kind: &str, at: i64) -> String {
        let output = success(
            self.command().env("FOXDB_STALE_MODEL", "").args(["mem", "note", text, "--kind", kind, "--agent", "fixture"]).output().unwrap(),
        );
        let id = output.split_whitespace().nth(1).unwrap().to_owned();
        self.date(&id, at);
        id
    }

    fn date(&self, id: &str, at: i64) {
        self.db()
            .execute(
                "UPDATE node SET meta=json_set(meta,'$.confirmed_at',?1,'$.sources[0].date',?3), updated_at=?1 WHERE id=?2",
                (at, row(id), foxdb::mcp::ymd(at)),
            )
            .unwrap();
    }

    fn config(&self, address: &str) {
        std::fs::write(self.0.path().join("store/config.toml"), format!("[memory]\nstale_model = {address:?}\n")).unwrap();
    }

    fn show(&self, id: &str) -> String {
        self.fox(&["mem", "show", id])
    }

    fn person(&self, args: &[&str]) -> String {
        self.person_at(self.command().get_current_dir().unwrap(), args)
    }

    fn person_at(&self, cwd: &std::path::Path, args: &[&str]) -> String {
        let command = self.command();
        let ready = tempfile::NamedTempFile::new().unwrap();
        let script = r#"done=$1; shift; ( while [ ! -s "$done" ]; do sleep 0.01; done; "$@"; echo "$?" > "$done" ) </dev/null &"#;
        let mut child = Command::new("sh")
            .env_clear()
            .envs(command.get_envs().filter_map(|(name, value)| value.map(|value| (name, value))))
            .current_dir(cwd)
            .args(["-c", script, "person"])
            .arg(ready.path())
            .arg(command.get_program())
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        assert!(child.wait().unwrap().success());
        std::fs::write(ready.path(), "ready\n").unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(std::fs::read_to_string(ready.path()).unwrap().trim(), "0", "{}", String::from_utf8_lossy(&output.stderr));
        success(output)
    }
}

fn row(id: &str) -> i64 {
    i64::from_str_radix(id.strip_prefix("g:").unwrap(), 16).unwrap()
}

fn success(output: Output) -> String {
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap()
}

struct Server(TcpListener);

impl Server {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        Self(listener)
    }

    fn address(&self) -> String {
        format!("http://{}", self.0.local_addr().unwrap())
    }

    fn reply(&self, response: Option<f64>, timeout: Duration) -> Option<(Value, TcpStream)> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.0.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                    let (_, body) = test_http::read_request(&mut stream);
                    if let Some(probability) = response {
                        answer(&mut stream, probability);
                    }
                    return Some((body, stream));
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => return None,
                Err(err) => panic!("{err}"),
            }
        }
    }
}

#[test]
fn contradiction_uses_dates_and_marks_show_recall_and_brief() {
    let lab = Lab::new();
    let now = foxdb::db::now();
    let newer = lab.note("Octopus dashboard uses the green theme", "fact", now);
    let older = lab.note("Octopus dashboard uses the blue theme", "fact", now - 86_400);
    let server = Server::new();
    lab.config(&server.address());
    std::thread::scope(|scope| {
        let scan = scope.spawn(|| lab.fox(&["mem", "stale", "notes", &newer]));
        let (request, _) = server.reply(Some(0.9), Duration::from_secs(2)).expect("model request");
        assert_eq!(
            request["state"],
            json!({
                "saved_note":"Octopus dashboard uses the blue theme",
                "newer_note":"Octopus dashboard uses the green theme"
            })
        );
        scan.join().unwrap();
    });
    let mark = format!("may be out of date, see {newer}");
    let stored: (i64, f64, String, i64) = lab
        .db()
        .query_row("SELECT newer, probability, model, checked_at FROM note_staleness WHERE older=?1", [row(&older)], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .unwrap();
    assert_eq!((stored.0, stored.1, stored.2.as_str()), (row(&newer), 0.9, "test-decider"));
    assert!(stored.3 >= now);
    assert!(lab.show(&older).contains(&mark));
    assert!(!lab.show(&newer).contains("may be out of date"));
    let recall = ["find", "octopus dashboard", "--kind", "recall"];
    let marked = lab.fox(&recall);
    let plain = success(lab.command().env("FOXDB_STALE_MODEL", "").args(recall).output().unwrap());
    assert!(marked.contains(&mark));
    assert_eq!(marked.replace(&format!(" · {mark}"), ""), plain);
    assert!(lab.fox(&["mem", "brief"]).contains(&mark));
    for args in [
        vec!["mem", "brief", "--budget", "48"],
        vec!["mem", "show", &older, "--budget", "48"],
        vec!["find", "octopus dashboard", "--kind", "recall", "--budget", "48"],
    ] {
        assert!(lab.fox(&args).len() <= 48 * 4, "{args:?}");
    }
}

fn answer(stream: &mut TcpStream, probability: f64) {
    let reply = json!({"model":"test-decider","answers":{
        "replaced":{"probabilities":{"replaced":probability},"confidence":1.0}
    }})
    .to_string();
    write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{reply}", reply.len()).unwrap();
}

fn scan_pair(lab: &Lab, server: &Server, newer: &str, probability: f64) -> Value {
    std::thread::scope(|scope| {
        let scan = scope.spawn(|| lab.fox(&["mem", "stale", "notes", newer]));
        let (request, _) = server.reply(Some(probability), Duration::from_secs(2)).expect("model request");
        scan.join().unwrap();
        request
    })
}

#[test]
fn plan_and_unrelated_evidence_leave_the_saved_note_alone() {
    for text in ["Plan to switch octopus dashboard to green next quarter", "The octopus dashboard icon is green"] {
        let lab = Lab::new();
        let now = foxdb::db::now();
        let older = lab.note("Octopus dashboard uses the blue theme", "fact", now - 86_400);
        let newer = lab.note(text, "fact", now);
        let server = Server::new();
        lab.config(&server.address());
        let request = scan_pair(&lab, &server, &newer, 0.12);
        assert_eq!(request["state"]["newer_note"], text);
        assert!(!lab.show(&older).contains("may be out of date"));
    }
}

#[test]
fn scans_skip_equal_dates_and_never_swap_the_requested_newer_note() {
    let lab = Lab::new();
    let now = foxdb::db::now();
    let older = lab.note("Octopus dashboard uses the blue theme", "fact", now - 86_400);
    let newer = lab.note("Octopus dashboard uses the green theme", "fact", now);
    let equal = lab.note("Octopus dashboard uses the red theme", "fact", now - now.rem_euclid(86_400));
    let server = Server::new();
    lab.config(&server.address());
    lab.fox(&["mem", "stale", "notes", &older]);
    assert!(server.reply(None, Duration::from_millis(50)).is_none());
    let request = scan_pair(&lab, &server, &newer, 1.0);
    assert_eq!(request["state"]["saved_note"], "Octopus dashboard uses the blue theme");
    assert!(server.reply(None, Duration::from_millis(50)).is_none());
    assert!(!lab.show(&equal).contains("may be out of date"));
}

#[test]
fn editing_or_deleting_either_note_clears_the_mark() {
    for (verb, change_older) in [("edit", true), ("edit", false), ("delete", false)] {
        let lab = Lab::new();
        let now = foxdb::db::now();
        let older = lab.note("Octopus dashboard uses the blue theme", "fact", now - 86_400);
        let newer = lab.note("Octopus dashboard uses the green theme", "fact", now);
        let server = Server::new();
        lab.config(&server.address());
        scan_pair(&lab, &server, &newer, 0.85);
        assert!(lab.show(&older).contains("may be out of date"));
        let changed = if change_older { &older } else { &newer };
        if verb == "edit" {
            lab.person(&["mem", verb, changed, "Octopus dashboard uses the yellow theme"]);
        } else {
            lab.person(&["mem", verb, changed]);
        }
        assert!(!lab.show(&older).contains("may be out of date"));
    }
}

#[test]
fn a_person_can_dismiss_a_pair_without_a_retry() {
    let lab = Lab::new();
    let now = foxdb::db::now();
    let older = lab.note("Octopus dashboard uses the blue theme", "fact", now - 86_400);
    let newer = lab.note("Octopus dashboard uses the green theme", "fact", now);
    let server = Server::new();
    lab.config(&server.address());
    scan_pair(&lab, &server, &newer, 0.85);
    assert!(lab.show(&older).contains("may be out of date"));
    let agent = lab.command().args(["mem", "still-true", &older, &newer, "--agent", "fixture"]).output().unwrap();
    assert!(!agent.status.success());
    lab.person(&["mem", "still-true", &older, &newer]);
    assert!(!lab.show(&older).contains("may be out of date"));
    lab.fox(&["mem", "stale", "notes", &newer]);
    assert!(server.reply(None, Duration::from_millis(50)).is_none());
}

#[test]
fn secrets_and_unverified_notes_and_preferences_stay_off_the_wire() {
    let lab = Lab::new();
    let now = foxdb::db::now();
    let older = lab.note("Octopus dashboard uses the blue theme", "fact", now - 172_800);
    let secret = lab.note("Octopus dashboard needs special protection", "fact", now - 86_400);
    let unverified = lab.note("Octopus dashboard uses icons", "fact", now - 86_400);
    lab.note("Octopus dashboard must use yellow", "preference", now - 86_400);
    let rule = lab.person(&["mem", "note", "Octopus dashboard uses the approved theme", "--kind", "decision", "--reason", "Team rule"]);
    lab.date(rule.split_whitespace().nth(1).unwrap(), now - 86_400);
    let unapproved_decision = lab.fox(&[
        "mem",
        "note",
        "Octopus dashboard uses the purple theme",
        "--kind",
        "decision",
        "--reason",
        "Proposed design",
        "--agent",
        "fixture",
    ]);
    let unapproved_decision = unapproved_decision.split_whitespace().nth(1).unwrap();
    lab.date(unapproved_decision, now - 86_400);
    let newer = lab.note("Octopus dashboard uses the green theme", "fact", now);
    lab.db()
        .execute("UPDATE node SET meta=json_set(meta,'$.text','Octopus dashboard password=lantern') WHERE id=?1", [row(&secret)])
        .unwrap();
    lab.db().execute("UPDATE node SET meta=json_remove(meta,'$.person') WHERE id=?1", [row(&unverified)]).unwrap();
    let server = Server::new();
    lab.config(&server.address());
    let request = scan_pair(&lab, &server, &newer, 0.99);
    assert_eq!(request["state"]["saved_note"], "Octopus dashboard uses the blue theme");
    let unexpected = server.reply(None, Duration::from_millis(50));
    assert!(unexpected.is_none(), "unexpected model request: {:?}", unexpected.map(|(request, _)| request));
    assert!(lab.show(&older).contains("may be out of date"));
    lab.fox(&["mem", "stale", "notes", unapproved_decision]);
    assert!(server.reply(None, Duration::from_millis(50)).is_none());
    let hidden_input = lab.note("Octopus dashboard needs special setup", "fact", now);
    lab.db()
        .execute("UPDATE node SET meta=json_set(meta,'$.text','Octopus dashboard password=lantern') WHERE id=?1", [row(&hidden_input)])
        .unwrap();
    lab.fox(&["mem", "stale", "notes", &hidden_input]);
    assert!(server.reply(None, Duration::from_millis(50)).is_none());
}

#[test]
fn saves_finish_while_the_model_is_waiting_to_reply() {
    let lab = Lab::new();
    let older = lab.note("Octopus dashboard uses the blue theme", "fact", foxdb::db::now() - 86_400);
    let server = Server::new();
    let mut child = lab
        .command()
        .env("FOXDB_STALE_MODEL", server.address())
        .args(["mem", "note", "Octopus dashboard uses the green theme", "--agent", "fixture"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (_, mut stream) = server.reply(None, Duration::from_secs(2)).expect("background model request");
    let deadline = Instant::now() + Duration::from_millis(140);
    while child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "save waited for the model");
        std::thread::sleep(Duration::from_millis(5));
    }
    let saved = success(child.wait_with_output().unwrap());
    answer(&mut stream, 0.99);
    let newer = saved.split_whitespace().nth(1).unwrap();
    lab.config(&server.address());
    let deadline = Instant::now() + Duration::from_secs(2);
    while !lab.show(&older).contains(&format!("may be out of date, see {newer}")) {
        assert!(Instant::now() < deadline, "background scan did not store a mark");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn machine_scope_is_checked_without_mixing_scopes() {
    let lab = Lab::new();
    let now = foxdb::db::now();
    let saved = lab.person(&["mem", "note", "Octopus dashboard uses the blue theme", "--scope", "machine"]);
    let older = saved.split_whitespace().nth(1).unwrap();
    lab.date(older, now - 86_400);
    lab.db().execute("UPDATE node SET meta=json_set(meta,'$.person',json('false')) WHERE id=?1", [row(older)]).unwrap();
    let project = lab.note("Octopus dashboard uses the yellow theme", "fact", now - 86_400);
    let saved = lab.person(&["mem", "note", "Octopus dashboard uses the green theme", "--scope", "machine"]);
    let newer = saved.split_whitespace().nth(1).unwrap();
    let server = Server::new();
    lab.config(&server.address());
    let request = scan_pair(&lab, &server, newer, 0.99);
    assert_eq!(request["state"]["saved_note"], "Octopus dashboard uses the blue theme");
    assert!(lab.show(older).contains(&format!("may be out of date, see {newer}")));
    assert!(!lab.show(&project).contains("may be out of date"));
    assert!(server.reply(None, Duration::from_millis(50)).is_none());
}

#[test]
fn a_reply_for_an_edited_note_is_discarded() {
    let lab = Lab::new();
    let now = foxdb::db::now();
    let older = lab.note("Octopus dashboard uses the blue theme", "fact", now - 86_400);
    let newer = lab.note("Octopus dashboard uses the green theme", "fact", now);
    let server = Server::new();
    lab.config(&server.address());
    std::thread::scope(|scope| {
        let scan = scope.spawn(|| lab.fox(&["mem", "stale", "notes", &newer]));
        let (_, mut stream) = server.reply(None, Duration::from_secs(2)).expect("model request");
        lab.db()
            .execute("UPDATE node SET meta=json_set(meta,'$.text','Octopus dashboard uses both themes') WHERE id=?1", [row(&older)])
            .unwrap();
        answer(&mut stream, 0.99);
        scan.join().unwrap();
    });
    let shown = lab.show(&older);
    assert!(shown.contains("uses both themes"));
    assert!(!shown.contains("may be out of date"));
}

#[test]
fn a_persons_how_to_is_protected() {
    let lab = Lab::new();
    let person_note = |text| {
        let saved = lab.person(&["mem", "note", text, "--kind", "how-to"]);
        saved.split_whitespace().nth(1).unwrap().to_owned()
    };
    let older = person_note("Always use the blue theme for the octopus dashboard");
    lab.date(&older, foxdb::db::now() - 86_400);
    let newer = person_note("Always use the green theme for the octopus dashboard");
    let server = Server::new();
    lab.config(&server.address());
    std::thread::scope(|scope| {
        let scan = scope.spawn(|| lab.fox(&["mem", "stale", "notes", &newer]));
        server.reply(Some(0.99), Duration::from_millis(400));
        scan.join().unwrap();
    });
    assert!(!lab.show(&older).contains("may be out of date"));
}

#[test]
fn saving_skips_a_held_scheduler_turn() {
    let lab = Lab::new();
    let locks = lab.0.path().join("store/locks");
    std::fs::create_dir_all(&locks).unwrap();
    let turn = std::fs::File::create(locks.join("stale-notes.turn")).unwrap();
    turn.lock().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut child = lab
        .command()
        .env("FOXDB_STALE_MODEL", "http://127.0.0.1:1")
        .args(["mem", "note", "Octopus dashboard uses the green theme", "--agent", "fixture"])
        .spawn()
        .unwrap();
    let status = loop {
        let status = child.try_wait().unwrap();
        if status.is_some() || Instant::now() >= deadline {
            break status;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    drop(turn);
    child.wait().unwrap();
    assert!(status.is_some_and(|status| status.success()), "save waited for scheduler lock");
}

#[test]
fn manual_scan_migrates_a_version_54_store() {
    let lab = Lab::new();
    let now = foxdb::db::now();
    let older = lab.note("Octopus dashboard uses the blue theme", "fact", now - 86_400);
    let newer = lab.note("Octopus dashboard uses the green theme", "fact", now);
    lab.db()
        .execute_batch(
            "DROP TRIGGER IF EXISTS forget_deleted_note_staleness;
         DROP TRIGGER IF EXISTS forget_changed_note_staleness;
         DROP TABLE IF EXISTS note_staleness;
         PRAGMA user_version = 54;",
        )
        .unwrap();
    let server = Server::new();
    lab.config(&server.address());
    scan_pair(&lab, &server, &newer, 0.99);
    assert_eq!(lab.db().pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0)).unwrap(), foxdb::db::LATEST);
    assert!(lab.show(&older).contains("may be out of date"));
}

#[test]
fn a_person_can_dismiss_a_global_pair_from_another_project() {
    let lab = Lab::new();
    let note = |text| {
        let saved = lab.person(&["mem", "note", text, "--scope", "all"]);
        saved.split_whitespace().nth(1).unwrap().to_owned()
    };
    let older = note("Octopus dashboard uses the blue theme");
    lab.date(&older, foxdb::db::now() - 86_400);
    lab.db().execute("UPDATE node SET meta=json_set(meta,'$.person',json('false')) WHERE id=?1", [row(&older)]).unwrap();
    let newer = note("Octopus dashboard uses the green theme");
    let server = Server::new();
    lab.config(&server.address());
    scan_pair(&lab, &server, &newer, 0.99);
    let other = lab.0.path().join("other");
    std::fs::create_dir(&other).unwrap();
    success(lab.command().current_dir(&other).args(["index", "--quiet", "--no-global"]).output().unwrap());
    let show = || success(lab.command().current_dir(&other).args(["mem", "show", &older]).output().unwrap());
    assert!(show().contains("may be out of date"));
    lab.person_at(&other, &["mem", "still-true", &older, &newer]);
    assert!(!show().contains("may be out of date"));
    lab.fox(&["mem", "stale", "notes", &newer]);
    assert!(server.reply(None, Duration::from_millis(50)).is_none());
}

#[test]
fn warm_recall_uses_the_clients_current_setting() {
    let lab = Lab::new();
    let now = foxdb::db::now();
    let older = lab.note("Octopus dashboard uses the blue theme", "fact", now - 86_400);
    let newer = lab.note("Octopus dashboard uses the green theme", "fact", now);
    let recall = ["find", "octopus dashboard", "--kind", "recall"];
    let start = || {
        let command = lab.command();
        let child = Command::new(env!("CARGO_BIN_EXE_foxd"))
            .env_clear()
            .envs(command.get_envs().filter_map(|(key, value)| value.map(|value| (key, value))))
            .current_dir(command.get_current_dir().unwrap())
            .spawn()
            .unwrap();
        let daemon = Daemon(child);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !lab.fox(&["daemon", "status"]).starts_with("foxd running") {
            assert!(Instant::now() < deadline, "daemon never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        daemon
    };
    let warm_recall = || success(lab.command().env_remove("FOXDB_NO_DAEMON").args(recall).output().unwrap());
    let daemon = start();
    let plain = warm_recall();
    let server = Server::new();
    lab.config(&server.address());
    scan_pair(&lab, &server, &newer, 0.99);
    let mark = format!("may be out of date, see {newer}");
    assert!(lab.show(&older).contains(&mark));
    let after_enable = warm_recall();
    drop(daemon);
    let _daemon = start();
    assert!(warm_recall().contains(&mark));
    std::fs::remove_file(lab.0.path().join("store/config.toml")).unwrap();
    let after_disable = warm_recall();
    assert!(after_enable.contains(&mark), "{after_enable}");
    assert_eq!(after_disable, plain);
}

#[test]
fn an_empty_override_still_routes_to_the_daemon() {
    use std::os::unix::net::UnixListener;
    let lab = Lab::new();
    let listener = UnixListener::bind(lab.0.path().join("store/foxd.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    std::thread::scope(|scope| {
        let server = scope.spawn(|| {
            let deadline = Instant::now() + Duration::from_millis(800);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(err) => panic!("client bypassed daemon: {err}"),
                }
            };
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut line = String::new();
            BufReader::new(&mut stream).read_line(&mut line).unwrap();
            writeln!(stream, "{}", json!({"code": 0, "out": "warm routing\n"})).unwrap();
        });
        let output = success(
            lab.command()
                .env_remove("FOXDB_NO_DAEMON")
                .env("FOXDB_STALE_MODEL", "")
                .args(["find", "octopus dashboard", "--kind", "recall"])
                .output()
                .unwrap(),
        );
        server.join().unwrap();
        assert_eq!(output, "warm routing\n");
    });
}

struct Daemon(std::process::Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

use super::*;
use crate::memory::Draft;
use std::path::PathBuf;

struct Store {
    name: &'static str,
    c: Connection,
    root: PathBuf,
    p: Project,
}

fn git(root: &Path, args: &[&str]) {
    let done = crate::gitsnap::command(root)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(done.status.success(), "{args:?}: {}", String::from_utf8_lossy(&done.stderr));
}

fn store(name: &'static str, root: &Path) -> Store {
    let c = Connection::open_in_memory().unwrap();
    db::migrate(&c).unwrap();
    let p = project::ensure(&c, &project::locate(root)).unwrap();
    Store { name, c, root: p.root.clone(), p }
}

/// The same repository on `N` computers, with sync on.
fn computers<const N: usize>(tmp: &tempfile::TempDir) -> [Store; N] {
    let names = ["one", "two", "three"];
    let first = tmp.path().join("one/app");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::write(first.join("a.rs"), "fn a() {}\n").unwrap();
    git(&first, &["init", "-q", "-b", "main"]);
    git(&first, &["add", "."]);
    git(&first, &["commit", "-qm", "first"]);
    git(&first, &["remote", "add", "origin", "https://someone:hunter@Example.com/team/app.git"]);
    std::array::from_fn(|i| {
        let root = tmp.path().join(names[i]).join(if i == 0 { "app" } else { "elsewhere" });
        if i > 0 {
            std::fs::create_dir_all(root.parent().unwrap()).unwrap();
            let status = std::process::Command::new("cp").arg("-r").arg(&first).arg(&root).status().unwrap();
            assert!(status.success());
            git(&root, &["remote", "set-url", "origin", "git@example.com:team/app"]);
        }
        let s = store(names[i], &root);
        s.on();
        s
    })
}

fn draft(text: &str) -> Draft {
    Draft {
        text: text.into(),
        kind: Some("fact".into()),
        reason: None,
        scope: None,
        source_type: None,
        source_ref: None,
        file: None,
        error: None,
        supersedes: None,
    }
}

type View = BTreeMap<String, (bool, String, bool, String, Vec<String>, Option<String>)>;

impl Store {
    fn on(&self) {
        set(&self.c, Some(&self.p), true).unwrap();
    }

    fn save(&self, d: Draft, person: bool) -> i64 {
        let author = if person { "person" } else { "helper" };
        memory::save(&self.c, &self.p, &self.root, d, author, Some("session-secret-1"), person).unwrap()
    }

    fn note(&self, text: &str) -> i64 {
        self.save(draft(text), true)
    }

    fn decide(&self, text: &str, over: Option<i64>, person: bool) -> i64 {
        let supersedes = over.map(|id| query::handle("memory", id));
        self.save(Draft { kind: Some("decision".into()), reason: Some("it fits".into()), supersedes, ..draft(text) }, person)
    }

    fn edit(&self, id: i64, text: &str) {
        memory::edit(&self.c, &self.p, id, text).unwrap();
    }

    fn delete(&self, id: i64) {
        memory::delete(&self.c, &self.p, id).unwrap();
    }

    fn find(&self, text: &str) -> Option<i64> {
        self.c
            .query_row("SELECT id FROM node WHERE kind = 'memory' AND json_extract(meta, '$.text') = ?1", [text], |r| r.get(0))
            .optional()
            .unwrap()
    }

    fn get(&self, id: i64) -> Note {
        memory::load(&self.c, id).unwrap().unwrap().1
    }

    fn write(&self, to: &Store) -> String {
        changes(&self.c, to.name, MAX_NOTES).unwrap()
    }

    fn take(&self, from: &Store, packet: &str) -> serde_json::Value {
        serde_json::from_str(&apply(&self.c, from.name, packet.as_bytes()).unwrap()).unwrap()
    }

    fn view(&self) -> View {
        let gid = |id: Option<i64>| gid_of(&self.c, id).unwrap();
        let mut stmt = self.c.prepare(&format!("{ROW} WHERE space = ?1")).unwrap();
        let rows: Vec<Row> = stmt.query_map([self.p.id], row).unwrap().map(Result::unwrap).collect();
        rows.into_iter()
            .map(|r| {
                let Some(id) = r.node else { return (r.gid, (r.deleted, String::new(), false, String::new(), vec![], None)) };
                let note = self.get(id);
                let links = format!("{:?} {:?} {}", gid(note.supersedes), gid(note.proposed_for), note.superseded_by.is_some());
                let others = others(&self.c, id).unwrap().into_iter().map(|o| o.1).collect();
                (r.gid, (false, note.text, note.person == Some(true), links, others, gid(note.superseded_by)))
            })
            .collect()
    }
}

/// Exchange packets until neither side has anything for the other.
fn sync(a: &Store, b: &Store) {
    for _ in 0..12 {
        let there = b.take(a, &a.write(b));
        let back = a.take(b, &b.write(a));
        assert_eq!((&there["refused"], &back["refused"]), (&json!(0), &json!(0)), "{there} {back}");
        if there["again"] == false && back["again"] == false {
            return;
        }
    }
    panic!("sync does not come to rest");
}

#[test]
fn notes_edits_and_deletions_follow_without_private_details() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    let id = a.save(Draft { file: Some("a.rs".into()), error: Some("E0425 missing".into()), ..draft("Alpha needs beta") }, true);
    a.note("Configuration lives in /srv/secret-place/app.toml today");
    sync(&a, &b);
    let packet = a.write(&b);
    let there = b.find("Alpha needs beta").unwrap();
    let note = b.get(there);
    assert_eq!((note.project.as_str(), note.origin, note.file.as_deref()), (b.p.name.as_str(), b.p.id, Some("a.rs")));
    assert!(memory::brief_with(&config::Config::default(), &b.c, &b.p, &b.root).unwrap().iter().any(|l| l.contains("Alpha needs beta")));
    assert!(b.find("Configuration lives in [path] today").is_some());
    b.c.execute("DELETE FROM sync_cursor", []).unwrap();
    a.take(&b, &b.write(&a));
    for private in ["session-secret", "secret-place", "hunter", "someone", tmp.path().to_str().unwrap(), "elsewhere", "Example.com"] {
        assert!(!a.write(&b).contains(private) && !packet.contains(private), "{private}");
    }
    // Freshness is judged against this computer's own file.
    std::fs::write(b.root.join("a.rs"), "fn changed() {}\n").unwrap();
    assert!(memory::changed(&b.c, &b.p, &b.root).unwrap().contains("a.rs"));
    assert!(memory::changed(&a.c, &a.p, &a.root).unwrap().is_empty());

    b.edit(there, "Alpha needs gamma");
    sync(&a, &b);
    assert_eq!(a.get(id).text, "Alpha needs gamma");
    assert_eq!(a.get(id).sources[0].session.as_deref(), Some("session-secret-1"));
    a.delete(id);
    sync(&a, &b);
    assert!(b.find("Alpha needs gamma").is_none());
    let stone = b.write(&a);
    assert!(!stone.contains("gamma"), "{stone}");
}

#[test]
fn a_confirmation_keeps_the_version_and_a_repeated_packet_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    b.take(&a, &a.write(&b));
    a.take(&b, &b.write(&a));
    a.note("Use tabs");
    let packet = a.write(&b);
    assert_eq!(b.take(&a, &packet)["added"], 1);
    let before = b.view();
    let again = b.take(&a, &packet);
    assert_eq!((&again["added"], &again["unchanged"]), (&json!(0), &json!(1)));
    assert_eq!(b.view(), before);
    a.save(Draft { source_type: Some("commit".into()), source_ref: Some("abcdef1".into()), ..draft("Use tabs") }, true);
    sync(&a, &b);
    let note = b.get(b.find("Use tabs").unwrap());
    assert_eq!(note.sources.len(), 2);
    assert!(others(&b.c, b.find("Use tabs").unwrap()).unwrap().is_empty());
    // Saving the same text here confirms the shared note.
    assert_eq!(b.note("Use tabs"), b.find("Use tabs").unwrap());
}

#[test]
fn two_edits_give_the_same_winner_and_keep_the_other_text() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b, c] = computers(&tmp);
    let id = a.note("Port is one");
    sync(&a, &b);
    sync(&a, &c);
    a.edit(id, "Port is two");
    b.edit(b.find("Port is one").unwrap(), "Port is three");
    c.edit(c.find("Port is one").unwrap(), "Port is four");
    sync(&a, &b);
    sync(&b, &c);
    sync(&a, &c);
    sync(&a, &b);
    assert_eq!(a.view(), b.view());
    assert_eq!(a.view(), c.view());
    let (_, text, _, _, others, _) = a.view().into_values().next().unwrap();
    let all: BTreeSet<String> = others.into_iter().chain([text]).collect();
    assert_eq!(all, ["Port is four", "Port is three", "Port is two"].map(String::from).into());
    let shown = memory::read(&a.c, id, &a.root, 500, 0, false).unwrap().unwrap();
    assert_eq!(shown.matches("Other version (person)").count(), 2, "{shown}");
}

#[test]
fn a_person_beats_an_agent_and_an_agent_stays_an_agent() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    let first = a.decide("Store in files", None, false);
    sync(&a, &b);
    // On one computer a person takes the decision over while an agent replaces it on the other.
    a.edit(first, "Store in one file");
    b.decide("Store in memory", b.find("Store in files"), false);
    for i in 0..5 {
        b.decide(&format!("Unrelated {i}"), None, false);
    }
    sync(&a, &b);
    assert_eq!(a.view(), b.view());
    for s in [&a, &b] {
        let kept = s.get(s.find("Store in one file").unwrap());
        assert!(kept.superseded_by.is_none() && kept.person == Some(true));
        let agent = s.get(s.find("Store in memory").unwrap());
        assert_eq!((agent.person, agent.proposed_for), (Some(false), s.find("Store in one file")));
    }
}

#[test]
fn two_replacements_leave_one_active_decision() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    let old = a.decide("Use one", None, true);
    sync(&a, &b);
    a.decide("Use two", Some(old), true);
    b.decide("Use three", b.find("Use one"), true);
    sync(&a, &b);
    assert_eq!(a.view(), b.view());
    let active = |s: &Store| {
        ["Use one", "Use two", "Use three"].into_iter().filter(|t| s.get(s.find(t).unwrap()).superseded_by.is_none()).collect::<Vec<_>>()
    };
    let [winner] = active(&a)[..] else { panic!("{:?}", active(&a)) };
    // A later decision stands, whatever lost before it.
    b.decide("Use four", b.find(winner), true);
    sync(&a, &b);
    assert_eq!(active(&a), Vec::<&str>::new());
    assert!(a.get(a.find("Use four").unwrap()).superseded_by.is_none());
    // Deleting the active decision leaves the ones before it superseded.
    a.delete(a.find("Use four").unwrap());
    sync(&a, &b);
    assert!(b.get(b.find(winner).unwrap()).superseded_by.is_some());
    assert_eq!(a.view(), b.view());
}

#[test]
fn a_deleted_note_does_not_return_from_an_offline_computer_or_a_backup() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b, c] = computers(&tmp);
    a.note("Old secret plan");
    let kept = a.note("Kept text");
    sync(&a, &b);
    sync(&a, &c);
    let mut backup = Connection::open_in_memory().unwrap();
    rusqlite::backup::Backup::new(&b.c, &mut backup).unwrap().run_to_completion(1000, std::time::Duration::ZERO, None).unwrap();
    a.delete(a.find("Old secret plan").unwrap());
    a.edit(kept, "Newer text");
    c.edit(c.find("Old secret plan").unwrap(), "Old secret plan, revised");
    sync(&a, &b);
    b.note("Written after the backup");
    sync(&a, &b);
    let b = Store { c: backup, ..b };
    b.note("Written after the restore");
    sync(&a, &b);
    sync(&a, &c);
    sync(&b, &c);
    for s in [&a, &b, &c] {
        assert!(s.find("Old secret plan").is_none() && s.find("Old secret plan, revised").is_none(), "{}", s.name);
        for text in ["Newer text", "Written after the backup", "Written after the restore"] {
            assert!(s.find(text).is_some(), "{} lacks {text}", s.name);
        }
    }
    assert_eq!(a.view(), b.view());
}

#[test]
fn only_projects_that_are_on_at_both_ends_are_read_or_changed() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    set(&b.c, Some(&b.p), false).unwrap();
    a.note("Not for two yet");
    b.take(&a, &a.write(&b));
    a.take(&b, &b.write(&a));
    assert!(!a.write(&b).contains("Not for two yet"));
    b.on();
    a.take(&b, &b.write(&a));
    let packet = a.write(&b);
    assert!(packet.contains("Not for two yet"));
    set(&b.c, Some(&b.p), false).unwrap();
    assert_eq!(b.take(&a, &packet)["skipped"], 1);
    assert!(b.find("Not for two yet").is_none());
    b.on();
    memory::set_enabled(&b.c, Some(&b.p), "capture", false).unwrap();
    assert_eq!(b.take(&a, &packet)["skipped"], 1);
    memory::set_enabled(&b.c, Some(&b.p), "capture", true).unwrap();
    sync(&a, &b);
    assert!(b.find("Not for two yet").is_some());
    memory::set_enabled(&b.c, Some(&b.p), "show", false).unwrap();
    assert!(memory::brief_with(&config::Config::default(), &b.c, &b.p, &b.root).unwrap().is_empty());

    let wide = |scope: &str, text: &str| a.save(Draft { scope: Some(scope.into()), ..draft(text) }, true);
    wide("machine", "Only on this machine");
    wide("all", "For every project");
    set(&a.c, None, true).unwrap();
    sync(&a, &b);
    assert!(b.find("For every project").is_none());
    set(&b.c, None, true).unwrap();
    sync(&a, &b);
    assert_eq!(b.get(b.find("For every project").unwrap()).scope, "all");
    assert!(b.find("Only on this machine").is_none());
}

#[test]
fn projects_match_by_repository_and_others_wait_for_a_mapping() {
    for (url, name) in [
        ("https://u:p@Host.org:8443/a/b.git", Some("host.org/a/b")),
        ("git@host.org:a/b.git", Some("host.org/a/b")),
        ("ssh://git@host.org:22/a/b/", Some("host.org/a/b")),
        ("https://host.org/a/b?token=x", Some("host.org/a/b")),
        ("/srv/repos/b", None),
        ("../b.git", None),
        ("file:///srv/b", None),
    ] {
        assert_eq!(remote_name(url).as_deref(), name, "{url}");
    }
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    let plain = tmp.path().join("two/plain");
    std::fs::create_dir(&plain).unwrap();
    let c = store("three", &plain);
    c.on();
    c.note("From a plain folder");
    a.take(&c, &c.write(&a));
    let waiting = c.take(&a, &a.write(&c));
    assert_eq!(waiting["waiting"][0]["label"], "app");
    let key = waiting["waiting"][0]["key"].as_str().unwrap();
    map(&c.c, key, &c.p).unwrap();
    sync(&a, &c);
    sync(&a, &b);
    assert!(b.find("From a plain folder").is_some());
    // The same repository twice on one computer would merge two separate memories.
    let again = tmp.path().join("one/again");
    assert!(std::process::Command::new("cp").arg("-r").arg(&a.root).arg(&again).status().unwrap().success());
    git(&again, &["remote", "set-url", "origin", "https://example.com/team/app"]);
    let p = project::ensure(&a.c, &project::locate(&again)).unwrap();
    assert!(set(&a.c, Some(&p), true).unwrap_err().to_string().contains("already syncs"));
}

#[test]
fn small_and_cut_packets_continue_where_they_stopped() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    b.take(&a, &a.write(&b));
    a.take(&b, &b.write(&a));
    for i in 0..10 {
        a.note(&format!("Fact number {i}"));
    }
    let count = || b.c.query_row("SELECT COUNT(*) FROM node WHERE kind = 'memory'", [], |r| r.get::<_, i64>(0)).unwrap();
    let page = changes(&a.c, b.name, 4).unwrap();
    assert!(page.contains("\"more\":true"));
    let cut = page.match_indices('\n').nth(3).unwrap().0 + 40;
    let got = b.take(&a, &page[..cut]);
    assert_eq!((&got["added"], &got["complete"]), (&json!(2), &json!(false)));
    a.take(&b, &b.write(&a));
    let mut seen = vec![count()];
    for _ in 0..3 {
        let page = changes(&a.c, b.name, 4).unwrap();
        assert!(!page.contains("Fact number 0"), "the page repeats what arrived");
        b.take(&a, &page);
        a.take(&b, &b.write(&a));
        seen.push(count());
    }
    assert_eq!(seen, [2, 6, 10, 10]);
    // A page that skips ahead is used but does not move the cursor over the gap.
    a.note("Lost page");
    let lost = a.write(&b);
    let token = b.take(&a, &lost)["cursor"].clone();
    b.c.execute("UPDATE sync_cursor SET have = NULL", []).unwrap();
    a.c.execute("UPDATE sync_cursor SET ack = ?1", [token.as_object().unwrap().values().next().unwrap().as_str()]).unwrap();
    a.note("Later page");
    assert_eq!(b.take(&a, &a.write(&b))["cursor"], json!({}));
    assert!(b.find("Later page").is_some());
}

#[test]
fn a_hostile_packet_changes_nothing_it_may_not() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    sync(&a, &b);
    let own = b.save(draft("An agent wrote this"), false);
    sync(&a, &b);
    b.write(&a);
    let rec = by_node(&b.c, own).unwrap().unwrap();
    let key = spaces(&b.c).unwrap()[0].keys[0].clone();
    let device = format!("d{}", "a".repeat(32));
    let good = json!({"type": "note", "id": "b".repeat(32), "seq": 1, "origin": device, "born": 5, "kind": "fact", "versions": [{
        "stamp": {"id": "c".repeat(16), "clock": 5, "device": device, "past": []}, "person": false, "confirmed": 1,
        "body": {"durable": true, "text": "Fine text", "sources": [{"kind": "session", "person": false, "date": "2026-01-02"}]}}]});
    let send = |note: &serde_json::Value, key: &str| {
        let hello = json!({"type": "hello", "format": 1, "device": device, "projects": []});
        let project = json!({"type": "project", "key": key, "from": null, "mark": format!("m{}", "e".repeat(32))});
        apply(&b.c, "evil", format!("{hello}\n{project}\n{note}\n{}\n", json!({"type": "end", "notes": 1, "more": false})).as_bytes())
    };
    let rows = || b.c.query_row("SELECT group_concat(meta) FROM node WHERE kind = 'memory'", [], |r| r.get::<_, String>(0)).unwrap();
    let before = rows();
    let with = |path: &str, value: serde_json::Value| {
        let mut note = good.clone();
        *note.pointer_mut(path).unwrap_or_else(|| panic!("{path}")) = value;
        note
    };
    let body = |field: &str, value: serde_json::Value| {
        let mut note = good.clone();
        note["versions"][0]["body"][field] = value;
        note
    };
    for (what, note) in [
        ("path", body("file", json!("../../etc/passwd"))),
        ("absolute path", body("file", json!("/etc/passwd"))),
        ("denied file", body("file", json!(".env"))),
        ("secret", body("text", json!("password: hunter2hunter2"))),
        ("long text", body("text", json!("x ".repeat(2000)))),
        ("empty text", body("text", json!(" \n "))),
        ("short marker", body("error", json!("a"))),
        ("person source", with("/versions/0/body/sources/0/person", json!(true))),
        ("kind", with("/kind", json!("system"))),
        ("clock", with("/versions/0/stamp/clock", json!(i64::MAX))),
        ("id", with("/id", json!("'; DROP TABLE node; --"))),
        ("date", with("/versions/0/body/sources/0/date", json!("yesterday\n"))),
        ("no version", with("/versions", json!([]))),
    ] {
        let done: serde_json::Value = serde_json::from_str(&send(&note, &key).unwrap()).unwrap();
        assert_eq!(done["refused"], 1, "{what}: {done}");
        assert_eq!(rows(), before, "{what}");
    }
    let mut unknown = good.clone();
    unknown["scope"] = json!("all");
    assert!(send(&unknown, &key).is_err());
    assert!(send(&with("/seq", json!("1")), &key).is_err());
    assert!(apply(&b.c, "../x", b"").is_err());
    assert!(apply(&b.c, "evil", &vec![b'x'; MAX_PACKET + 1]).is_err());
    assert!(apply(&b.c, "evil", b"{\"type\":\"end\",\"notes\":0,\"more\":false}\n").is_err());

    // The same version cannot turn from an agent's into a person's, or change its text.
    let state = rec.state.unwrap();
    let mut forged = good.clone();
    forged["id"] = json!(rec.gid);
    forged["versions"][0]["stamp"]["id"] = json!(state.top.id);
    forged["versions"][0]["person"] = json!(true);
    forged["versions"][0]["body"]["text"] = json!("An agent wrote this");
    assert!(send(&forged, &key).unwrap().contains("changed its text or author"));
    // Nor can a packet reach a note of a project it does not name.
    set(&b.c, None, true).unwrap();
    forged["versions"][0]["stamp"]["id"] = json!("f".repeat(16));
    assert!(send(&forged, "all").unwrap().contains("another project"));
    let mut wide = good.clone();
    wide["id"] = json!("9".repeat(32));
    assert!(send(&wide, "all").unwrap().contains("agents can save only to project scope"));
    assert_eq!(rows(), before);

    let clean = body("text", json!("Fine\u{1b}[31m text\u{202e} here"));
    assert!(send(&clean, &key).unwrap().contains("\"added\":1"));
    let added: String = b.c.query_row("SELECT name FROM node WHERE kind = 'memory' ORDER BY id DESC LIMIT 1", [], |r| r.get(0)).unwrap();
    assert!(!added.chars().any(|c| c.is_control() || c == '\u{202e}'), "{added:?}");
}

#[test]
fn eviction_stays_local_and_the_limit_holds_for_received_notes() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    for i in 0..150 {
        a.save(draft(&format!("Agent one fact {i}")), false);
        b.save(draft(&format!("Agent two fact {i}")), false);
    }
    let own = b.note("A person's note");
    sync(&a, &b);
    let count = |s: &Store, what: &str| -> i64 { s.c.query_row(&format!("SELECT COUNT(*) FROM {what}"), [], |r| r.get(0)).unwrap() };
    for s in [&a, &b] {
        assert_eq!(count(s, "node WHERE kind = 'memory' AND json_extract(meta, '$.person') = 0"), 200, "{}", s.name);
        assert_eq!(count(s, "sync_note WHERE deleted = 1"), 0, "{}", s.name);
    }
    assert_eq!(b.get(own).text, "A person's note");
}

#[test]
fn notes_written_by_an_older_fox_are_found_by_their_content() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    let id = a.note("Seen by both");
    let gone = a.note("Deleted by the older fox");
    sync(&a, &b);
    a.c.execute("UPDATE node SET meta = json_set(meta, '$.text', 'Changed by the older fox') WHERE id = ?1", [id]).unwrap();
    a.c.execute("DELETE FROM node WHERE id = ?1", [gone]).unwrap();
    a.c.execute("DELETE FROM sync_note WHERE node_id = ?1", [a.note("No record")]).unwrap();
    sync(&a, &b);
    assert!(b.find("Changed by the older fox").is_some() && b.find("No record").is_some());
    assert!(b.find("Seen by both").is_none() && b.find("Deleted by the older fox").is_none());
}

#[test]
fn an_upgraded_store_and_its_older_backup_know_the_same_notes() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    let old = a.decide("Use one", None, true);
    let new = a.decide("Use two", Some(old), true);
    a.note("Plain fact");
    a.delete(new);
    a.save(Draft { scope: Some("machine".into()), ..draft("Machine fact") }, true);
    let tables = ["sync_note", "sync_space", "sync_peer", "sync_cursor", "sync_mark"];
    for table in tables {
        a.c.execute_batch(&format!("DROP TABLE {table}")).unwrap();
    }
    a.c.execute_batch("DELETE FROM meta WHERE k GLOB 'sync_*'; PRAGMA user_version = 51").unwrap();
    let mut backup = Connection::open_in_memory().unwrap();
    rusqlite::backup::Backup::new(&a.c, &mut backup).unwrap().run_to_completion(1000, std::time::Duration::ZERO, None).unwrap();
    for c in [&a.c, &backup] {
        db::migrate(c).unwrap();
        db::migrate(c).unwrap();
        c.execute_batch("PRAGMA user_version = 51").unwrap();
        db::migrate(c).unwrap();
    }
    let ids = |c: &Connection| -> Vec<String> {
        c.prepare("SELECT gid FROM sync_note ORDER BY gid").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
    };
    assert_eq!(ids(&a.c), ids(&backup));
    assert_eq!(ids(&a.c).len(), 3, "two notes and the deleted replacement");
    a.on();
    sync(&a, &b);
    assert!(b.get(b.find("Use one").unwrap()).superseded_by.is_some());
    assert!(b.find("Machine fact").is_none());

    a.delete(a.find("Plain fact").unwrap());
    sync(&a, &b);
    let restored = Store { c: backup, ..a };
    restored.on();
    sync(&restored, &b);
    assert!(restored.find("Plain fact").is_none() && b.find("Plain fact").is_none());
}

#[test]
fn notes_of_a_removed_worktree_follow_into_the_main_project() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    sync(&a, &b);
    let side = tmp.path().join("one/side");
    std::fs::create_dir(&side).unwrap();
    let p = project::ensure(&a.c, &project::locate(&side)).unwrap();
    set(&a.c, Some(&p), true).unwrap();
    memory::save(&a.c, &p, &side, draft("Learned in the worktree"), "helper", None, false).unwrap();
    sync(&a, &b);
    assert!(b.find("Learned in the worktree").is_none());
    crate::prune::drop_project_rows(&a.c, p.id, a.p.id).unwrap();
    sync(&a, &b);
    assert!(b.find("Learned in the worktree").is_some());
    assert_eq!(spaces(&a.c).unwrap().len(), 1);
}

fn version(id: u8, clock: i64, person: bool, text: &str, past: &[(i64, u8)]) -> Version {
    let name = |id: u8| format!("{id:016x}");
    Version {
        stamp: Stamp { id: name(id), clock, device: format!("d{:032x}", id), past: past.iter().map(|(c, i)| (*c, name(*i))).collect() },
        person,
        confirmed: 0,
        body: Body { durable: true, text: text.into(), reason: None, error: None, file: None, fingerprint: None, sources: vec![] },
    }
}

#[test]
fn merging_versions_does_not_depend_on_order_or_grouping() {
    let all = [
        version(1, 1, false, "a", &[]),
        version(2, 2, true, "b", &[(1, 1)]),
        version(3, 9, false, "c", &[(1, 1)]),
        version(4, 3, true, "b2", &[(2, 2), (1, 1)]),
        version(5, 3, true, "d", &[(1, 1)]),
    ];
    let texts = |v: &[Version]| v.iter().map(|v| v.body.text.clone()).collect::<Vec<_>>();
    let want = ["d", "b2", "c"];
    let mut order = vec![0, 1, 2, 3, 4];
    let mut tried = 0;
    fn permute(order: &mut Vec<usize>, at: usize, visit: &mut impl FnMut(&[usize])) {
        if at == order.len() {
            return visit(order);
        }
        for i in at..order.len() {
            order.swap(at, i);
            permute(order, at + 1, visit);
            order.swap(at, i);
        }
    }
    permute(&mut order, 0, &mut |o| {
        let one = o.iter().fold(vec![], |acc, &i| merge(acc.into_iter().chain([all[i].clone()]).collect()));
        assert_eq!(texts(&one), want, "{o:?}");
        let part = |r: &[usize]| merge(r.iter().map(|&i| all[i].clone()).collect());
        let two = merge(part(&o[..2]).into_iter().chain(part(&o[2..])).collect());
        assert_eq!(texts(&two), want, "{o:?}");
        assert_eq!(merge(two.clone()), two);
        tried += 1;
    });
    assert_eq!(tried, 120);
}

/// Random work on three computers with lost, cut and repeated packets. Afterwards all agree, no
/// deleted note is back and every text nobody edited away is still there.
#[test]
fn three_computers_agree_after_any_history() {
    let tmp = tempfile::tempdir().unwrap();
    let base: [Store; 3] = computers(&tmp);
    let seeds = std::env::var("SYNC_SEEDS").map_or(40, |n| n.parse().unwrap());
    for seed in 1..=seeds as u64 {
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut pick = |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 20) as usize % n
        };
        let s = ["one", "two", "three"].map(|name| {
            let s = store(name, &base.iter().find(|b| b.name == name).unwrap().root);
            s.on();
            s
        });
        let mut leaves: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut dead = BTreeSet::new();
        let mut old: Vec<(usize, usize, String)> = vec![];
        for step in 0..60 {
            let me = &s[pick(3)];
            let live: Vec<(i64, Note)> = notes_in(&me.c, me.p.id).unwrap();
            let chosen = (!live.is_empty()).then(|| live[pick(live.len())].0);
            let text = format!("Text {seed} {step}");
            let gid = |id: i64| gid_of(&me.c, Some(id)).unwrap().unwrap();
            match (pick(10), chosen) {
                (0..=1, _) => {
                    let id = me.decide(&text, None, pick(2) == 0);
                    leaves.entry(gid(id)).or_default().insert(text);
                }
                (2..=3, Some(id)) => {
                    let set = leaves.get_mut(&gid(id)).unwrap();
                    set.remove(&me.get(id).text);
                    set.insert(text.clone());
                    me.edit(id, &text);
                }
                (4, Some(id)) => {
                    dead.insert(gid(id));
                    me.delete(id);
                }
                (5, Some(id)) if me.get(id).superseded_by.is_none() && me.get(id).proposed_for.is_none() => {
                    let id = me.decide(&text, Some(id), pick(2) == 0);
                    leaves.entry(gid(id)).or_default().insert(text);
                }
                _ => {
                    let (from, to) = (pick(3), pick(3));
                    if from == to {
                        continue;
                    }
                    let packet = if !old.is_empty() && pick(4) == 0 {
                        let (f, t, packet) = old[pick(old.len())].clone();
                        s[t].take(&s[f], &packet);
                        continue;
                    } else {
                        changes(&s[from].c, s[to].name, 1 + pick(6)).unwrap()
                    };
                    let end = if pick(4) == 0 {
                        packet.find('\n').unwrap() + 1 + pick(packet.len() - packet.find('\n').unwrap())
                    } else {
                        packet.len()
                    };
                    s[to].take(&s[from], &packet[..end.min(packet.len())]);
                    old.push((from, to, packet));
                }
            }
        }
        for _ in 0..3 {
            sync(&s[0], &s[1]);
            sync(&s[1], &s[2]);
            sync(&s[2], &s[0]);
        }
        let view = s[0].view();
        assert_eq!(view, s[1].view(), "seed {seed}");
        assert_eq!(view, s[2].view(), "seed {seed}");
        for (gid, set) in &leaves {
            let (deleted, text, _, _, others, _) = &view[gid];
            assert_eq!(*deleted, dead.contains(gid), "seed {seed}");
            let kept: BTreeSet<String> = others.iter().chain([text]).cloned().collect();
            assert!(*deleted || set.is_subset(&kept), "seed {seed}: {set:?} not in {kept:?}");
        }
    }
}

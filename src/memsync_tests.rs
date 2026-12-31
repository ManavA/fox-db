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
        memory::save(&self.c, &self.p, &self.root, d, author, Some("session-secret-1"), person).unwrap().id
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
        serde_json::from_str(&apply(&self.c, from.name, Some(from.name), packet.as_bytes()).unwrap()).unwrap()
    }

    fn view(&self) -> View {
        let gid = |id: Option<i64>| gid_of(&self.c, id).unwrap();
        let mut stmt = self.c.prepare(&format!("{ROW} WHERE space = ?1")).unwrap();
        let rows: Vec<Row> = stmt.query_map([self.p.id], row).unwrap().map(Result::unwrap).collect();
        rows.into_iter()
            .map(|r| {
                let row = format!("{:?} {} {} {}", r.link, r.proposal, r.born, r.origin);
                let Some(id) = r.node else { return (r.gid, (r.deleted, String::new(), r.person, row, vec![], None)) };
                let note = self.get(id);
                let links = format!("{row} {:?} {} {}", gid(note.supersedes), note.proposed_for.is_some(), note.superseded_by.is_some());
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
    assert!(
        memory::brief_with(&config::Config::default(), &b.c, &b.p, &b.root)
            .unwrap()
            .iter()
            .any(|(_, line)| line.contains("Alpha needs beta"))
    );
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
    assert_eq!(shown.matches("Other version (person").count(), 2, "{shown}");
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
        let hello = json!({"type": "hello", "format": 1, "device": device, "projects": [{"keys": [key], "label": "app"}]});
        let project = json!({"type": "project", "key": key, "from": null, "mark": format!("m{}", "e".repeat(32))});
        apply(&b.c, "evil", None, format!("{hello}\n{project}\n{note}\n{}\n", json!({"type": "end", "notes": 1, "more": false})).as_bytes())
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
    assert!(apply(&b.c, "../x", None, b"").is_err());
    assert!(apply(&b.c, "evil", None, &vec![b'x'; MAX_PACKET + 1]).is_err());
    assert!(apply(&b.c, "evil", None, b"{\"type\":\"end\",\"notes\":0,\"more\":false}\n").is_err());

    // The same version cannot turn from an agent's into a person's, or change its text.
    let state = rec.state.unwrap();
    let mut forged = good.clone();
    forged["id"] = json!(rec.gid);
    forged["versions"][0]["stamp"]["id"] = json!(state.top.id);
    forged["versions"][0]["person"] = json!(true);
    forged["versions"][0]["body"]["text"] = json!("An agent wrote this");
    assert!(send(&forged, &key).unwrap().contains("changed its content or author"));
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

fn archive(s: &Store) -> BTreeSet<String> {
    let mut stmt = s.c.prepare("SELECT id FROM node WHERE kind = 'memory'").unwrap();
    let ids: Vec<i64> = stmt.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    ids.into_iter().map(|id| s.get(id)).filter(|n| n.archived.is_some()).map(|n| n.text).collect()
}

#[test]
fn each_computer_archives_on_its_own_and_no_note_vanishes_or_comes_back() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    for i in 0..150 {
        a.save(draft(&format!("Agent one fact {i}")), false);
        b.save(draft(&format!("Agent two fact {i}")), false);
    }
    let own = b.note("A person's note");
    let kept = b.decide("Keep every decision", None, false);
    sync(&a, &b);
    let count = |s: &Store, what: &str| -> i64 { s.c.query_row(&format!("SELECT COUNT(*) FROM {what}"), [], |r| r.get(0)).unwrap() };
    for s in [&a, &b] {
        assert_eq!(archive(s).len(), 100, "{}", s.name);
        assert_eq!(count(s, "node WHERE kind = 'memory'"), 302, "{}", s.name);
        assert_eq!(count(s, "sync_note WHERE deleted = 1"), 0, "{}", s.name);
    }
    assert_eq!(b.get(own).archived, None);
    assert_eq!(b.get(kept).archived, None);

    // Another round, and a confirmation there, leave this computer's archive alone.
    let old = archive(&a).pop_first().unwrap();
    let there = b.find(&old).unwrap();
    memory::restore(&b.c, &b.p, there).ok();
    b.save(draft(&old), false);
    let before = archive(&a);
    sync(&a, &b);
    assert_eq!(archive(&a), before);

    // An edit there by a person takes it out here, and a deletion here holds on both.
    b.edit(there, "Now a person's text");
    sync(&a, &b);
    let here = a.find("Now a person's text").unwrap();
    assert_eq!(a.get(here).archived, None);
    let gone = archive(&a).pop_first().unwrap();
    a.delete(a.find(&gone).unwrap());
    sync(&a, &b);
    assert_eq!((a.find(&gone), b.find(&gone)), (None, None));
}

#[test]
fn a_note_the_old_limit_removed_comes_back_from_the_other_computer() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    let lost = a.save(draft("Lost by the old limit"), false);
    for i in 0..200 {
        a.save(draft(&format!("Later fact {i}")), false);
    }
    sync(&a, &b);
    evicted(&a.c, lost).unwrap();
    memory::remove(&a.c, lost).unwrap();
    sync(&a, &b);
    assert_eq!(a.find("Lost by the old limit"), None);
    a.c.execute_batch("DROP INDEX memory_counted; PRAGMA user_version = 52").unwrap();
    db::migrate(&a.c).unwrap();
    sync(&a, &b);
    assert!(a.find("Lost by the old limit").is_some());
    assert!(a.view().len() == b.view().len());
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

fn copy(c: &Connection) -> Connection {
    let mut to = Connection::open_in_memory().unwrap();
    rusqlite::backup::Backup::new(c, &mut to).unwrap().run_to_completion(1000, std::time::Duration::ZERO, None).unwrap();
    to
}

/// Take the store back to schema 51, before notes had lasting ids.
fn downgrade(c: &Connection) {
    c.execute_batch(
        "DROP TABLE sync_note; DROP TABLE sync_space; DROP TABLE sync_peer; DROP TABLE sync_cursor; DROP TABLE sync_mark;
         DELETE FROM meta WHERE k GLOB 'sync_*'; PRAGMA user_version = 51",
    )
    .unwrap();
}

const EVIL: &str = "daaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// A packet from a peer that ignores the rules, with one note.
fn forge(to: &Store, id: &str, clock: i64, person: bool, text: &str) -> serde_json::Value {
    let key = spaces(&to.c).unwrap().iter().find(|s| s.id == to.p.id).unwrap().keys[0].clone();
    let lines = [
        json!({"type": "hello", "format": 1, "device": EVIL, "projects": [{"keys": [key], "label": "app"}]}),
        json!({"type": "project", "key": key, "from": null, "mark": format!("m{}", "e".repeat(32))}),
        json!({"type": "note", "id": id, "seq": 1, "origin": EVIL, "born": 5, "kind": "fact", "versions": [{
            "stamp": {"id": "c".repeat(16), "clock": clock, "device": EVIL, "past": []}, "person": person, "confirmed": 1,
            "body": {"durable": true, "text": text, "sources": []}}]}),
        json!({"type": "end", "notes": 1, "more": false}),
    ];
    let packet: String = lines.iter().map(|l| format!("{l}\n")).collect();
    serde_json::from_str(&apply(&to.c, "evil", None, packet.as_bytes()).unwrap()).unwrap()
}

#[test]
fn a_false_clock_cannot_block_later_edits() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    let id = a.note("Before");
    let old = a.decide("Use one", None, true);
    sync(&a, &b);
    for clock in [(1 << 52) + 1, i64::MAX] {
        assert_eq!(forge(&a, &"b".repeat(32), clock, true, "Poison")["refused"], 1, "{clock}");
    }
    for _ in 0..2000 {
        forge(&a, &"b".repeat(32), 1 << 52, true, "Poison");
    }
    a.edit(id, "After");
    a.decide("Use two", Some(old), true);
    sync(&a, &b);
    for text in ["After", "Use two", "Poison"] {
        assert!(b.find(text).is_some(), "{text}");
    }
    // The note with the false clock can still be edited, again and again, from both ends.
    a.edit(a.find("Poison").unwrap(), "Cured");
    sync(&a, &b);
    b.edit(b.find("Cured").unwrap(), "Cured twice");
    sync(&a, &b);
    assert!(a.find("Cured twice").is_some());
    assert_eq!(a.view(), b.view());
}

#[test]
fn a_known_version_keeps_every_field_and_a_persons_confirmation_travels() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    let id = a.save(Draft { error: Some("E0425 missing".into()), ..draft("Agents found this") }, false);
    sync(&a, &b);
    a.c.execute("UPDATE sync_cursor SET ack = NULL", []).unwrap();
    let packet = a.write(&b).replace("E0425 missing", "E9999 forged");
    assert!(b.take(&a, &packet)["reasons"].to_string().contains("a version changed"));
    b.edit(b.find("Agents found this").unwrap(), "Agents found this");
    sync(&a, &b);
    assert_eq!(a.get(id).person, Some(true));
}

#[test]
fn a_deleted_decision_leaves_the_same_proposal_state_everywhere() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    let first = a.decide("Use one", None, false);
    sync(&a, &b);
    a.edit(first, "Use one, says a person");
    b.decide("Use two", b.find("Use one"), false);
    b.delete(b.find("Use one").unwrap());
    sync(&a, &b);
    assert_eq!(a.view(), b.view());
    assert_eq!(a.get(a.find("Use two").unwrap()).proposed_for.is_some(), b.get(b.find("Use two").unwrap()).proposed_for.is_some());
    // The same when the person's edit was never sent before the deletion.
    let other = a.decide("Use three", None, false);
    sync(&a, &b);
    b.decide("Use four", b.find("Use three"), false);
    a.edit(other, "Use three, says a person");
    a.delete(other);
    sync(&a, &b);
    assert_eq!(a.view(), b.view());
    assert!(b.get(b.find("Use four").unwrap()).proposed_for.is_some());
}

#[test]
fn notes_moved_from_a_project_that_was_off_wait_for_the_person() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    let folder = |name: &str| {
        let root = tmp.path().join("one").join(name);
        std::fs::create_dir(&root).unwrap();
        (project::ensure(&a.c, &project::locate(&root)).unwrap(), root)
    };
    let ((p, root), (q, other)) = (folder("side"), folder("more"));
    memory::save(&a.c, &p, &root, draft("Private to the worktree"), "helper", None, false).unwrap();
    memory::save(&a.c, &q, &other, draft("Moved by the older fox"), "helper", None, false).unwrap();
    sync(&a, &b);
    crate::prune::drop_project_rows(&a.c, p.id, a.p.id).unwrap();
    // An older fox moves only the notes.
    a.c.execute("UPDATE node SET project_id = ?1 WHERE project_id = ?2", [a.p.id, q.id]).unwrap();
    a.c.execute("DELETE FROM project WHERE id = ?1", [q.id]).unwrap();
    a.note("Written in the main project");
    sync(&a, &b);
    assert!(b.find("Private to the worktree").is_none() && b.find("Moved by the older fox").is_none());
    assert!(b.find("Written in the main project").is_some());
    a.on();
    sync(&a, &b);
    assert!(b.find("Private to the worktree").is_some() && b.find("Moved by the older fox").is_some());
}

#[test]
fn a_project_an_older_fox_removed_does_not_stop_sync() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    let root = tmp.path().join("one/side");
    std::fs::create_dir(&root).unwrap();
    let p = project::ensure(&a.c, &project::locate(&root)).unwrap();
    set(&a.c, Some(&p), true).unwrap();
    memory::save(&a.c, &p, &root, draft("From a shared project"), "helper", None, false).unwrap();
    a.c.execute("UPDATE node SET project_id = ?1 WHERE project_id = ?2", [a.p.id, p.id]).unwrap();
    a.c.execute("DELETE FROM project WHERE id = ?1", [p.id]).unwrap();
    b.note("Still arrives");
    sync(&a, &b);
    assert!(a.find("Still arrives").is_some() && b.find("From a shared project").is_some());
    assert_eq!(status(&a.c).unwrap()["projects"].as_array().unwrap().len(), 1);
}

#[test]
fn a_backup_from_before_the_upgrade_does_not_undo_edits_and_deletions() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    let deleted = a.note("First wording");
    let edited = a.note("Old wording");
    let agent = a.save(draft("Agent wording"), false);
    let plain = crate::mcp::save_note(&a.c, a.p.id, "Plain wording").unwrap();
    let first = a.decide("Use one", None, true);
    let second = a.decide("Use two", Some(first), true);
    downgrade(&a.c);
    let backup = copy(&a.c);
    db::migrate(&a.c).unwrap();
    a.edit(deleted, "Second wording");
    a.edit(edited, "New wording");
    a.edit(agent, "Agent wording, corrected");
    a.edit(plain, "Plain wording, corrected");
    a.delete(first);
    // The edits and the deletion came before the upgrade.
    downgrade(&a.c);
    db::migrate(&a.c).unwrap();
    a.on();
    sync(&a, &b);
    a.delete(deleted);
    sync(&a, &b);
    db::migrate(&backup).unwrap();
    let a = Store { c: backup, ..a };
    a.on();
    sync(&a, &b);
    for s in [&a, &b] {
        for text in ["First wording", "Second wording", "Old wording", "Agent wording", "Plain wording"] {
            assert!(s.find(text).is_none(), "{} has {text}", s.name);
        }
        for text in ["New wording", "Agent wording, corrected", "Plain wording, corrected"] {
            assert!(s.find(text).is_some(), "{} lacks {text}", s.name);
        }
    }
    assert_eq!(a.view(), b.view());
    // Only one side still knew which decision the second one replaced.
    b.edit(b.find("Use two").unwrap(), "Use two, revised");
    sync(&a, &b);
    assert_eq!(a.get(second).text, "Use two, revised");
    assert_eq!(a.view(), b.view());
}

#[test]
fn a_confirmation_elsewhere_keeps_the_local_path_in_the_text() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    let text = "Configuration lives in /srv/place/app.toml today";
    let id = a.save(Draft { kind: Some("how-to".into()), reason: Some("See /srv/place/readme.txt".into()), ..draft(text) }, true);
    sync(&a, &b);
    let there = b.find("Configuration lives in [path] today").unwrap();
    let note = b.get(there);
    let evidence = Draft {
        kind: Some("how-to".into()),
        reason: note.reason.clone(),
        source_type: Some("commit".into()),
        source_ref: Some("abcdef1".into()),
        ..draft(&note.text)
    };
    assert_eq!(b.save(evidence, true), there);
    sync(&a, &b);
    let note = a.get(id);
    assert_eq!((note.text.as_str(), note.reason.as_deref(), note.sources.len()), (text, Some("See /srv/place/readme.txt"), 2));
}

#[test]
fn one_project_pairs_with_one_project_of_a_peer() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    let root = tmp.path().join("two/plain");
    std::fs::create_dir(&root).unwrap();
    let p = project::ensure(&b.c, &project::locate(&root)).unwrap();
    set(&b.c, Some(&p), true).unwrap();
    memory::save(&b.c, &p, &root, draft("From the second project"), "helper", None, false).unwrap();
    let waiting = a.take(&b, &b.write(&a))["waiting"][0]["key"].as_str().unwrap().to_string();
    let refused = map(&a.c, &waiting, &a.p).unwrap_err().to_string();
    assert!(refused.contains("two projects") && refused.contains(b.name), "{refused}");
    // Mapped before that computer was known: still only one of them pairs.
    a.c.execute("DELETE FROM sync_peer", []).unwrap();
    map(&a.c, &waiting, &a.p).unwrap();
    b.note("From the first project");
    sync(&a, &b);
    assert_eq!(a.find("From the first project").is_some() as u8 + a.find("From the second project").is_some() as u8, 1);
    assert_eq!(a.take(&b, &b.write(&a))["waiting"].as_array().unwrap().len(), 1);
}

#[test]
fn a_project_never_has_more_keys_than_peers_accept() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    for i in 1..MAX_KEYS {
        map(&a.c, &format!("k{i:032x}"), &a.p).unwrap();
    }
    git(&a.root, &["remote", "set-url", "origin", "https://example.com/team/renamed"]);
    let refused = set(&a.c, Some(&a.p), true).unwrap_err().to_string();
    assert!(refused.contains("16 keys"), "{refused}");
    a.note("Still readable");
    sync(&a, &b);
    assert!(b.find("Still readable").is_some());
}

#[test]
fn a_store_copied_before_the_first_sync_shares_its_versions() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    let id = a.note("Before the copy");
    let b = clone_store(&a, &b);
    a.write(&b);
    a.edit(id, "After the copy");
    sync(&a, &b);
    assert_eq!(b.get(id).text, "After the copy");
    a.edit(id, "Edited, then copied");
    let b = clone_store(&a, &b);
    a.write(&b);
    a.edit(id, "Edited once more");
    sync(&a, &b);
    assert_eq!(b.get(id).text, "Edited once more");
    assert!(others(&b.c, id).unwrap().is_empty() && others(&a.c, id).unwrap().is_empty());
}

/// One exchange each way, whatever is refused.
fn exchange(a: &Store, b: &Store) {
    for _ in 0..3 {
        b.take(a, &a.write(b));
        a.take(b, &b.write(a));
    }
}

#[test]
fn changes_made_while_one_side_had_merged_two_projects_arrive_later() {
    for older in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let [a, b] = computers(&tmp);
        let side = |s: &Store| {
            let root = tmp.path().join(s.name).join("side");
            std::fs::create_dir(&root).unwrap();
            let p = project::ensure(&s.c, &project::locate(&root)).unwrap();
            set(&s.c, Some(&p), true).unwrap();
            (p, root)
        };
        let ((p, root), (q, _)) = (side(&a), side(&b));
        let key = spaces(&a.c).unwrap().iter().find(|s| s.id == p.id).unwrap().keys[0].clone();
        map(&b.c, &key, &q).unwrap();
        let save = |text: &str| memory::save(&a.c, &p, &root, draft(text), "person", None, true).unwrap().id;
        let (edited, deleted) = (save("First text"), save("Doomed text"));
        exchange(&a, &b);
        assert!(b.find("First text").is_some() && b.find("Doomed text").is_some());
        let merge_into_main = |s: &Store, from: i64| {
            if older {
                s.c.execute("UPDATE node SET project_id = ?1 WHERE project_id = ?2", [s.p.id, from]).unwrap();
                s.c.execute("DELETE FROM project WHERE id = ?1", [from]).unwrap();
            } else {
                crate::prune::drop_project_rows(&s.c, from, s.p.id).unwrap();
            }
        };
        merge_into_main(&a, p.id);
        a.edit(edited, "Second text");
        a.delete(deleted);
        exchange(&a, &b);
        merge_into_main(&b, q.id);
        sync(&a, &b);
        assert!(b.find("Second text").is_some() && b.find("Doomed text").is_none(), "older: {older}");
    }
}

#[test]
fn unrelated_stores_never_give_two_notes_one_id() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    let ids = |c: &Connection| -> BTreeSet<String> {
        c.prepare("SELECT gid FROM sync_note").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
    };
    for s in [&a, &b] {
        for name in ["pruned", "attached"] {
            let root = tmp.path().join(s.name).join(name);
            std::fs::create_dir(&root).unwrap();
            let p = project::ensure(&s.c, &project::locate(&root)).unwrap();
            memory::save(&s.c, &p, &root, draft(&format!("{name} on {}", s.name)), "person", None, true).unwrap();
            let all = Draft { scope: Some("all".into()), ..draft(&format!("{name} for all on {}", s.name)) };
            memory::save(&s.c, &p, &root, all, "person", None, true).unwrap();
            crate::prune::drop_project_rows(&s.c, p.id, s.p.id).unwrap();
        }
        s.note(&format!("No key on {}", s.name));
        // This project has no key of its own either: its file system knows no birth times.
        s.c.execute("UPDATE project SET restore_key = NULL, identity = '1:2:0' WHERE id = ?1", [s.p.id]).unwrap();
        downgrade(&s.c);
        db::migrate(&s.c).unwrap();
        assert_eq!(ids(&s.c).len(), 5);
    }
    assert!(ids(&a.c).is_disjoint(&ids(&b.c)));
}

#[test]
fn a_moved_notes_id_comes_from_the_project_that_took_it() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, _] = computers(&tmp);
    let root = tmp.path().join("one/side");
    std::fs::create_dir(&root).unwrap();
    let p = project::ensure(&a.c, &project::locate(&root)).unwrap();
    let id = memory::save(&a.c, &p, &root, draft("Moved"), "person", None, true).unwrap().id;
    crate::prune::drop_project_rows(&a.c, p.id, a.p.id).unwrap();
    downgrade(&a.c);
    let backup = copy(&a.c);
    db::migrate(&a.c).unwrap();
    db::migrate(&backup).unwrap();
    assert_eq!(gid_of(&a.c, Some(id)).unwrap(), gid_of(&backup, Some(id)).unwrap());
}

#[test]
fn decisions_linked_in_a_circle_leave_one_active_everywhere() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    let old = a.decide("Use one", None, true);
    let new = a.decide("Use two", Some(old), true);
    sync(&a, &b);
    let (first, second) = (gid_of(&a.c, Some(old)).unwrap().unwrap(), gid_of(&a.c, Some(new)).unwrap().unwrap());
    b.c.execute("UPDATE sync_cursor SET ack = NULL", []).unwrap();
    let packet: String = b
        .write(&a)
        .lines()
        .map(|line| {
            let mut line: serde_json::Value = serde_json::from_str(line).unwrap();
            if line["id"] == first.as_str() {
                line["link"] = json!(second);
            }
            format!("{line}\n")
        })
        .collect();
    a.take(&b, &packet);
    sync(&a, &b);
    assert_eq!(a.view(), b.view());
    for s in [&a, &b] {
        let get = |text: &str| s.get(s.find(text).unwrap());
        assert!(get("Use two").superseded_by.is_none(), "{}", s.name);
        assert!(get("Use one").superseded_by.is_some() && get("Use one").supersedes.is_none(), "{}", s.name);
    }
}

#[test]
fn hiding_paths_twice_changes_nothing_more() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    let text = "Read \"/srv/my dir\"/conf/app.toml first";
    let id = a.note(text);
    sync(&a, &b);
    let there = b.c.query_row("SELECT id FROM node WHERE kind = 'memory'", [], |r| r.get(0)).unwrap();
    b.save(Draft { source_type: Some("commit".into()), source_ref: Some("abcdef1".into()), ..draft(&b.get(there).text) }, true);
    sync(&a, &b);
    assert_eq!((a.get(id).text.as_str(), a.get(id).sources.len()), (text, 2));

    let parts = [
        "/", "srv", "\"", "'", "`", " ", "  ", "\\", "[path]", "~", "..", "C:", "a.b", "-I", "=", "(", ")", "*", "|", "\u{a0}", "\n",
        "GET", "file://", "x", ",",
    ];
    let mut x = 7u64;
    let mut pick = |n: usize| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x >> 20) as usize % n
    };
    for durable in [true, false] {
        for _ in 0..20_000 {
            let text: String = (0..1 + pick(12)).map(|_| parts[pick(parts.len())]).collect();
            let body = Body { durable, text: text.clone(), reason: None, error: None, file: None, fingerprint: None, sources: vec![] };
            if let Ok(once) = tidy(body) {
                assert_eq!(tidy(once.clone()).ok().as_ref(), Some(&once), "{text:?}");
            }
        }
    }
}

#[test]
fn confirmations_on_both_sides_end_the_same() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    a.note("Use tabs");
    sync(&a, &b);
    let evidence = |s: &Store| {
        let sources = s.get(s.find("Use tabs").unwrap()).sources;
        sources.into_iter().map(|s| s.reference).collect::<Vec<_>>()
    };
    for round in 1..4 {
        for (s, side) in [(&a, "a"), (&b, "b")] {
            let commit = format!("abcdef{side}{round}");
            s.save(Draft { source_type: Some("commit".into()), source_ref: Some(commit), ..draft("Use tabs") }, true);
        }
        sync(&a, &b);
        assert_eq!(evidence(&a), evidence(&b));
        assert!(evidence(&a).len() > round);
    }
}

/// Three computers share a note with the text X.
fn shared_note(tmp: &tempfile::TempDir) -> ([Store; 3], [i64; 3]) {
    let s: [Store; 3] = computers(tmp);
    s[0].note("X");
    sync(&s[0], &s[1]);
    sync(&s[0], &s[2]);
    let ids = [0, 1, 2].map(|i| s[i].find("X").unwrap());
    (s, ids)
}

fn texts(s: &Store, id: i64) -> BTreeSet<String> {
    others(&s.c, id).unwrap().into_iter().map(|o| o.1).chain([s.get(id).text]).collect()
}

#[test]
fn an_edit_back_to_an_earlier_text_is_a_new_version() {
    let tmp = tempfile::tempdir().unwrap();
    let ([a, b, c], id) = shared_note(&tmp);
    for text in ["Y", "X"] {
        a.edit(id[0], text);
        a.write(&b);
    }
    for i in 0..5 {
        b.save(Draft { source_type: Some("commit".into()), source_ref: Some(format!("abcdef{i}")), ..draft("X") }, true);
        b.write(&a);
    }
    sync(&a, &c);
    c.edit(id[2], "Z");
    c.write(&a);
    sync(&a, &b);
    a.edit(id[0], "Y");
    sync(&a, &c);
    for (s, id) in [(&a, id[0]), (&c, id[2])] {
        assert_eq!(texts(s, id), BTreeSet::from(["Y".into(), "Z".into()]), "{}", s.name);
    }
}

#[test]
fn the_same_text_from_two_computers_is_replaced_only_where_it_was_seen() {
    let tmp = tempfile::tempdir().unwrap();
    let ([a, b, c], id) = shared_note(&tmp);
    // Both go to another text and back, apart from each other.
    for (s, id, between) in [(&a, id[0], "Y"), (&b, id[1], "W")] {
        for text in [between, "X"] {
            s.edit(id, text);
            s.write(&c);
        }
    }
    // Confirmed once more, so A's X ranks above B's.
    a.edit(id[0], "X");
    sync(&a, &c);
    c.edit(id[2], "Z");
    c.write(&a);
    // C never saw that B went back to X.
    sync(&a, &b);
    assert_eq!(texts(&a, id[0]).len(), 1);
    assert!(others(&a.c, id[0]).unwrap().is_empty(), "the same text is not another version");
    for _ in 0..2 {
        sync(&a, &c);
        sync(&b, &c);
    }
    for (s, id) in [(&a, id[0]), (&b, id[1]), (&c, id[2])] {
        assert_eq!(texts(s, id), BTreeSet::from(["X".into(), "Z".into()]), "{}", s.name);
    }
    // An edit replaces the text it was made from, whoever wrote it.
    let from = a.get(id[0]).text;
    a.edit(id[0], "Last");
    sync(&a, &b);
    assert!(!texts(&b, id[1]).contains(&from));
}

#[test]
fn edits_hold_against_many_versions_at_the_highest_clock() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    a.note("Mine");
    let first = a.decide("Use one", None, true);
    sync(&a, &b);
    let key = spaces(&a.c).unwrap()[0].keys[0].clone();
    let dev = format!("d{}", "f".repeat(32));
    let past: Vec<_> = (0..MAX_PAST).map(|i| json!([MAX_CLOCK, format!("ffff{i:012x}")])).collect();
    let body = |text: String| json!({"durable": true, "text": text, "reason": "it fits", "sources": []});
    let versions = |name: &str, n: usize| -> Vec<_> {
        (0..n)
            .map(|i| {
                let stamp = json!({"id": hash(&(name, i))[..16], "clock": MAX_CLOCK, "device": dev, "past": past});
                json!({"stamp": stamp, "person": true, "confirmed": 1, "body": body(format!("False {name} {i}"))})
            })
            .collect()
    };
    let mine = gid_of(&a.c, a.find("Mine")).unwrap().unwrap();
    let decision = gid_of(&a.c, Some(first)).unwrap().unwrap();
    let mut lines = vec![
        json!({"type": "hello", "format": 1, "device": dev, "projects": [{"keys": [key], "label": "app"}]}),
        json!({"type": "project", "key": key, "from": null, "mark": format!("m{}", "e".repeat(32))}),
        json!({"type": "note", "id": mine, "seq": 1, "origin": dev, "born": 5, "kind": "fact", "versions": versions("note", 9)}),
    ];
    for i in 0..9 {
        lines.push(json!({"type": "note", "id": format!("{i:032x}"), "seq": 2 + i, "origin": dev, "born": MAX_CLOCK,
            "link": decision, "kind": "decision", "versions": versions(&format!("decision {i}"), 1)}));
    }
    lines.push(json!({"type": "end", "notes": 10, "more": false}));
    let packet: String = lines.iter().map(|l| format!("{l}\n")).collect();
    for s in [&a, &b] {
        let done: serde_json::Value = serde_json::from_str(&apply(&s.c, "evil", None, packet.as_bytes()).unwrap()).unwrap();
        assert_eq!(done["refused"], 0, "{done}");
    }
    let node = |s: &Store| by_gid(&s.c, &mine).unwrap().unwrap().node.unwrap();
    for round in 0..80 {
        let text = format!("Edit {round}");
        let (from, to) = if round % 20 < 15 { (&a, &b) } else { (&b, &a) };
        from.edit(node(from), &text);
        // The other computer hears the false versions again, until a note's history has room for
        // no more. After that they count as new.
        if round < 40 {
            apply(&to.c, "evil", None, packet.as_bytes()).unwrap();
        }
        if round % 5 == 0 {
            from.write(to);
            assert_eq!(from.get(node(from)).text, text);
            continue;
        }
        sync(&a, &b);
        for s in [&a, &b] {
            assert_eq!(s.get(node(s)).text, text, "{}", s.name);
        }
    }
    let active = |s: &Store| -> Vec<i64> {
        let notes = notes_in(&s.c, s.p.id).unwrap();
        notes.into_iter().filter(|(_, n)| n.kind == "decision" && n.superseded_by.is_none()).map(|(id, _)| id).collect()
    };
    for round in 0..3 {
        let text = format!("Decide {round}");
        a.decide(&text, Some(active(&a)[0]), true);
        sync(&a, &b);
        for s in [&a, &b] {
            assert_eq!(active(s), [s.find(&text).unwrap()], "{}", s.name);
        }
    }
}

#[test]
fn an_agents_replacement_of_what_became_a_persons_decision_leaves_no_trace_in_it() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    let old = a.decide("Use one", None, false);
    sync(&a, &b);
    a.decide("Use two", Some(old), false);
    let there = b.find("Use one").unwrap();
    b.edit(there, "Use one, always");
    let gone = b.decide("Use three", Some(there), true);
    b.delete(gone);
    sync(&a, &b);
    assert_eq!(a.view(), b.view());
}

#[test]
fn a_backup_never_hides_an_edit_of_a_note_with_many_sources() {
    for _ in 0..12 {
        let tmp = tempfile::tempdir().unwrap();
        let [a, b] = computers(&tmp);
        let id = a.note("Old wording");
        for i in 0..memory::MAX_SOURCES + 3 {
            a.save(Draft { source_type: Some("commit".into()), source_ref: Some(format!("abcdef{i:03}")), ..draft("Old wording") }, true);
        }
        downgrade(&a.c);
        let backup = copy(&a.c);
        a.edit(id, "New wording");
        db::migrate(&a.c).unwrap();
        a.on();
        sync(&a, &b);
        db::migrate(&backup).unwrap();
        let a = Store { c: backup, ..a };
        a.on();
        sync(&a, &b);
        for s in [&a, &b] {
            let id = s.find("New wording").or(s.find("Old wording")).unwrap();
            assert!(texts(s, id).contains("New wording"), "{}", s.name);
        }
        assert_eq!(a.view(), b.view());
    }
}

fn version(id: u8, clock: i64, person: bool, text: &str, past: &[(i64, u8)]) -> Version {
    let name = |id: u8| format!("{id:016x}");
    Version {
        stamp: Stamp { id: name(id), clock, device: format!("d{:032x}", id), past: past.iter().map(|(c, i)| (*c, name(*i))).collect() },
        person,
        confirmed: 0,
        person_at: None,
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

/// A computer set up from a copy of another's store.
fn clone_store(from: &Store, to: &Store) -> Store {
    let c = copy(&from.c);
    let name = project::by_id(&c, from.p.id).unwrap().name;
    project::attach(&c, &project::locate(&to.root), &name).unwrap();
    let p = project::find(&c, &project::locate(&to.root)).unwrap().unwrap();
    Store { name: to.name, c, root: to.root.clone(), p }
}

/// What must be left once everyone has everything: every id with its texts, or none if deleted.
fn expected(stores: &[Store]) -> BTreeMap<String, Option<BTreeSet<String>>> {
    let mut dead = BTreeSet::new();
    let mut all: BTreeMap<String, Vec<Version>> = BTreeMap::new();
    for s in stores {
        refresh(&s.c, s.p.id).unwrap();
        let mut stmt = s.c.prepare(ROW).unwrap();
        for r in stmt.query_map([], row).unwrap().map(Result::unwrap) {
            match r.node {
                Some(id) => {
                    let note = s.get(id);
                    let (person, body) = content(&note).unwrap();
                    all.entry(r.gid).or_default().extend(versions(&r.state.unwrap(), &note, person, body));
                }
                None => {
                    dead.insert(r.gid);
                }
            }
        }
    }
    let live = all.into_iter().filter(|(gid, _)| !dead.contains(gid)).collect::<Vec<_>>();
    let texts = |v: Vec<Version>| merge(v).into_iter().map(|v| v.body.text).collect();
    dead.iter().map(|gid| (gid.clone(), None)).chain(live.into_iter().map(|(gid, v)| (gid, Some(texts(v))))).collect()
}

/// Random work on three computers with lost, cut and repeated packets. In half of the histories a
/// computer also goes back to an old backup or starts from a copy of another. Afterwards all
/// agree, no deleted note is back and every text nobody edited away is still there.
#[test]
fn three_computers_agree_after_any_history() {
    let tmp = tempfile::tempdir().unwrap();
    let base: [Store; 3] = computers(&tmp);
    let seeds = std::env::var("SYNC_SEEDS").map_or(40, |n| n.parse().unwrap());
    let mut seen = [0; 6];
    for seed in 1..=seeds as u64 {
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut pick = |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 20) as usize % n
        };
        let mut s = ["one", "two", "three"].map(|name| {
            let s = store(name, &base.iter().find(|b| b.name == name).unwrap().root);
            s.on();
            s
        });
        let replaced = seed % 2 == 0;
        let mut backups: Vec<(usize, Connection)> = vec![];
        let mut leaves: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut dead = BTreeSet::new();
        let mut old: Vec<(usize, usize, String)> = vec![];
        let mut used: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for step in 0..60 {
            if replaced && step % 6 == 5 {
                let i = pick(3);
                match pick(4) {
                    0 if !backups.is_empty() => {
                        let (i, c) = backups.swap_remove(pick(backups.len()));
                        s[i].c = c;
                        s[i].p = project::find(&s[i].c, &project::locate(&s[i].root)).unwrap().unwrap();
                        seen[0] += 1;
                    }
                    1 => {
                        s[i] = clone_store(&s[(i + 1) % 3], &s[i]);
                        seen[1] += 1;
                    }
                    _ => backups.push((i, copy(&s[i].c))),
                }
                continue;
            }
            let me = &s[pick(3)];
            let live: Vec<(i64, Note)> = notes_in(&me.c, me.p.id).unwrap();
            let chosen = (!live.is_empty()).then(|| live[pick(live.len())].0);
            let text = format!("Text {seed} {step}");
            let gid = |id: i64| gid_of(&me.c, Some(id)).unwrap().unwrap();
            match (pick(18), chosen) {
                (0..=1, _) => {
                    let id = me.decide(&text, None, pick(2) == 0);
                    leaves.entry(gid(id)).or_default().insert(text);
                }
                (2..=3, Some(id)) => {
                    let set = leaves.get_mut(&gid(id)).unwrap();
                    set.remove(&me.get(id).text);
                    set.insert(text.clone());
                    used.entry(gid(id)).or_default().push(me.get(id).text);
                    me.edit(id, &text);
                }
                (12..=14, Some(id)) => {
                    // Back to an earlier text, there and back again, or back after another one.
                    let now = me.get(id).text;
                    let earlier = used.entry(gid(id)).or_default();
                    let back = if earlier.is_empty() { now.clone() } else { earlier[pick(earlier.len())].clone() };
                    let edits = [vec![back.clone()], vec![text.clone(), now.clone()], vec![back, now.clone()]];
                    // There and back between two scans is no change.
                    refresh(&me.c, me.p.id).unwrap();
                    for to in &edits[pick(3)] {
                        if me.get(id).text == *to {
                            continue;
                        }
                        let set = leaves.get_mut(&gid(id)).unwrap();
                        set.remove(&me.get(id).text);
                        set.insert(to.clone());
                        me.edit(id, to);
                        refresh(&me.c, me.p.id).unwrap();
                    }
                    seen[4] += 1;
                }
                (15, Some(id)) => {
                    // Confirmed by saving it again, several times.
                    for i in 0..1 + pick(5) {
                        let mut note = me.get(id);
                        let mut source = note.sources[0].clone();
                        (source.kind, source.reference) = ("commit".into(), Some(format!("abcdef{step}{i}")));
                        note.sources.truncate(memory::MAX_SOURCES - 1);
                        note.sources.push(source);
                        me.c.execute("UPDATE node SET meta = ?1 WHERE id = ?2", params![serde_json::to_string(&note).unwrap(), id])
                            .unwrap();
                        refresh(&me.c, me.p.id).unwrap();
                    }
                    seen[5] += 1;
                }
                (4, Some(id)) => {
                    dead.insert(gid(id));
                    me.delete(id);
                    seen[2] += 1;
                }
                (5..=6, Some(id)) if me.get(id).superseded_by.is_none() && me.get(id).proposed_for.is_none() => {
                    let id = me.decide(&text, Some(id), pick(3) == 0);
                    leaves.entry(gid(id)).or_default().insert(text);
                    seen[3] += usize::from(me.get(id).proposed_for.is_some());
                }
                _ => {
                    let (from, to) = (pick(3), pick(3));
                    if from == to {
                        continue;
                    }
                    if !old.is_empty() && pick(4) == 0 {
                        let (f, t, packet) = &old[pick(old.len())];
                        s[*t].take(&s[*f], packet);
                        continue;
                    }
                    let packet = changes(&s[from].c, s[to].name, 1 + pick(6)).unwrap();
                    let start = packet.find('\n').unwrap();
                    let end = if pick(4) == 0 { start + 1 + pick(packet.len() - start) } else { packet.len() };
                    s[to].take(&s[from], &packet[..end.min(packet.len())]);
                    old.push((from, to, packet));
                }
            }
        }
        let want = expected(&s);
        for _ in 0..3 {
            sync(&s[0], &s[1]);
            sync(&s[1], &s[2]);
            sync(&s[2], &s[0]);
        }
        let view = s[0].view();
        assert_eq!(view, s[1].view(), "seed {seed}");
        assert_eq!(view, s[2].view(), "seed {seed}");
        let kept = |v: &(bool, String, bool, String, Vec<String>, Option<String>)| -> Option<BTreeSet<String>> {
            (!v.0).then(|| v.4.iter().chain([&v.1]).cloned().collect())
        };
        assert_eq!(view.iter().map(|(gid, v)| (gid.clone(), kept(v))).collect::<BTreeMap<_, _>>(), want, "seed {seed}");
        if !replaced {
            for (gid, set) in &leaves {
                assert_eq!(view[gid].0, dead.contains(gid), "seed {seed}");
                assert!(kept(&view[gid]).is_none_or(|kept| set.is_subset(&kept)), "seed {seed}: {set:?} not in {:?}", view[gid]);
            }
        }
        for s in &s {
            let mut stmt = s.c.prepare(ROW).unwrap();
            let rows: Vec<Row> = stmt.query_map([], row).unwrap().map(Result::unwrap).collect();
            for r in rows.iter().filter(|r| r.link.is_some()) {
                let Some(note) = r.node.map(|id| s.get(id)) else { continue };
                let parent = rows.iter().find(|p| Some(&p.gid) == r.link.as_ref());
                let proposes = r.proposal || (!r.person && parent.is_some_and(|p| p.person));
                assert_eq!(note.proposed_for.is_some(), proposes, "seed {seed} {}", r.gid);
            }
        }
    }
    assert!(seen.iter().all(|&n| n > 0), "restores, clones, deletions, proposals, reverts, confirmations: {seen:?}");
}

#[test]
fn what_a_person_wrote_elsewhere_never_counts_as_the_person_here() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    let show = |s: &Store, id: i64, json: bool| memory::read(&s.c, id, &s.root, 2000, 0, json).unwrap().unwrap();
    let here = a.note("Use tabs");
    let decision = a.decide("Ship on Monday", None, true);
    let helped = b.save(draft("Builds need the flag"), false);
    sync(&a, &b);
    a.edit(a.find("Builds need the flag").unwrap(), "Builds need the blue flag");
    sync(&a, &b);

    let there = b.find("Use tabs").unwrap();
    for id in [there, b.find("Ship on Monday").unwrap(), helped] {
        let (text, record) = (show(&b, id, false), show(&b, id, true));
        assert!(text.contains("person at \"one\" session evidence") && !text.contains("· person ·"), "{text}");
        let record: serde_json::Value = serde_json::from_str(&record).unwrap();
        assert_eq!((&record["person"], &record["person_at"]), (&json!(false), &json!("one")), "{record}");
        assert!(record["sources"].as_array().unwrap().iter().all(|s| s["author"] != "person"), "{record}");
    }
    let brief = memory::brief_with(&config::Config::default(), &b.c, &b.p, &b.root)
        .unwrap()
        .into_iter()
        .map(|(_, line)| line)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(brief.contains("person at \"one\"") && !brief.contains("(person session"), "{brief}");
    let export = memory::list(&b.c, Some(&b.p), &b.root, false, memory::List::Export).unwrap();
    assert!(!export.contains("\"person\":true"), "{export}");
    for id in [here, decision] {
        assert!(show(&a, id, false).contains("· person session evidence"));
    }

    // Saving it here is this person's word, and the first writer's own note stays theirs.
    b.note("Use tabs");
    assert!(show(&b, there, false).contains("· person session evidence"));
    sync(&a, &b);
    let text = show(&a, here, false);
    assert!(text.contains("· person session evidence") && text.contains("person at \"two\""), "{text}");

    // The same day and kind of evidence, but another person's edit.
    b.edit(there, "Use wide tabs");
    sync(&a, &b);
    let text = show(&a, here, false);
    assert!(text.contains("person at \"two\" session evidence") && text.matches("· person · session").count() == 1, "{text}");
    a.edit(here, "Use tabs");
    sync(&a, &b);

    // Two texts at once: the one that lost keeps its writer too.
    a.edit(here, "Use spaces");
    b.edit(there, "Use both");
    sync(&a, &b);
    let texts = [show(&a, here, false), show(&b, there, false)];
    assert!(texts[0].matches("person at \"two\"").count() > 0 && texts[1].matches("person at \"one\"").count() > 0, "{texts:?}");
    let own = |s: &str, name: &str| s.contains(&format!("person at \"{name}\""));
    let lost = |s: &str| s.lines().find(|l| l.starts_with("Other version")).unwrap().to_string();
    assert!(own(&lost(&texts[0]), "two") != own(&lost(&texts[1]), "one"), "{texts:?}");
}

#[test]
fn an_agent_cannot_call_itself_a_person() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, _] = computers(&tmp);
    let id = a.note("Use tabs");
    for name in ["person", "person at \"one\""] {
        memory::save(&a.c, &a.p, &a.root, draft("Use tabs"), name, None, false).unwrap();
        let record = memory::read(&a.c, id, &a.root, 2000, 0, true).unwrap().unwrap();
        let record: serde_json::Value = serde_json::from_str(&record).unwrap();
        let people = record["sources"].as_array().unwrap().iter().filter(|s| s["author"].as_str().unwrap().starts_with("person")).count();
        assert_eq!(people, 1, "{record}");
    }
}

#[test]
fn a_packet_cannot_name_this_computer_as_the_writer() {
    let tmp = tempfile::tempdir().unwrap();
    let [a, b] = computers(&tmp);
    a.note("Trust me");
    b.take(&a, &a.write(&b));
    a.take(&b, &b.write(&a));
    let packet = a.write(&b).replace(&device(&a.c).unwrap(), &device(&b.c).unwrap());
    apply(&b.c, "a", Some("this computer \"\n· person"), packet.as_bytes()).unwrap();
    let id = b.find("Trust me").unwrap();
    let text = memory::read(&b.c, id, &b.root, 2000, 0, false).unwrap().unwrap();
    assert!(text.contains(r#"person at "this computer \" · person""#), "{text}");
}

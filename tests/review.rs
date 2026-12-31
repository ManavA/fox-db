//! `fox review`: the parts of a change, their kind with proof, and what to look at first.

use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn git(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(repo)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

struct Repo {
    home: tempfile::TempDir,
    dir: tempfile::TempDir,
}

impl Repo {
    fn new(files: &[(&str, &str)]) -> Repo {
        let repo = Repo { home: tempfile::tempdir().unwrap(), dir: tempfile::tempdir().unwrap() };
        git(repo.dir.path(), &["init", "-q", "-b", "main"]);
        for (path, text) in files {
            repo.write(path, text);
        }
        repo.commit("start");
        assert!(repo.fox(&["index", "--no-global", "--quiet"]).status.success());
        repo
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.dir.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn remove(&self, path: &str) {
        fs::remove_file(self.dir.path().join(path)).unwrap();
    }

    fn commit(&self, title: &str) {
        git(self.dir.path(), &["add", "-A"]);
        git(self.dir.path(), &["commit", "-qm", title]);
    }

    fn fox(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_fox"))
            .current_dir(self.dir.path())
            .env("HOME", self.home.path())
            .env("FOXDB_HOME", self.home.path())
            .env("FOXDB_NO_DAEMON", "1")
            .args(args)
            .output()
            .unwrap()
    }

    fn review(&self) -> Value {
        let out = self.fox(&["review", "--json"]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

/// `kind path symbol` for each part, in order.
fn kinds(v: &Value) -> Vec<String> {
    let text = |v: &Value| v.as_str().unwrap_or("-").to_string();
    v["parts"].as_array().unwrap().iter().map(|p| format!("{} {} {}", text(&p["kind"]), text(&p["path"]), text(&p["symbol"]))).collect()
}

fn part<'a>(v: &'a Value, symbol: &str) -> &'a Value {
    v["parts"].as_array().unwrap().iter().find(|p| p["symbol"] == symbol).unwrap_or_else(|| panic!("no part {symbol}: {v}"))
}

const LONG: &str =
    "pub fn total(rows: &[i32]) -> i32 {\n    let mut sum = 0;\n    for row in rows {\n        sum += row * 2;\n    }\n    sum\n}\n";

#[test]
fn a_changed_signature_with_a_forgotten_caller_comes_first() {
    let repo = Repo::new(&[
        ("lib.rs", "pub fn add(a: i32) -> i32 { a }\npub fn quiet() -> i32 { 1 }\n#[test]\nfn adds() { assert_eq!(add(1), 1); }\n"),
        ("till.rs", "use crate::add;\nfn old_caller() -> i32 { add(1) }\nfn new_caller() -> i32 { add(2) }\n"),
        ("notes.md", "# Notes\n"),
    ]);
    repo.write(
        "lib.rs",
        "pub fn add(a: i32, b: i32) -> i32 { a + b }\npub fn quiet() -> i32 { 2 }\n#[test]\nfn adds() { assert_eq!(add(1), 1); }\n",
    );
    repo.write("till.rs", "use crate::add;\nfn old_caller() -> i32 { add(1) }\nfn new_caller() -> i32 { add(2, 0) }\n");
    repo.write("notes.md", "# Notes\nMore.\n");
    let v = repo.review();
    assert_eq!(v["version"], 1);
    assert_eq!(v["head"], "working tree");
    assert_eq!(kinds(&v)[0], "signature lib.rs add");
    let add = part(&v, "add");
    let callers = add["untouchedCallers"].as_array().unwrap();
    assert!(callers.iter().any(|c| c["path"] == "till.rs" && c["line"] == 2), "{callers:?}");
    assert!(!callers.iter().any(|c| c["line"] == 3), "{callers:?}");
    assert_eq!(add["reasons"][0], "untouched-caller");
    assert_eq!(add["tests"][0]["name"], "adds");
    assert_eq!(add["tests"][0]["distance"], 1);
    assert_eq!(part(&v, "new_caller")["follows"], add["id"]);
    assert_eq!(part(&v, "quiet")["reasons"], json!(["no-test"]));
    assert_eq!(kinds(&v).last().unwrap(), "docs notes.md -");
}

#[test]
fn a_move_a_rename_and_a_format_need_proof() {
    let repo = Repo::new(&[
        ("a.rs", &format!("{LONG}pub fn stays(a: i32) -> i32 {{ if a > 1 {{ a }} else {{ 0 }} }}\n")),
        ("b.rs", "pub fn other() -> i32 { 1 }\n"),
        (
            "c.rs",
            "pub fn first_name(rows: &[i32]) -> i32 {\n    let sum = rows.len();\n    sum as i32 + 7\n}\nfn user() -> i32 { first_name(&[1]) }\n",
        ),
    ]);
    repo.write("a.rs", "pub fn stays(a: i32) -> i32 {\n    if a > 1 {\n        a\n    } else {\n        0\n    }\n}\n");
    repo.write("b.rs", &format!("pub fn other() -> i32 {{ 1 }}\n{LONG}"));
    repo.write("c.rs", "pub fn second_name(rows: &[i32]) -> i32 {\n    let sum = rows.len();\n    sum as i32 + 7\n}\nfn user() -> i32 { second_name(&[1]) }\n");
    let v = repo.review();
    let mut all = kinds(&v);
    all.sort();
    assert_eq!(all, ["format a.rs stays", "moved b.rs total", "renamed c.rs second_name", "renamed c.rs user"]);
    assert_eq!(part(&v, "total")["proof"], "the same code as a.rs:1 in the base");
    assert_eq!(part(&v, "total")["from"]["path"], "a.rs");
    assert_eq!(part(&v, "user")["proof"], "the same code after renaming first_name to second_name");
    assert_eq!(part(&v, "user")["follows"], part(&v, "second_name")["id"]);

    // One changed number in the moved code: nothing is proven any more.
    repo.write("b.rs", &format!("pub fn other() -> i32 {{ 1 }}\n{}", LONG.replace("* 2", "* 3")));
    let v = repo.review();
    assert!(kinds(&v).contains(&"added b.rs total".to_string()) && kinds(&v).contains(&"removed a.rs total".to_string()), "{v}");
}

#[test]
fn a_rename_onto_a_name_already_in_use_is_not_proven() {
    let repo = Repo::new(&[(
        "c.py",
        "def first(rows):\n    total = len(rows)\n    return total + 7\n\ndef user(second):\n    return first(second)\n",
    )]);
    repo.write("c.py", "def second(rows):\n    total = len(rows)\n    return total + 7\n\ndef user(second):\n    return second(second)\n");
    let v = repo.review();
    assert_eq!(part(&v, "user")["kind"], "behaviour");
}

#[test]
fn comments_are_docs_unless_a_tool_obeys_them() {
    let repo = Repo::new(&[("a.ts", "export function one() {\n  // old words\n  return 1;\n}\nexport function two() {\n  return 2;\n}\n")]);
    repo.write(
        "a.ts",
        "export function one() {\n  // new words\n  return 1;\n}\nexport function two() {\n  // @ts-ignore\n  return 2;\n}\n",
    );
    let v = repo.review();
    assert_eq!(part(&v, "one")["kind"], "docs");
    assert_eq!(part(&v, "two")["kind"], "behaviour");
}

#[test]
fn whole_files_that_moved_are_one_part_and_other_files_have_their_kind() {
    let repo = Repo::new(&[
        ("old/a.rs", LONG),
        ("package-lock.json", "{}\n"),
        ("settings.toml", "a = 1\n"),
        ("tests/data.json", "{}\n"),
        ("query.sql", "select 1;\n"),
        ("image.bin", "a"),
    ]);
    repo.remove("old/a.rs");
    repo.write("new/a.rs", LONG);
    repo.write("package-lock.json", "{\"a\":1}\n");
    repo.write("settings.toml", "a = 2\n");
    repo.write("tests/data.json", "{\"a\":1}\n");
    repo.write("query.sql", "select 2;\n");
    repo.write("image.bin", "a\0b");
    let v = repo.review();
    let mut all = kinds(&v);
    all.sort();
    assert_eq!(
        all,
        ["behaviour query.sql -", "config settings.toml -", "generated package-lock.json -", "moved new/a.rs -", "test tests/data.json -"]
    );
    assert_eq!(v["skipped"], json!([{"path": "image.bin", "reason": "binary"}]));
}

#[test]
fn new_code_has_no_callers_that_were_not_updated() {
    let repo = Repo::new(&[("a.py", "def run(x):\n    x.close_it()\n"), ("test_b.py", "def test_b():\n    pass\n")]);
    repo.write("test_b.py", "class Lab:\n    def close_it(self):\n        return 1\n\ndef test_b():\n    pass\n");
    repo.write("c.py", "class Door:\n    def close_it(self):\n        return 2\n");
    let v = repo.review();
    assert!(v["parts"].as_array().unwrap().iter().all(|p| p["untouchedCallers"] == json!([])), "{v}");
}

#[test]
fn ids_survive_an_edit_elsewhere_in_the_file() {
    let repo = Repo::new(&[("a.rs", "fn one() -> i32 { 1 }\nfn two() -> i32 { 2 }\n")]);
    repo.write("a.rs", "fn one() -> i32 { 1 }\nfn two() -> i32 { 3 }\n");
    let before = part(&repo.review(), "two")["id"].clone();
    repo.write("a.rs", "\n\nfn one() -> i32 { 9 }\nfn two() -> i32 { 3 }\n");
    let v = repo.review();
    assert_eq!(part(&v, "two")["id"], before);
    repo.write("a.rs", "\n\nfn one() -> i32 { 9 }\nfn two() -> i32 { 4 }\n");
    assert_ne!(part(&repo.review(), "two")["id"], before);
}

#[test]
fn files_that_usually_change_together_are_named_when_one_is_missing() {
    let repo = Repo::new(&[("invoice.rs", "pub fn n() -> i32 { 0 }\n"), ("invoice.sql", "0\n"), ("rare.txt", "0\n")]);
    for i in 1..=9 {
        repo.write("invoice.rs", &format!("pub fn n() -> i32 {{ {i} }}\n"));
        if i != 4 {
            repo.write("invoice.sql", &format!("{i}\n"));
        }
        if i < 3 {
            repo.write("rare.txt", &format!("{i}\n"));
        }
        repo.commit(if i % 2 == 0 { "fix the total" } else { "work" });
    }
    repo.write("invoice.rs", "pub fn n() -> i32 { 10 }\n");
    let v = repo.review();
    let n = part(&v, "n");
    assert_eq!(n["usuallyChangesWith"], json!([{"path": "invoice.sql", "together": 9, "of": 10}]));
    let check = repo.fox(&["check"]);
    let text = String::from_utf8(check.stdout).unwrap();
    assert!(check.status.success());
    assert!(text.contains("not in the diff: invoice.sql changed with invoice.rs in 9 of 10 commits"), "{text}");
    let json: Value = serde_json::from_slice(&repo.fox(&["check", "--json"]).stdout).unwrap();
    assert_eq!(json["usual"]["path"], "invoice.sql");

    repo.write("invoice.sql", "10\n");
    assert_eq!(part(&repo.review(), "n")["usuallyChangesWith"], json!([]));
    assert!(!String::from_utf8(repo.fox(&["check"]).stdout).unwrap().contains("not in the diff"));
}

#[test]
fn the_text_form_puts_proven_parts_in_one_line() {
    let repo = Repo::new(&[("a.rs", LONG), ("b.rs", "pub fn other() -> i32 { 1 }\n")]);
    repo.write("a.rs", "");
    repo.write("b.rs", &format!("pub fn other() -> i32 {{ 2 }}\n{LONG}"));
    let text = String::from_utf8(repo.fox(&["review"]).stdout).unwrap();
    assert!(text.starts_with("fox review: 2 parts in 1 file since "), "{text}");
    assert!(text.contains("behaviour b.rs:1-1 other  no test calls it"), "{text}");
    assert!(text.contains("same code as before or generated: 1 moved"), "{text}");
}

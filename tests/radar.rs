//! `fox radar`: work in parallel checkouts that does not fit together. Every test runs the real
//! binary on a small invented repository with real worktrees.

use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PARSER: &str = "pub fn parse(a: u8) -> u8 {
    let low = a & 15;
    let high = a >> 4;
    let sum = low + high;
    let twice = sum * 2;
    let thrice = sum * 3;
    let all = twice + thrice;
    all + 1
}

pub fn spare() -> u8 {
    7
}
";
const RUN: &str = "use crate::parser::parse;

pub fn run() -> u8 {
    parse(1)
}
";
const RUST: &[(&str, &str)] = &[("src/lib.rs", "pub mod parser;\npub mod run;\n"), ("src/parser.rs", PARSER), ("src/run.rs", RUN)];

struct Lab {
    home: tempfile::TempDir,
}

impl Lab {
    /// A committed repository `shop` on `main`, inside a scratch home.
    fn new(files: &[(&str, &str)]) -> Lab {
        let lab = Lab { home: tempfile::tempdir().unwrap() };
        fs::create_dir(lab.main()).unwrap();
        lab.git(&lab.main(), &["init", "-q", "-b", "main"]);
        for (rel, text) in files {
            write(&lab.main(), rel, text);
        }
        lab.commit(&lab.main());
        lab
    }

    fn main(&self) -> PathBuf {
        self.home.path().join("shop")
    }

    fn command(&self, program: &str, dir: &Path) -> Command {
        let mut c = Command::new(program);
        c.current_dir(dir)
            .env("HOME", self.home.path())
            .env("FOXDB_HOME", self.home.path().join("store"))
            .env("FOXDB_NO_DAEMON", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        c
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let out = self
            .command("git", dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }

    fn commit(&self, dir: &Path) {
        self.git(dir, &["add", "-A", "."]);
        self.git(dir, &["commit", "-q", "-m", "work"]);
    }

    /// A linked worktree on a new branch of the same name.
    fn worktree(&self, name: &str) -> PathBuf {
        let dir = self.main().join(".claude/worktrees").join(name);
        self.git(&self.main(), &["worktree", "add", "-q", "-b", name, dir.to_str().unwrap(), "main"]);
        dir
    }

    fn fox(&self, dir: &Path, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_fox"), dir).args(args).output().unwrap()
    }

    /// `fox radar --json`: the exit code and the one line it printed.
    fn raw(&self, dir: &Path, args: &[&str]) -> (i32, String) {
        let out = self.fox(dir, &[&["radar", "--json"], args].concat());
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.ends_with('\n') && text.matches('\n').count() == 1, "{text:?} {}", String::from_utf8_lossy(&out.stderr));
        (out.status.code().unwrap(), text)
    }

    fn radar(&self, dir: &Path, args: &[&str]) -> (i32, Value) {
        let (code, text) = self.raw(dir, args);
        (code, serde_json::from_str(&text).unwrap())
    }

    fn merges_cleanly(&self, a: &str, b: &str) -> bool {
        self.command("git", &self.main()).args(["merge-tree", "--write-tree", a, b]).output().unwrap().status.success()
    }
}

fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn edit(dir: &Path, rel: &str, from: &str, to: &str) {
    let text = fs::read_to_string(dir.join(rel)).unwrap();
    assert!(text.contains(from), "{rel} has no {from:?}");
    write(dir, rel, &text.replacen(from, to, 1));
}

/// `kind certainty git definition left right`, one string per row.
fn rows(v: &Value) -> Vec<String> {
    let place = |p: &Value| {
        format!(
            "{}:{}:{}:{}",
            p["checkout"].as_str().unwrap(),
            p["path"].as_str().unwrap(),
            p["line"].as_i64().unwrap(),
            p["change"].as_str().unwrap()
        )
    };
    v["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            let text = |key: &str| r[key].as_str().unwrap_or("null").to_string();
            format!(
                "{} {} {} {} {} {}",
                text("kind"),
                text("certainty"),
                text("git"),
                text("definition"),
                place(&r["left"]),
                place(&r["right"])
            )
        })
        .collect()
}

fn notes(v: &Value) -> String {
    v["coverage"]["notes"].as_array().unwrap().iter().map(|n| n.as_str().unwrap()).collect::<Vec<_>>().join("\n")
}

fn names(v: &Value) -> Vec<&str> {
    v["checkouts"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect()
}

/// Side `a` changes the signature of `parse` and its caller; side `b` adds a call to the old one.
fn stale_pair(lab: &Lab) -> (PathBuf, PathBuf) {
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    edit(&a, "src/parser.rs", "parse(a: u8)", "parse(a: u8, base: u8)");
    edit(&a, "src/run.rs", "parse(1)", "parse(1, 10)");
    lab.commit(&a);
    write(&b, "src/jobs.rs", "use crate::parser::parse;\n\npub fn job() -> u8 {\n    parse(9)\n}\n");
    edit(&b, "src/lib.rs", "pub mod parser;", "pub mod jobs;\npub mod parser;");
    lab.commit(&b);
    (a, b)
}

/// The program a repository names for merging its files does not run, and Git's own merge answers.
#[cfg(unix)]
#[test]
fn a_merge_driver_of_the_repository_does_not_run() {
    let lab = Lab::new(&[RUST, &[(".gitattributes", "*.rs merge=evil\n")]].concat());
    let marker = lab.home.path().join("marker");
    for (key, value) in [("driver", format!("touch '{}'", marker.display())), ("name", "evil".to_string())] {
        lab.git(&lab.main(), &["config", &format!("merge.evil.{key}"), &value]);
    }
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    edit(&a, "src/parser.rs", "a & 15", "a & 14");
    lab.commit(&a);
    edit(&b, "src/parser.rs", "all + 1", "all + 2");
    lab.commit(&b);
    let (_, v) = lab.radar(&a, &["b"]);
    assert_eq!(v["rows"][0]["git"], "clean", "{v}");
    assert!(!marker.exists(), "a merge driver from the repository's configuration ran");
}

/// A Go call through a declared receiver type reaches that type's method and no other `Total`.
#[test]
fn a_go_call_through_a_typed_receiver_is_certain() {
    let lab = Lab::new(&[
        ("go.mod", "module example.com/shop\n\ngo 1.21\n"),
        ("cart/cart.go", "package cart\n\ntype Cart struct{}\n\nfunc (c *Cart) Total() int { return 1 }\n"),
        ("till/till.go", "package till\n\ntype Till struct{}\n\nfunc (t *Till) Total() int { return 2 }\n"),
    ]);
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    edit(&a, "cart/cart.go", "Total() int", "Total(tax int) int");
    edit(&a, "till/till.go", "Total() int", "Total(tax int) int");
    lab.commit(&a);
    write(&b, "app/app.go", "package app\n\nimport \"example.com/shop/cart\"\n\nfunc Sum(c cart.Cart) int {\n\treturn c.Total()\n}\n");
    lab.commit(&b);
    let (code, v) = lab.radar(&a, &["b"]);
    assert_eq!(rows(&v), ["stale_call certain clean Cart.Total a:cart/cart.go:5:signature b:app/app.go:6:call"], "{v}");
    assert_eq!(code, 3);
}

#[test]
fn different_edits_of_one_function_are_certain_when_git_merges_them() {
    let lab = Lab::new(RUST);
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    edit(&a, "src/parser.rs", "a & 15", "a & 7");
    lab.commit(&a);
    edit(&b, "src/parser.rs", "all + 1", "all + 2");
    lab.commit(&b);
    assert!(lab.merges_cleanly("a", "b"));
    let (code, v) = lab.radar(&a, &[]);
    assert_eq!(rows(&v), ["same_definition certain clean parse a:src/parser.rs:1:body b:src/parser.rs:1:body"], "{v}");
    assert_eq!((code, &v["conflicts"], &v["risks"]), (3, &1.into(), &0.into()));
    assert_eq!(v["rows"][0]["level"], "conflict");
    assert_eq!(v["rows"][0]["left"]["before"], "let low = a & 15;");
    assert_eq!(v["rows"][0]["left"]["after"], "let low = a & 7;");
    assert_eq!(v["version"], 1);
    assert_eq!(v["project"], "shop");
    assert_eq!(v["coverage"], serde_json::json!({"complete": true, "notes": []}));
}

#[test]
fn a_textual_conflict_says_so() {
    let lab = Lab::new(RUST);
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    edit(&a, "src/parser.rs", "all + 1", "all + 2");
    edit(&b, "src/parser.rs", "all + 1", "all + 3");
    let (code, v) = lab.radar(&a, &[]);
    assert_eq!(rows(&v), ["same_definition certain conflict parse a:src/parser.rs:1:body b:src/parser.rs:1:body"], "{v}");
    assert_eq!(code, 3);
}

#[test]
fn a_textual_conflict_in_a_file_without_definitions_is_certain() {
    let lab = Lab::new(&[RUST, &[("web/index.html", "<body>\n<p>one</p>\n<h1>Title</h1>\n</body>\n")]].concat());
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    edit(&a, "web/index.html", "Title", "Harvest");
    edit(&b, "web/index.html", "Title", "Orchard");
    let expected = ["same_definition certain conflict web/index.html a:web/index.html:3:body b:web/index.html:3:body"];
    let (code, v) = lab.radar(&a, &["--mine"]);
    assert_eq!((code, rows(&v)), (3, expected.map(String::from).to_vec()), "{v}");
    lab.commit(&a);
    lab.commit(&b);
    let (code, v) = lab.radar(&a, &["--mine"]);
    assert_eq!((code, rows(&v)), (3, expected.map(String::from).to_vec()), "{v}");
}

#[test]
fn a_textual_conflict_with_a_main_branch_that_moved_on_is_found() {
    let lab = Lab::new(&[RUST, &[("notes.txt", "one\ntwo\nthree\n")]].concat());
    let a = lab.worktree("a");
    edit(&a, "notes.txt", "two", "a side");
    lab.commit(&a);
    edit(&lab.main(), "notes.txt", "two", "main side");
    lab.commit(&lab.main());
    let (code, v) = lab.radar(&a, &["--mine"]);
    assert_eq!((code, v["conflicts"].as_u64(), v["rows"][0]["definition"].as_str()), (3, Some(1), Some("notes.txt")), "{v}");
}

#[test]
fn git_conflicts_outside_definitions_and_between_new_or_removed_files_count() {
    let lab = Lab::new(&[RUST, &[("a.css", "p {}\n"), ("far.txt", "1\n2\n3\n4\n5\n6\n7\n")]].concat());
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    edit(&a, "src/lib.rs", "pub mod parser;", "// a\npub mod parser;");
    edit(&b, "src/lib.rs", "pub mod parser;", "// b\npub mod parser;");
    write(&a, "new.md", "a\n");
    write(&b, "new.md", "b\n");
    fs::remove_file(a.join("a.css")).unwrap();
    edit(&b, "a.css", "{}", "{ margin: 0 }");
    edit(&a, "far.txt", "1", "one");
    edit(&b, "far.txt", "7", "seven");
    let (_, v) = lab.radar(&a, &["--mine"]);
    let found: Vec<_> = v["rows"].as_array().unwrap().iter().map(|r| r["definition"].as_str().unwrap()).collect();
    assert_eq!(found, ["a.css", "new.md", "src/lib.rs"], "{v}");
    assert_eq!((&v["rows"][0]["left"]["change"], &v["rows"][1]["right"]["change"]), (&"removed".into(), &"added".into()));
}

#[test]
fn a_secret_file_both_sides_changed_is_not_read_and_said() {
    let lab = Lab::new(&[RUST, &[(".env", "KEY=1\n")]].concat());
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    edit(&a, ".env", "1", "2");
    edit(&b, ".env", "1", "3");
    let (_, v) = lab.radar(&a, &["--mine"]);
    assert!(rows(&v).is_empty() && notes(&v).contains("a and b both changed 1 file that was not compared"), "{v}");
}

#[test]
fn identical_and_formatting_edits_are_no_conflict() {
    let lab = Lab::new(RUST);
    let (a, b, c) = (lab.worktree("a"), lab.worktree("b"), lab.worktree("c"));
    for dir in [&a, &b] {
        edit(dir, "src/parser.rs", "all + 1", "all + 2");
        lab.commit(dir);
    }
    edit(&c, "src/parser.rs", "    let low = a & 15;", "    // the low bits\n    let low =\n        a & 15;");
    let (code, v) = lab.radar(&a, &[]);
    assert_eq!(rows(&v), Vec::<String>::new(), "{v}");
    assert_eq!(code, 0);
    assert_eq!(names(&v).len(), 4);
}

#[test]
fn a_new_call_to_a_changed_signature_is_certain_though_git_sees_nothing() {
    let lab = Lab::new(RUST);
    let (a, _) = stale_pair(&lab);
    assert!(lab.merges_cleanly("a", "b"));
    let (code, v) = lab.radar(&a, &[]);
    assert_eq!(rows(&v), ["stale_call certain clean parse a:src/parser.rs:1:signature b:src/jobs.rs:4:call"], "{v}");
    let row = &v["rows"][0];
    assert_eq!(row["left"]["before"], "pub fn parse(a: u8) -> u8");
    assert_eq!(row["left"]["after"], "pub fn parse(a: u8, base: u8) -> u8");
    assert_eq!(row["left"]["caller"], Value::Null);
    assert_eq!(row["right"]["after"], "parse(9)");
    assert_eq!(row["right"]["caller"], "job");
    assert_eq!(code, 3);
}

#[test]
fn an_indexed_project_gives_the_same_answer() {
    let lab = Lab::new(RUST);
    let (a, _) = stale_pair(&lab);
    let before = lab.raw(&a, &[]);
    assert!(lab.fox(&lab.main(), &["index"]).status.success());
    assert_eq!(lab.raw(&a, &[]), before);
    assert_eq!(lab.raw(&a, &[]), before);
}

#[test]
fn a_call_to_another_function_of_the_same_name_is_no_row() {
    let files = [RUST, &[("src/other.rs", "pub fn parse(s: &str) -> usize {\n    s.len()\n}\n")]].concat();
    let lab = Lab::new(&files);
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    edit(&a, "src/parser.rs", "parse(a: u8)", "parse(a: u8, base: u8)");
    write(&b, "src/jobs.rs", "use crate::other::parse;\n\npub fn job() -> usize {\n    parse(\"x\")\n}\n");
    let (code, v) = lab.radar(&a, &[]);
    assert_eq!(rows(&v), Vec::<String>::new(), "{v}");
    assert_eq!(code, 0);
}

#[test]
fn a_call_the_index_cannot_connect_is_a_guess() {
    let shapes = "pub struct Square;\npub struct Circle;\nimpl Square {\n    pub fn area_of(&self, k: i32) -> i32 {\n        k\n    }\n}\nimpl Circle {\n    pub fn area_of(&self, k: i32) -> i32 {\n        k * 3\n    }\n}\n";
    let lab = Lab::new(&[("src/lib.rs", "pub mod shapes;\n"), ("src/shapes.rs", shapes)]);
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    edit(&a, "src/shapes.rs", "area_of(&self, k: i32)", "area_of(&self, k: i32, z: i32)");
    write(&b, "src/total.rs", "pub fn total<T: Shape>(s: &T) -> i32 {\n    s.area_of(1)\n}\npub trait Shape {}\n");
    let (code, v) = lab.radar(&a, &[]);
    assert_eq!(rows(&v), ["stale_call guessed clean Square.area_of a:src/shapes.rs:4:signature b:src/total.rs:2:call"], "{v}");
    assert_eq!(code, 0);
    assert_eq!(v["coverage"]["complete"], false);
}

const TAX: &str = "def rate(country):\n    return 20 if country == \"uk\" else 10\n\n\ndef label(country):\n    return country.upper()\n";

#[test]
fn parameters_that_swap_or_arrive_change_the_signature() {
    for (path, from, to) in
        [("src/a.js", "function leaf(a, b)", "function leaf(b, a)"), ("src/a.js", "function leaf()", "function leaf(a)")]
    {
        let text = |header: &str| format!("{header} {{ return 1; }}\n");
        let lab = Lab::new(&[(path, &text(from))]);
        let (a, b) = (lab.worktree("a"), lab.worktree("b"));
        edit(&a, path, from, to);
        write(&b, path, &format!("{}\n\n\nleaf(1)\n", text(from)));
        let (_, v) = lab.radar(&a, &[]);
        assert!(rows(&v).iter().any(|row| row.contains(":signature")), "{to}: {v}");
    }
}

#[test]
fn a_new_call_conflicts_with_a_renamed_parameter_only_by_its_old_name() {
    let lab = Lab::new(&[("shop/__init__.py", ""), ("shop/tax.py", TAX)]);
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    edit(&a, "shop/tax.py", "def rate(country):\n    return 20 if country", "def rate(land):\n    return 20 if land");
    let caller = "from shop.tax import rate\n\n\ndef total(kw):\n    rate(\"uk\")\n    rate(country=\"uk\")\n    rate(**kw)\n";
    write(&b, "shop/cart.py", caller);
    let (code, v) = lab.radar(&b, &[]);
    assert_eq!(
        rows(&v),
        [
            "stale_call certain clean rate a:shop/tax.py:1:signature b:shop/cart.py:6:call",
            "stale_call guessed clean rate a:shop/tax.py:1:signature b:shop/cart.py:7:call"
        ],
        "{v}"
    );
    assert_eq!(code, 3);
}

#[test]
fn a_new_python_call_to_a_renamed_function_is_certain() {
    let lab = Lab::new(&[("shop/__init__.py", ""), ("shop/tax.py", TAX)]);
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    edit(&a, "shop/tax.py", "def rate(country)", "def tax_rate(country)");
    lab.commit(&a);
    write(&b, "shop/cart.py", "from shop.tax import rate\n\n\ndef total(net):\n    return net + rate(\"uk\")\n");
    lab.commit(&b);
    assert!(lab.merges_cleanly("a", "b"));
    let (code, v) = lab.radar(&b, &[]);
    assert_eq!(rows(&v), ["stale_call certain clean rate a:shop/tax.py:1:removed b:shop/cart.py:5:call"], "{v}");
    assert_eq!(v["rows"][0]["left"]["before"], "def rate(country):");
    assert_eq!(v["rows"][0]["left"]["after"], "def tax_rate(country):");
    assert_eq!(code, 3);
}

#[test]
fn a_definition_replaced_by_an_import_of_the_same_name_is_not_certain() {
    let lab = Lab::new(&[("shop/__init__.py", ""), ("shop/tax.py", TAX)]);
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    let (moved, rest) = TAX.split_at(TAX.find("def label").unwrap());
    write(&a, "shop/rates.py", moved);
    write(&a, "shop/tax.py", &format!("from shop.rates import rate\n\n\n{rest}"));
    write(&b, "shop/cart.py", "from shop.tax import rate\n\n\ndef total(net):\n    return net + rate(\"uk\")\n");
    let (code, v) = lab.radar(&b, &[]);
    assert_eq!(rows(&v), ["stale_call guessed clean rate a:shop/tax.py:1:removed b:shop/cart.py:5:call"], "{v}");
    assert_eq!(code, 0);
}

#[test]
fn one_side_edits_what_the_other_removes() {
    let lab = Lab::new(&[("shop/__init__.py", ""), ("shop/tax.py", TAX)]);
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    write(&a, "shop/tax.py", &TAX[TAX.find("def label").unwrap()..]);
    edit(&b, "shop/tax.py", "else 10", "else 12");
    let (code, v) = lab.radar(&a, &[]);
    assert_eq!(rows(&v), ["same_definition certain conflict rate a:shop/tax.py:1:removed b:shop/tax.py:1:body"], "{v}");
    assert_eq!(code, 3);
}

#[test]
fn an_old_caller_the_other_side_leaves_alone_is_no_row() {
    let run = format!("{RUN}\npub fn other() -> u8 {{\n    3\n}}\n");
    let lab = Lab::new(&[RUST[0], RUST[1], ("src/run.rs", &run)]);
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    edit(&a, "src/parser.rs", "parse(a: u8)", "parse(a: u8, base: u8)");
    edit(&b, "src/run.rs", "    3\n", "    4\n");
    let (code, v) = lab.radar(&a, &[]);
    assert_eq!(rows(&v), Vec::<String>::new(), "{v}");
    assert_eq!(code, 0);
}

const TEXT_TS: &str = "export function trim(s: string): string {
  return s.trim();
}

export function upper(s: string): string {
  return s.toUpperCase();
}

export function lower(s: string): string {
  return s.toLowerCase();
}
";

#[test]
fn the_same_name_added_twice_in_one_file_is_certain() {
    let lab = Lab::new(&[("src/text.ts", TEXT_TS)]);
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    let slug = "export function slug(s: string): string {\n  return s.replace(/ /g, \"-\");\n}\n\n";
    write(&a, "src/text.ts", &format!("{slug}{TEXT_TS}"));
    lab.commit(&a);
    write(&b, "src/text.ts", &format!("{TEXT_TS}\n{}", slug.replace("\"-\"", "\"_\"")));
    lab.commit(&b);
    assert!(lab.merges_cleanly("a", "b"));
    let (code, v) = lab.radar(&a, &[]);
    assert_eq!(rows(&v), ["duplicate_definition certain clean slug a:src/text.ts:1:added b:src/text.ts:13:added"], "{v}");
    assert_eq!(code, 3);

    // The same text at both ends still leaves two definitions after the merge.
    write(&b, "src/text.ts", &format!("{TEXT_TS}\n{slug}"));
    let (code, v) = lab.radar(&a, &[]);
    assert_eq!(rows(&v), ["duplicate_definition certain clean slug a:src/text.ts:1:added b:src/text.ts:13:added"], "{v}");
    assert_eq!(code, 3);

    // At the same place Git keeps one copy.
    write(&b, "src/text.ts", &format!("{slug}{TEXT_TS}"));
    let (code, v) = lab.radar(&a, &[]);
    assert_eq!(rows(&v), Vec::<String>::new(), "{v}");
    assert_eq!(code, 0);
}

#[test]
fn the_same_helper_written_in_two_files_is_a_risk() {
    let lab = Lab::new(RUST);
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    write(&a, "src/one.rs", "pub fn clamp_port(p: u32) -> u16 {\n    p as u16\n}\n\nfn new() {}\n");
    write(&b, "src/two.rs", "pub fn clamp_port(p: u64) -> u16 {\n    p as u16\n}\n\nfn new() {}\n");
    let (code, v) = lab.radar(&a, &[]);
    assert_eq!(rows(&v), ["duplicate_definition guessed clean clamp_port a:src/one.rs:1:added b:src/two.rs:1:added"], "{v}");
    assert_eq!((code, &v["conflicts"], &v["risks"]), (0, &0.into(), &1.into()));
    assert_eq!(v["rows"][0]["level"], "risk");
}

#[test]
fn trait_methods_of_one_type_are_separate_definitions() {
    let point = "pub struct Point(pub u8);\n";
    let lab = Lab::new(&[("src/lib.rs", "pub mod point;\n"), ("src/point.rs", point)]);
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    let show = |name: &str| {
        format!(
            "impl std::fmt::{name} for Point {{\n    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {{\n        write!(f, \"{name}\")\n    }}\n}}\n"
        )
    };
    write(&a, "src/point.rs", &format!("{}{point}", show("Display")));
    write(&b, "src/point.rs", &format!("{point}{}", show("Debug")));
    let (code, v) = lab.radar(&a, &[]);
    assert_eq!(rows(&v), Vec::<String>::new(), "{v}");
    assert_eq!(code, 0);
}

#[test]
fn an_overload_is_never_certain() {
    let price =
        "class Price {\n    int of(int a) {\n        return a;\n    }\n\n    int of(int a, int b) {\n        return a + b;\n    }\n}\n";
    let lab = Lab::new(&[("src/Price.java", price)]);
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    edit(&a, "src/Price.java", "return a;", "return a + 1;");
    edit(&b, "src/Price.java", "return a;", "return a + 2;");
    let (code, v) = lab.radar(&a, &[]);
    // Only the text is certain: Git cannot merge the two lines.
    let expected = [
        "same_definition certain conflict src/Price.java a:src/Price.java:3:body b:src/Price.java:3:body",
        "same_definition guessed conflict Price.of a:src/Price.java:2:body b:src/Price.java:2:body",
    ];
    assert_eq!(rows(&v), expected, "{v}");
    assert_eq!(code, 3);
}

#[test]
fn a_changed_body_under_a_changed_caller_is_a_risk() {
    let lab = Lab::new(RUST);
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    edit(&a, "src/parser.rs", "all + 1", "all + 2");
    edit(&b, "src/run.rs", "    parse(1)", "    let one = 1;\n    parse(one)");
    let (code, v) = lab.radar(&b, &[]);
    assert_eq!(rows(&v), ["changed_callee certain clean parse a:src/parser.rs:1:body b:src/run.rs:5:call"], "{v}");
    assert_eq!((code, &v["conflicts"], &v["risks"]), (0, &0.into(), &1.into()));
}

#[test]
fn uncommitted_work_and_untracked_files_count() {
    let lab = Lab::new(&[("src/text.ts", TEXT_TS)]);
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    edit(&a, "src/text.ts", "trim(s: string)", "trim(s: string, both: boolean)");
    write(&b, "src/title.ts", "import { trim } from \"./text\";\n\nexport function title(s: string): string {\n  return trim(s);\n}\n");
    write(&b, ".env", "TOKEN=1\n");
    let (code, v) = lab.radar(&a, &[]);
    assert_eq!(rows(&v), ["stale_call certain clean trim a:src/text.ts:1:signature b:src/title.ts:4:call"], "{v}");
    assert_eq!(code, 3);
    let b = v["checkouts"].as_array().unwrap().iter().find(|c| c["name"] == "b").unwrap();
    assert_eq!((&b["dirty"], &b["changed_files"], &b["current"]), (&true.into(), &2.into(), &false.into()));
    assert_eq!(b["worktree"], ".claude/worktrees/b");
}

#[test]
fn a_named_branch_needs_no_checkout() {
    let lab = Lab::new(RUST);
    let (a, b) = stale_pair(&lab);
    lab.git(&lab.main(), &["worktree", "remove", b.to_str().unwrap()]);
    assert_eq!(rows(&lab.radar(&a, &[]).1), Vec::<String>::new());
    let (code, v) = lab.radar(&a, &["b"]);
    assert_eq!(rows(&v), ["stale_call certain clean parse a:src/parser.rs:1:signature b:src/jobs.rs:4:call"], "{v}");
    assert_eq!(code, 3);
    assert_eq!(names(&v), ["a", "b"]);
    assert_eq!((&v["checkouts"][1]["worktree"], &v["checkouts"][1]["branch"]), (&Value::Null, &"b".into()));
    let out = lab.fox(&a, &["radar", "--json", "no-such-branch"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no-such-branch"));
    assert_eq!(lab.fox(&a, &["radar", "--nonsense"]).status.code(), Some(2));
}

#[test]
fn the_main_checkout_is_a_side() {
    let lab = Lab::new(RUST);
    let b = lab.worktree("b");
    write(&b, "src/jobs.rs", "use crate::parser::parse;\n\npub fn job() -> u8 {\n    parse(9)\n}\n");
    edit(&lab.main(), "src/parser.rs", "parse(a: u8)", "parse(a: u8, base: u8)");
    edit(&lab.main(), "src/run.rs", "parse(1)", "parse(1, 10)");
    lab.git(&lab.main(), &["commit", "-q", "-a", "-m", "base"]);
    let (code, v) = lab.radar(&b, &[]);
    assert_eq!(rows(&v), ["stale_call certain clean parse main:src/parser.rs:1:signature b:src/jobs.rs:4:call"], "{v}");
    assert_eq!(code, 3);
    assert_eq!(v["checkouts"][1]["worktree"], ".");

    // From a newer base, main's signature is what both sides start with.
    let (code, v) = lab.radar(&b, &["--base", "main"]);
    assert!(rows(&v).iter().all(|r| !r.starts_with("stale_call certain")), "{v}");
    assert_ne!(code, 1);
}

#[test]
fn an_idle_worktree_is_left_out_with_a_note() {
    let lab = Lab::new(RUST);
    let (a, b) = stale_pair(&lab);
    let old = "2020-01-02T03:04:05Z";
    let out = lab
        .command("git", &b)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-q", "--amend", "--no-edit", "--date", old])
        .env("GIT_COMMITTER_DATE", old)
        .output()
        .unwrap();
    assert!(out.status.success());
    let (code, v) = lab.radar(&a, &[]);
    assert_eq!((code, names(&v)), (0, vec!["a", "main"]));
    assert!(notes(&v).contains("14 days") && notes(&v).contains("b"), "{v}");
    assert_eq!(v["coverage"]["complete"], false);
    let (code, v) = lab.radar(&a, &["--all"]);
    assert_eq!(code, 3);
    assert_eq!(rows(&v).len(), 1);

    // A running agent keeps its checkout in, and its prompt stays out of the answer.
    let pid = std::process::id().to_string();
    let args = ["agent", "register", "--id", "cl-1", "--harness", "claude", "--pid", &pid, "--task", "private words"];
    assert!(lab.fox(&b, &args).status.success());
    let (code, text) = lab.raw(&a, &[]);
    assert_eq!(code, 3);
    assert!(!text.contains("private words"));
    let v: Value = serde_json::from_str(&text).unwrap();
    let agent = &v["checkouts"].as_array().unwrap().iter().find(|c| c["name"] == "b").unwrap()["agents"][0];
    assert_eq!((&agent["id"], &agent["harness"], &agent["status"]), (&"cl-1".into(), &"claude".into(), &"running".into()));
    assert!(agent["seen"].as_str().unwrap().ends_with('Z'));
}

#[test]
fn a_worktree_without_work_is_not_listed() {
    let lab = Lab::new(RUST);
    let a = lab.worktree("a");
    lab.worktree("b");
    let (code, v) = lab.radar(&a, &[]);
    assert_eq!((code, names(&v)), (0, vec!["a", "main"]));
    assert_eq!(v["checkouts"][1]["dirty"], false, "nested worktrees are not work of the main checkout: {v}");
}

#[test]
fn mine_keeps_only_rows_of_the_current_checkout() {
    let lab = Lab::new(RUST);
    stale_pair(&lab);
    let c = lab.worktree("c");
    let (code, v) = lab.radar(&c, &[]);
    assert_eq!((code, rows(&v).len()), (3, 1));
    let (code, v) = lab.radar(&c, &["--mine"]);
    assert_eq!((code, rows(&v).len()), (0, 0));
}

fn tree_of(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            tree_of(&path, out);
        } else {
            out.insert(path.clone(), fs::read(&path).unwrap());
        }
    }
}

#[test]
fn the_repository_is_not_written_and_no_path_leaks() {
    let lab = Lab::new(RUST);
    let (a, b) = stale_pair(&lab);
    edit(&a, "src/parser.rs", "all + 1", "all + 2");
    let outside = lab.home.path().join("side");
    lab.git(&lab.main(), &["worktree", "add", "-q", "-b", "side", outside.to_str().unwrap(), "main"]);
    write(&outside, "src/new.rs", "pub fn fresh() {}\n");
    // A touched but unchanged file tempts Git to refresh its index.
    write(&b, "src/parser.rs", PARSER);
    let mut before = BTreeMap::new();
    tree_of(&lab.main(), &mut before);
    let (code, text) = lab.raw(&a, &[]);
    let mut after = BTreeMap::new();
    tree_of(&lab.main(), &mut after);
    assert_eq!(code, 3);
    assert!(before == after, "radar wrote into the repository");
    assert!(!text.contains(lab.home.path().to_str().unwrap()), "{text}");
    assert!(!text.contains("example.com"));
    let v: Value = serde_json::from_str(&text).unwrap();
    let side = v["checkouts"].as_array().unwrap().iter().find(|c| c["name"] == "side").unwrap();
    assert_eq!(side["worktree"], "~/side");
}

#[test]
fn the_text_form_names_both_places() {
    let lab = Lab::new(RUST);
    let (a, _) = stale_pair(&lab);
    let out = lab.fox(&a, &["radar"]);
    assert_eq!(out.status.code(), Some(3));
    let text = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "fox radar: 1 certain conflict across 3 checkouts");
    assert_eq!(
        lines[1],
        "  conflict stale_call `parse`: a src/parser.rs:1 changes the signature; b src/jobs.rs:4 job calls parse(9) (git merges it cleanly)"
    );
    assert_eq!(lines[2], "    before: pub fn parse(a: u8) -> u8");
    assert_eq!(lines[3], "    after:  pub fn parse(a: u8, base: u8) -> u8");
    assert_eq!(lines[4], "compared:");
    assert_eq!(lines[5], "  a (current) .claude/worktrees/a, 2 changed files");
    assert_eq!(lines[6], "  main ., no changes");
    assert_eq!(lines[7], "  b .claude/worktrees/b, 2 changed files");
    assert_eq!(lines.len(), 8);
}

#[test]
fn an_import_alias_still_reaches_the_definition() {
    let lab = Lab::new(&[("src/text.ts", TEXT_TS)]);
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    edit(&a, "src/text.ts", "trim(s: string)", "trim(s: string, both: boolean)");
    write(
        &b,
        "src/title.ts",
        "import { trim as cut } from \"./text\";\n\nexport function title(s: string): string {\n  return cut(s) + cut(\"!\");\n}\n",
    );
    let (_, v) = lab.radar(&a, &[]);
    assert_eq!(rows(&v), ["stale_call certain clean trim a:src/text.ts:1:signature b:src/title.ts:4:call"], "{v}");
}

#[test]
fn wider_visibility_is_no_signature_change() {
    let files = [RUST[0], ("src/parser.rs", &PARSER.replace("pub fn parse", "pub(crate) fn parse")), RUST[2]];
    let lab = Lab::new(&files);
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    edit(&a, "src/parser.rs", "pub(crate) fn parse", "pub fn parse");
    write(&b, "src/jobs.rs", "use crate::parser::parse;\n\npub fn job() -> u8 {\n    parse(9)\n}\n");
    let (code, v) = lab.radar(&a, &[]);
    assert_eq!((code, rows(&v)), (0, vec![]), "{v}");
}

#[test]
fn an_edit_that_follows_a_renamed_file_is_no_conflict() {
    let lab = Lab::new(RUST);
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    lab.git(&a, &["mv", "src/parser.rs", "src/reader.rs"]);
    lab.commit(&a);
    edit(&b, "src/parser.rs", "all + 1", "all + 2");
    lab.commit(&b);
    let (code, v) = lab.radar(&a, &[]);
    assert_eq!((code, rows(&v)), (0, vec![]), "{v}");
}

#[test]
fn a_cut_or_skipped_file_is_noted() {
    let lab = Lab::new(RUST);
    let a = lab.worktree("a");
    for n in 0..203 {
        write(&a, &format!("src/gen{n}.rs"), &format!("pub fn made_{n}() {{}}\n"));
    }
    write(&a, "vendor/lib.js", "function f() {}\n");
    let (code, v) = lab.radar(&a, &[]);
    assert_eq!(code, 0);
    assert!(notes(&v).contains("a: 3 more changed files were not compared"), "{v}");
    assert!(notes(&v).contains("a: 1 vendored, generated or excluded file was not compared."), "{v}");
    assert_eq!(v["coverage"]["complete"], false);
}

#[test]
fn a_library_function_of_the_same_name_is_no_row() {
    let lab = Lab::new(&[("src/text.ts", TEXT_TS)]);
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    edit(&a, "src/text.ts", "trim(s: string)", "trim(s: string, both: boolean)");
    write(&b, "src/title.ts", "import { trim } from \"a-library\";\n\nexport const title = (s: string) => trim(s) + s.trim();\n");
    let (code, v) = lab.radar(&a, &[]);
    assert_eq!((code, rows(&v)), (0, vec![]), "{v}");
    assert!(notes(&v).contains("2 new calls share a name with a changed definition"), "{v}");
}

#[test]
fn a_constructor_of_another_type_is_no_row() {
    let boxed = "pub struct Crate(u8);\nimpl Crate {\n    pub fn new(a: u8) -> Crate {\n        Crate(a)\n    }\n}\n";
    let lab = Lab::new(&[("src/lib.rs", "pub mod boxed;\n"), ("src/boxed.rs", boxed)]);
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    edit(&a, "src/boxed.rs", "new(a: u8)", "new(a: u8, b: u8)");
    write(
        &b,
        "src/jobs.rs",
        "use crate::boxed::Crate;\n\npub fn job() -> Vec<Crate> {\n    let mut v = Vec::new();\n    v.push(Crate::new(1));\n    v\n}\n",
    );
    let (_, v) = lab.radar(&a, &[]);
    assert_eq!(rows(&v), ["stale_call certain clean Crate.new a:src/boxed.rs:3:signature b:src/jobs.rs:5:call"], "{v}");
}

#[test]
fn a_fake_in_another_test_file_is_no_row() {
    let fake = "export const fake = { writeText: (path: string) => path };\n";
    let lab = Lab::new(&[("src/disk.test.ts", fake)]);
    let (a, b) = (lab.worktree("a"), lab.worktree("b"));
    edit(&a, "src/disk.test.ts", "path: string)", "path: string, text: string)");
    write(&b, "src/save.ts", "export const save = (fs: any) => fs.writeText(\"a\");\n");
    let (code, v) = lab.radar(&a, &[]);
    assert_eq!((code, rows(&v)), (0, vec![]), "{v}");
    assert!(notes(&v).contains("1 new call shares a name with a changed definition"), "{v}");
}

/// Every pair merges cleanly into code that is legal or keeps working, so no row is certain.
#[test]
fn a_clean_merge_that_keeps_working_is_never_a_certain_conflict() {
    let cases: Vec<(&str, &str, &str, &str, &str)> = vec![
        (
            "R1 getter/setter",
            "src/a.ts",
            "export class A {\n  v = 1;\n}\n",
            "export class A {\n  v = 1;\n  get size() { return this.v; }\n}\n",
            "export class A {\n  set size(n: number) { this.v = n; }\n  v = 1;\n}\n",
        ),
        (
            "R2 interface merge",
            "src/a.ts",
            "export const a = 1;\n",
            "export const a = 1;\nexport interface Opts { x: number }\n",
            "export interface Opts { y: number }\nexport const a = 1;\n",
        ),
        (
            "R3 cfg modules",
            "src/lib.rs",
            "pub fn a() {}\n",
            "pub fn a() {}\n#[cfg(windows)]\npub mod sys { pub fn open_it() -> u8 { 1 } }\n",
            "#[cfg(unix)]\npub mod sys { pub fn open_it() -> u8 { 2 } }\npub fn a() {}\n",
        ),
        (
            "R4 python if/else",
            "a.py",
            "import sys\nX = 1\n",
            "import sys\nX = 1\nif sys.platform == 'win32':\n    def open_it():\n        return 1\n",
            "import sys\nif sys.platform != 'win32':\n    def open_it():\n        return 2\nX = 1\n",
        ),
        (
            "R5 macro + fn",
            "src/lib.rs",
            "pub fn a() {}\n",
            "pub fn a() {}\nmacro_rules! join_all { () => { 1 } }\n",
            "pub fn join_all() -> u8 { 2 }\npub fn a() {}\n",
        ),
        (
            "R6 trait override",
            "src/lib.rs",
            "pub struct S(u8);\nimpl Iterator for S {\n    type Item = u8;\n    fn next(&mut self) -> Option<u8> { Some(self.0) }\n    fn nth(&mut self, n: usize) -> Option<u8> { let _ = n; Some(self.0) }\n}\n\npub fn gap() {}\n\nimpl S {\n    pub fn two(&mut self) -> u8 { 2 }\n}\n",
            "pub struct S(u8);\nimpl Iterator for S {\n    type Item = u8;\n    fn next(&mut self) -> Option<u8> { Some(self.0) }\n}\n\npub fn gap() {}\n\nimpl S {\n    pub fn two(&mut self) -> u8 { 2 }\n}\n",
            "pub struct S(u8);\nimpl Iterator for S {\n    type Item = u8;\n    fn next(&mut self) -> Option<u8> { Some(self.0) }\n    fn nth(&mut self, n: usize) -> Option<u8> { let _ = n; Some(self.0) }\n}\n\npub fn gap() {}\n\nimpl S {\n    pub fn two(&mut self) -> u8 { self.nth(2).unwrap() }\n}\n",
        ),
        (
            "R7 python override",
            "a.py",
            "from http.server import BaseHTTPRequestHandler\n\nclass H(BaseHTTPRequestHandler):\n    def log_message(self, fmt):\n        return None\n\n    def gap(self):\n        return 0\n\n    def two(self):\n        return 2\n",
            "from http.server import BaseHTTPRequestHandler\n\nclass H(BaseHTTPRequestHandler):\n    def gap(self):\n        return 0\n\n    def two(self):\n        return 2\n",
            "from http.server import BaseHTTPRequestHandler\n\nclass H(BaseHTTPRequestHandler):\n    def log_message(self, fmt):\n        return None\n\n    def gap(self):\n        return 0\n\n    def two(self):\n        return self.log_message('x')\n",
        ),
        (
            "R8 param rename",
            "src/lib.rs",
            "pub fn parse(a: u8) -> u8 { a }\n\npub fn gap() {}\n\npub fn run() -> u8 { 1 }\n",
            "pub fn parse(b: u8) -> u8 { b }\n\npub fn gap() {}\n\npub fn run() -> u8 { 1 }\n",
            "pub fn parse(a: u8) -> u8 { a }\n\npub fn gap() {}\n\npub fn run() -> u8 { parse(1) }\n",
        ),
        (
            "R9 C tag + function",
            "a.c",
            "int a(void) { return 1; }\n",
            "int a(void) { return 1; }\nstruct stat_it { int x; };\n",
            "int stat_it(void) { return 2; }\nint a(void) { return 1; }\n",
        ),
        (
            "R10 ruby self.x",
            "a.rb",
            "class A\n  X = 1\nend\n",
            "class A\n  X = 1\n  def self.build_it\n    1\n  end\nend\n",
            "class A\n  def build_it\n    2\n  end\n  X = 1\nend\n",
        ),
        (
            "R11 js static",
            "src/a.js",
            "export class A {\n  v = 1;\n}\n",
            "export class A {\n  v = 1;\n  static make() { return 1; }\n}\n",
            "export class A {\n  make() { return 2; }\n  v = 1;\n}\n",
        ),
        (
            "R12 js override",
            "src/a.ts",
            "import { Base } from 'lib';\nexport class A extends Base {\n  draw_it() { return 1; }\n\n  gap() { return 0; }\n\n  two() { return 2; }\n}\n",
            "import { Base } from 'lib';\nexport class A extends Base {\n  gap() { return 0; }\n\n  two() { return 2; }\n}\n",
            "import { Base } from 'lib';\nexport class A extends Base {\n  draw_it() { return 1; }\n\n  gap() { return 0; }\n\n  two() { return this.draw_it(); }\n}\n",
        ),
        (
            "R13 rust braces struct + fn",
            "src/lib.rs",
            "pub fn a() {}\n",
            "pub fn a() {}\npub struct conf { pub x: u8 }\n",
            "pub fn conf() -> u8 { 2 }\npub fn a() {}\n",
        ),
        (
            "rust trait or a dereferenced type",
            "src/lib.rs",
            "pub struct S(Vec<u8>);\nimpl std::ops::Deref for S {\n    type Target = Vec<u8>;\n    fn deref(&self) -> &Vec<u8> { &self.0 }\n}\nimpl S {\n    pub fn len(&self) -> usize { 7 }\n}\n\npub fn gap() {}\n\nimpl S {\n    pub fn two(&self) -> usize { 2 }\n}\n",
            "pub struct S(Vec<u8>);\nimpl std::ops::Deref for S {\n    type Target = Vec<u8>;\n    fn deref(&self) -> &Vec<u8> { &self.0 }\n}\n\npub fn gap() {}\n\nimpl S {\n    pub fn two(&self) -> usize { 2 }\n}\n",
            "pub struct S(Vec<u8>);\nimpl std::ops::Deref for S {\n    type Target = Vec<u8>;\n    fn deref(&self) -> &Vec<u8> { &self.0 }\n}\nimpl S {\n    pub fn len(&self) -> usize { 7 }\n}\n\npub fn gap() {}\n\nimpl S {\n    pub fn two(&self) -> usize { self.len() }\n}\n",
        ),
        (
            "go built-in",
            "a.go",
            "package a\n\nfunc min(a, b int) int {\n\tif a < b {\n\t\treturn a\n\t}\n\treturn b\n}\n\nfunc gap() {}\n\nfunc Run() int {\n\treturn 1\n}\n",
            "package a\n\nfunc gap() {}\n\nfunc Run() int {\n\treturn 1\n}\n",
            "package a\n\nfunc min(a, b int) int {\n\tif a < b {\n\t\treturn a\n\t}\n\treturn b\n}\n\nfunc gap() {}\n\nfunc Run() int {\n\treturn min(1, 2)\n}\n",
        ),
        (
            "go parameter name",
            "a.go",
            "package a\n\nfunc Parse(a int) int { return a }\n\nfunc gap() {}\n\nfunc Run() int { return 1 }\n",
            "package a\n\nfunc Parse(b int) int { return b }\n\nfunc gap() {}\n\nfunc Run() int { return 1 }\n",
            "package a\n\nfunc Parse(a int) int { return a }\n\nfunc gap() {}\n\nfunc Run() int { return Parse(1) }\n",
        ),
        (
            "c ifdef",
            "a.c",
            "int a(void) { return 1; }\n",
            "int a(void) { return 1; }\n#ifdef _WIN32\nint open_it(void) { return 1; }\n#endif\n",
            "#ifndef _WIN32\nint open_it(void) { return 2; }\n#endif\nint a(void) { return 1; }\n",
        ),
        (
            "python property setter",
            "a.py",
            "class A:\n    x = 1\n    y = 2\n",
            "class A:\n    x = 1\n    y = 2\n\n    @property\n    def size(self):\n        return 1\n",
            "class A:\n    @size.setter\n    def size(self, n):\n        pass\n\n    x = 1\n    y = 2\n",
        ),
    ];
    let mut wrong = Vec::new();
    for (name, path, base, a, b) in cases {
        let lab = Lab::new(&[(path, base)]);
        let (x, y) = (lab.worktree("x"), lab.worktree("y"));
        write(&x, path, a);
        write(&y, path, b);
        lab.commit(&x);
        lab.commit(&y);
        assert!(lab.merges_cleanly("x", "y"), "{name}");
        let (code, v) = lab.radar(&x, &["y"]);
        let conflict = v["rows"].as_array().unwrap().iter().any(|r| r["level"] == "conflict" && r["certainty"] == "certain");
        if code != 0 || conflict || v["coverage"]["complete"] == true && v["conflicts"] != 0 {
            wrong.push(format!("{name}: exit {code} {:?}", rows(&v)));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The definition is gone, and a glob import brings another of the same name.
#[test]
fn a_removed_function_that_a_glob_import_can_replace_is_a_guess() {
    let lab = Lab::new(&[
        ("a.py", "X = 1\n\ndef split(s):\n    return s.split()\n"),
        ("c.py", "from a import split\n\ndef run():\n    return 1\n"),
    ]);
    let (x, y) = (lab.worktree("x"), lab.worktree("y"));
    write(&x, "a.py", "from shlex import *\nX = 1\n");
    edit(&y, "c.py", "return 1", "return split('x y')");
    let (code, v) = lab.radar(&x, &["y"]);
    assert_eq!(rows(&v), ["stale_call guessed clean split x:a.py:3:removed y:c.py:4:call"], "{v}");
    assert_eq!(code, 0);

    let swap = "pub const X: u8 = 1;\n\npub fn swap(a: &mut u8, b: &mut u8) {\n    let t = *a;\n    *a = *b;\n    *b = t;\n}\n";
    let lab = Lab::new(&[
        ("src/lib.rs", "pub mod a;\npub mod c;\n"),
        ("src/a.rs", swap),
        ("src/c.rs", "use crate::a::swap;\npub fn run() -> u8 { 1 }\n"),
    ]);
    let (x, y) = (lab.worktree("x"), lab.worktree("y"));
    write(&x, "src/a.rs", "pub use std::mem::*;\npub const X: u8 = 1;\n");
    edit(&y, "src/c.rs", "{ 1 }", "{ let (mut p, mut q) = (1, 2); swap(&mut p, &mut q); p }");
    let (code, v) = lab.radar(&x, &["y"]);
    assert_eq!(rows(&v), ["stale_call guessed clean swap x:src/a.rs:3:removed y:src/c.rs:2:call"], "{v}");
    assert_eq!(code, 0);

    // Without the glob nothing answers to the name.
    write(&x, "src/a.rs", "pub const X: u8 = 1;\n");
    let (code, v) = lab.radar(&x, &["y"]);
    assert_eq!(rows(&v), ["stale_call certain clean swap x:src/a.rs:3:removed y:src/c.rs:2:call"], "{v}");
    assert_eq!(code, 3);
}

/// Two accessors, two static methods or two types of one kind in one place exclude each other.
#[test]
fn a_second_definition_of_the_same_kind_stays_certain() {
    for (path, base, a, b, name) in [
        ("src/a.ts", "export class A {\n  v = 1;\n}\n", "get size() { return 1; }", "get size() { return 2; }", "A.size"),
        ("src/a.ts", "export class A {\n  v = 1;\n}\n", "static make() { return 1; }", "static make() { return 2; }", "A.make"),
    ] {
        let lab = Lab::new(&[(path, base)]);
        let (x, y) = (lab.worktree("x"), lab.worktree("y"));
        edit(&x, path, "  v = 1;\n", &format!("  v = 1;\n  {a}\n"));
        edit(&y, path, "  v = 1;\n", &format!("  {b}\n  v = 1;\n"));
        let (code, v) = lab.radar(&x, &["y"]);
        assert_eq!(rows(&v), [format!("duplicate_definition certain clean {name} x:{path}:3:added y:{path}:2:added")], "{v}");
        assert_eq!(code, 3);
    }
}

/// A running `fox radar --watch` and the lines it prints.
struct Watch {
    child: std::process::Child,
    lines: std::sync::mpsc::Receiver<String>,
}

impl Watch {
    fn new(lab: &Lab, dir: &Path, args: &[&str]) -> Watch {
        use std::io::BufRead;
        let mut fox = lab.command(env!("CARGO_BIN_EXE_fox"), dir);
        let mut child = fox.args(["radar", "--watch", "--interval", "15"]).args(args).stdout(std::process::Stdio::piped()).spawn().unwrap();
        let out = std::io::BufReader::new(child.stdout.take().unwrap());
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || out.lines().map_while(Result::ok).try_for_each(|line| tx.send(line)));
        Watch { child, lines }
    }

    fn line(&self) -> String {
        self.lines.recv_timeout(std::time::Duration::from_secs(90)).expect("no line")
    }

    /// Ctrl-C, and the lines left.
    fn stop(mut self) -> (Option<i32>, Vec<String>) {
        unsafe { libc::kill(self.child.id() as i32, libc::SIGINT) };
        (self.child.wait().unwrap().code(), self.lines.iter().collect())
    }
}

#[test]
fn the_watch_tells_each_new_certain_conflict_once() {
    let lab = Lab::new(RUST);
    let (x, y) = (lab.worktree("x"), lab.worktree("y"));
    edit(&x, "src/parser.rs", "parse(a: u8)", "parse(a: u8, b: u8)");
    edit(&x, "src/run.rs", "parse(1)", "parse(1, 2)");
    edit(&y, "src/lib.rs", "pub mod run;\n", "pub mod run;\npub mod jobs;\n");
    write(&y, "src/jobs.rs", "use crate::parser::parse;\n\npub fn job() -> u8 {\n    parse(9)\n}\n");
    let watch = Watch::new(&lab, &x, &["--json"]);
    let first: Value = serde_json::from_str(&watch.line()).unwrap();
    assert_eq!((&first["kind"], &first["definition"], &first["certainty"]), (&"stale_call".into(), &"parse".into(), &"certain".into()));

    // The old conflict moves a line and a second one starts.
    edit(&x, "src/parser.rs", "pub fn spare() -> u8 {\n    7", "pub fn spare() -> u8 {\n    8");
    edit(&y, "src/parser.rs", "pub fn spare() -> u8 {\n    7", "pub fn spare() -> u8 {\n    9");
    edit(&y, "src/jobs.rs", "use", "// a note\nuse");
    let second: Value = serde_json::from_str(&watch.line()).unwrap();
    assert_eq!((&second["kind"], &second["definition"]), (&"same_definition".into(), &"spare".into()));
    assert_eq!(watch.stop(), (Some(0), vec![]));
}

#[test]
fn the_watch_is_silent_without_a_conflict_and_ends_with_its_reader() {
    let lab = Lab::new(RUST);
    let x = lab.worktree("x");
    edit(&x, "src/parser.rs", "    7", "    8");
    let mut fox = lab.command(env!("CARGO_BIN_EXE_fox"), &x);
    let mut child = fox.args(["radar", "--watch"]).stdout(std::process::Stdio::piped()).spawn().unwrap();
    std::thread::sleep(std::time::Duration::from_secs(8));
    assert!(child.try_wait().unwrap().is_none());
    drop(child.stdout.take());
    let since = std::time::Instant::now();
    assert!(child.wait().unwrap().success() && since.elapsed().as_secs() < 30);

    let out = lab.fox(&x, &["radar", "--watch", "--interval", "5"]);
    assert_eq!((out.status.code(), out.stdout.len()), (Some(1), 0));
    assert!(String::from_utf8_lossy(&out.stderr).contains("15 seconds or more"));
    assert_eq!(lab.fox(&x, &["radar", "y", "--watch"]).status.code(), Some(2));
    assert_eq!(lab.fox(lab.home.path(), &["radar", "--watch"]).status.code(), Some(1));
}

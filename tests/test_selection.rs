//! `fox tests`: which tests a change reaches, how sure that is, and what no test covers.

use foxdb::test_selection::{self, Caps};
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
        repo.commit();
        assert!(repo.fox(&["index", "--no-global", "--quiet"]).status.success());
        repo
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.dir.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn edit(&self, path: &str, from: &str, to: &str) {
        let text = fs::read_to_string(self.dir.path().join(path)).unwrap();
        assert!(text.contains(from), "{path} has no {from:?}");
        self.write(path, &text.replacen(from, to, 1));
    }

    fn commit(&self) {
        git(self.dir.path(), &["add", "-A"]);
        git(self.dir.path(), &["commit", "-qm", "change"]);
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

    fn tests(&self, args: &[&str]) -> Value {
        let out = self.fox(&[&["tests"], args, &["--json"]].concat());
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

/// `path:line name certainty` per selected test.
fn selected(v: &Value) -> Vec<String> {
    v["tests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            format!("{}:{} {} {}", t["path"].as_str().unwrap(), t["line"], t["name"].as_str().unwrap(), t["certainty"].as_str().unwrap())
        })
        .collect()
}

/// `path name reason` per uncovered row.
fn uncovered(v: &Value) -> Vec<String> {
    let text = |v: &Value| v.as_str().unwrap_or("-").to_string();
    v["uncovered"].as_array().unwrap().iter().map(|u| format!("{} {} {}", text(&u["path"]), text(&u["name"]), text(&u["reason"]))).collect()
}

const CHAIN: &str = "fn changed() -> i32 { 1 }
fn helper() -> i32 { changed() }
#[test]
fn reaches() { assert_eq!(helper(), 1); }
#[test]
fn unrelated() {}
";

#[test]
fn a_change_selects_the_tests_that_call_it_through_a_helper() {
    let repo = Repo::new(&[("lib.rs", CHAIN)]);
    repo.edit("lib.rs", "{ 1 }", "{ 2 }");
    for args in [&["changed"][..], &["diff"], &[]] {
        let v = repo.tests(args);
        assert_eq!(selected(&v), ["lib.rs:4 reaches certain"], "{args:?}");
        assert_eq!(v["tests"][0]["reaches"], json!(["changed"]));
        assert_eq!(uncovered(&v), Vec::<String>::new());
        assert_eq!(v["run"], Value::Null);
        assert_eq!(v["stale"], false);
    }
    repo.commit();
    assert_eq!(selected(&repo.tests(&["diff"])), Vec::<String>::new());
    let v = repo.tests(&["diff", "--base", "HEAD^"]);
    assert_eq!(selected(&v), ["lib.rs:4 reaches certain"]);
    assert_eq!(v["base"].as_str().unwrap().len(), 40);

    // One guessed hop below a certain one makes the path a guess.
    let db = rusqlite::Connection::open(repo.home.path().join("fox.db")).unwrap();
    assert_eq!(db.execute("UPDATE ts_ref SET amb = 2 WHERE name = 'changed' AND kind = 'call'", []).unwrap(), 1);
    assert_eq!(selected(&repo.tests(&["changed"])), ["lib.rs:4 reaches guessed"]);
}

#[test]
fn an_ambiguous_name_selects_guesses_and_an_unknown_name_is_uncovered() {
    let repo =
        Repo::new(&[("a.rs", "fn same() {}\n#[test]\nfn one() { same(); }\n"), ("b.rs", "fn same() {}\n#[test]\nfn two() { same(); }\n")]);
    let v = repo.tests(&["same"]);
    assert_eq!(selected(&v), ["a.rs:3 one guessed", "b.rs:3 two guessed"]);
    assert_eq!(v["coverage"]["complete"], false);
    assert_eq!(uncovered(&repo.tests(&["missing"])), ["- missing unresolved"]);
}

#[test]
fn every_change_without_a_test_has_a_reason() {
    let repo = Repo::new(&[
        ("Cargo.toml", "[package]\nname = \"a\"\n"),
        ("README.md", "# A\n"),
        ("src/lib.rs", "use std::fmt;\nconst LIMIT: i32 = 1;\n\nfn gone() {}\nfn kept() {}\n"),
        ("src/old.rs", "fn old() {}\n"),
        ("app/settings.py", "LIMIT = 1\n\nclass Options:\n    retries = 1\n"),
    ]);
    repo.edit("Cargo.toml", "\"a\"", "\"b\"");
    repo.edit("README.md", "A", "B");
    repo.edit("src/lib.rs", "= 1", "= 2");
    repo.edit("src/lib.rs", "fn gone() {}\n", "");
    repo.edit("src/lib.rs", "kept() {}", "kept() { }");
    repo.edit("app/settings.py", "LIMIT = 1", "LIMIT = 2");
    repo.edit("app/settings.py", "retries = 1", "retries = 2");
    fs::remove_file(repo.dir.path().join("src/old.rs")).unwrap();
    let v = repo.tests(&["diff"]);
    assert_eq!(selected(&v), Vec::<String>::new());
    assert_eq!(
        uncovered(&v),
        [
            "Cargo.toml - not_code",
            "app/settings.py LIMIT no_test",
            "app/settings.py Options no_test",
            "src/lib.rs - top_level",
            "src/lib.rs gone removed",
            "src/lib.rs kept no_test",
            "src/old.rs - removed",
        ]
    );
    assert_eq!(v["coverage"]["complete"], false);
    let text = String::from_utf8(repo.fox(&["tests"]).stdout).unwrap();
    assert!(text.contains("Cargo.toml") && text.contains("not proven"), "{text}");
}

#[test]
fn a_comment_or_blank_line_outside_a_definition_changes_nothing() {
    let repo = Repo::new(&[("lib.rs", CHAIN)]);
    repo.write("lib.rs", &format!("// A note.\n\n{CHAIN}"));
    let v = repo.tests(&["diff"]);
    assert_eq!((selected(&v), uncovered(&v)), (vec![], vec![]));
}

#[test]
fn a_changed_test_selects_itself_and_changed_test_setup_selects_its_file() {
    let source = "use std::fmt;\n#[test]\nfn first() { let _ = 1; }\n#[test]\nfn second() {}\n";
    let repo = Repo::new(&[("tests/it.rs", source)]);
    repo.edit("tests/it.rs", "= 1", "= 2");
    assert_eq!(selected(&repo.tests(&["diff"])), ["tests/it.rs:3 first certain"]);
    // An attribute belongs to the test under it.
    repo.write("tests/it.rs", &source.replacen("#[test]\nfn second", "#[test]\n#[ignore]\nfn second", 1));
    assert_eq!(selected(&repo.tests(&["diff"])), ["tests/it.rs:6 second certain"]);
    repo.write("tests/it.rs", &source.replacen("std::fmt", "std::io", 1));
    let v = repo.tests(&["diff"]);
    assert_eq!(selected(&v), ["tests/it.rs:3 first guessed", "tests/it.rs:5 second guessed"]);
    assert_eq!(uncovered(&v), Vec::<String>::new());
}

#[test]
fn a_file_edited_after_indexing_gives_no_certain_test() {
    let repo = Repo::new(&[
        ("target.js", "export function target() { return 1; }\n"),
        ("target.test.js", "import { target } from './target.js';\ntest('direct', () => { target(); });\n"),
    ]);
    assert_eq!(selected(&repo.tests(&["target", "--no-fresh"])), ["target.test.js:2 direct certain"]);
    repo.edit("target.test.js", "import { target }", "import { other as target }");
    let v = repo.tests(&["target", "--no-fresh"]);
    assert_eq!(selected(&v), ["target.test.js:2 direct guessed"]);
    assert_eq!(v["stale"], true);
}

#[test]
fn a_trait_method_implementation_reaches_tests_as_a_guess() {
    let repo = Repo::new(&[(
        "lib.rs",
        "pub trait Shape { fn surface_area(&self) -> i32; }\npub struct Square;\nimpl Shape for Square {\n    fn surface_area(&self) -> i32 { 4 }\n}\nfn total(s: &dyn Shape) -> i32 { s.surface_area() }\n#[test]\nfn adds() { total(&Square); }\n",
    )]);
    repo.edit("lib.rs", "{ 4 }", "{ 5 }");
    let v = repo.tests(&["diff"]);
    assert_eq!(selected(&v), ["lib.rs:8 adds guessed"]);
}

#[test]
fn an_integration_test_reaches_its_crate_through_the_crate_name() {
    let test = "use my_demo::math::add;
use other as my_other;
#[test]
fn uses_add() { assert_eq!(add(), 1); }
#[test]
fn uses_top() { my_demo::top(); }
#[test]
fn unrelated() { my_other::math::add(); elsewhere::add(); }
#[test]
fn same_place_elsewhere() { other::math::add(); }
";
    let repo = Repo::new(&[
        ("Cargo.toml", "[package]\nname = \"my-demo\"\n"),
        ("src/lib.rs", "pub mod math;\npub fn top() {}\n"),
        ("src/math.rs", "pub fn add() -> i32 { 1 }\n"),
        ("tests/it.rs", test),
    ]);
    assert_eq!(
        selected(&repo.tests(&["add"])),
        ["tests/it.rs:4 uses_add certain", "tests/it.rs:8 unrelated guessed", "tests/it.rs:10 same_place_elsewhere guessed"]
    );
    assert_eq!(selected(&repo.tests(&["top"])), ["tests/it.rs:6 uses_top certain"]);
    // A local binding can hide the import.
    repo.write("tests/it.rs", &format!("{test}fn hides(x: Option<fn()>) {{ if let Some(add) = x {{ add(); }} }}\n"));
    assert_eq!(selected(&repo.tests(&["add"]))[0], "tests/it.rs:4 uses_add guessed");
    // A dependency of the same name could be what the path means.
    repo.write("tests/it.rs", test);
    repo.write("Cargo.toml", "[package]\nname = \"my-demo\"\n[dependencies]\nmy_demo = \"1\"\n");
    assert_eq!(selected(&repo.tests(&["add"]))[0], "tests/it.rs:4 uses_add guessed");
    // So could a file that no `mod` declares.
    repo.write("Cargo.toml", "[package]\nname = \"my-demo\"\n");
    repo.write("src/lib.rs", "pub fn top() {}\n");
    assert_eq!(selected(&repo.tests(&["add"]))[0], "tests/it.rs:4 uses_add guessed");
}

#[test]
fn a_call_known_only_by_a_common_name_is_not_followed_past_a_test() {
    let repo = Repo::new(&[(
        "lib.rs",
        "pub struct Store;
impl Store {
    pub fn create(&self) {}
    pub fn rebuild_index(&self) {}
}
fn opens(x: Unknown) { x.create(); }
fn repairs(x: Unknown) { x.rebuild_index(); }
#[test]
fn far() { opens(); }
#[test]
fn near(x: Unknown) { x.create(); }
#[test]
fn distinct() { repairs(); }
",
    )]);
    let v = repo.tests(&["Store.create"]);
    assert_eq!(selected(&v), ["lib.rs:11 near guessed"]);
    assert!(v["coverage"]["notes"].to_string().contains("1 call was not followed"), "{v}");
    assert_eq!(selected(&repo.tests(&["Store.rebuild_index"])), ["lib.rs:13 distinct guessed"]);
}

#[test]
fn a_cap_on_the_walk_is_noted_and_leaves_the_rest_unresolved() {
    let repo = Repo::new(&[("lib.rs", CHAIN)]);
    unsafe {
        std::env::set_var("FOXDB_HOME", repo.home.path());
    }
    let c = foxdb::db::open_ro().unwrap();
    let p = foxdb::project::find(&c, &foxdb::project::locate(repo.dir.path())).unwrap().unwrap();
    let select = |caps| test_selection::for_symbols(&c, &p, &["changed".to_string()], caps).unwrap();
    let all = select(Caps::default());
    assert_eq!((all.tests.len(), all.complete), (1, true), "{:?}", all.notes);
    let short = select(Caps { steps: 1, ..Caps::default() });
    assert!(short.tests.is_empty() && !short.complete && short.notes[0].contains("Stopped after following 1 callers"), "{short:?}");
    assert_eq!(short.uncovered[0].reason, test_selection::Reason::Unresolved);
    let unread = select(Caps { bytes: 1, ..Caps::default() });
    assert!(unread.tests.is_empty() && !unread.complete, "{unread:?}");
}

#[test]
fn recognizes_rust_test_attributes() {
    let repo = Repo::new(&[(
        "lib.rs",
        "fn target() {}
#[tokio::test]
async fn on_tokio() { target(); }
#[rstest]
#[case(1)]
fn with_cases(#[case] n: i32) { target(); }
#[test_case(1; \"one\")]
fn with_names(n: i32) { target(); }
#[cfg(test)]
mod tests {
    use super::*;
    mod inner {
        #[test]
        fn nested() { super::super::target(); }
    }
}
fn not_a_test() { target(); }
",
    )]);
    let v = repo.tests(&["target"]);
    let names: Vec<_> = v["tests"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["on_tokio", "with_cases", "with_names", "tests::inner::nested"]);
}

#[test]
fn recognizes_go_and_python_tests() {
    let repo = Repo::new(&[
        (
            "subject_test.go",
            "package subject\nimport \"testing\"\nfunc goTarget() {}\nfunc TestReach(t *testing.T) { goTarget() }\nfunc Testhelper(t *testing.T) { goTarget() }\nfunc TestInvalid() { goTarget() }\nfunc TestWrong(t *testing.B) { goTarget() }\n",
        ),
        (
            "test_subject.py",
            "def py_target():\n    pass\n\ndef test_reach():\n    py_target()\n\nclass TestGroup:\n    def test_method(self):\n        py_target()\n\nclass Other:\n    def test_not_collected(self):\n        py_target()\n\ndef helper():\n    py_target()\n",
        ),
        ("runner.py", "def lone_target():\n    pass\n\ndef test_connection():\n    lone_target()\n"),
    ]);
    assert_eq!(selected(&repo.tests(&["goTarget"])), ["subject_test.go:4 TestReach certain"]);
    assert_eq!(
        selected(&repo.tests(&["py_target"])),
        ["test_subject.py:4 test_reach certain", "test_subject.py:8 TestGroup::test_method certain"]
    );
    let v = repo.tests(&["lone_target"]);
    assert_eq!((selected(&v), uncovered(&v)), (vec![], vec!["runner.py lone_target no_test".to_string()]));
}

#[test]
fn recognizes_js_tests_with_their_enclosing_titles() {
    let subject = (
        "subject.test.ts",
        "import { jsTarget } from './subject';
describe('group', () => {
    it('nested', () => jsTarget());
    it('sibling', () => {});
});
test('direct', () => jsTarget());
test('unrelated', () => { function unused() { jsTarget(); } });
test.each([1, 2])('case %d', (n) => { jsTarget(); });
test('wrapped', () => { expect(() => jsTarget()).toThrow(); });
describe('setup', () => {
    beforeEach(() => jsTarget());
    it('after setup', () => {});
});
",
    );
    let repo = Repo::new(&[("subject.ts", "export function jsTarget() {}\n"), subject]);
    assert_eq!(
        selected(&repo.tests(&["jsTarget"])),
        [
            "subject.test.ts:3 group > nested certain",
            "subject.test.ts:6 direct certain",
            "subject.test.ts:8 case %d certain",
            "subject.test.ts:9 wrapped guessed",
            "subject.test.ts:12 setup > after setup guessed",
        ]
    );
    repo.edit("subject.test.ts", "'sibling', () => {}", "'sibling', () => { 1; }");
    assert_eq!(selected(&repo.tests(&["diff"])), ["subject.test.ts:4 group > sibling certain"]);
}

#[test]
fn an_option_nobody_knows_is_a_usage_error() {
    let repo = Repo::new(&[("lib.rs", CHAIN)]);
    assert_eq!(repo.fox(&["tests", "--rnu"]).status.code(), Some(2));
    assert_eq!(repo.fox(&["tests", "changed", "--base", "HEAD"]).status.code(), Some(2));
    assert_eq!(repo.fox(&["tests", "diff", "--base", "nowhere"]).status.code(), Some(1));
}

/// The index proves a Go method call by the type its receiver was declared with; the proof ends
/// when `go.mod` no longer names the imported package.
#[test]
fn a_go_test_that_calls_a_method_through_a_typed_receiver_is_certain() {
    let repo = Repo::new(&[
        ("go.mod", "module example.com/shop\n\ngo 1.21\n"),
        ("cart/cart.go", "package cart\n\ntype Cart struct{}\n\nfunc (c *Cart) Total() int { return 1 }\n"),
        ("till/till.go", "package till\n\ntype Till struct{}\n\nfunc (t *Till) Total() int { return 2 }\n"),
        (
            "app/app_test.go",
            "package app\n\nimport (\n\t\"testing\"\n\n\t\"example.com/shop/cart\"\n)\n\nfunc TestTotal(t *testing.T) {\n\tvar c cart.Cart\n\tc.Total()\n}\n",
        ),
    ]);
    assert_eq!(selected(&repo.tests(&["Cart.Total"])), ["app/app_test.go:9 TestTotal certain"]);
    assert_eq!(selected(&repo.tests(&["Till.Total"])), Vec::<String>::new());
    repo.write("go.mod", "module example.com/other\n\ngo 1.21\n");
    assert!(!selected(&repo.tests(&["Cart.Total"])).iter().any(|row| row.ends_with(" certain")));
}

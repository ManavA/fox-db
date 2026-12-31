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

type Files<'a> = Vec<(&'a str, &'a str)>;

const DEMO: (&str, &str) = ("Cargo.toml", "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n");

/// Each test would not run the changed `math::add`, on this platform or on another.
#[test]
fn a_rust_test_is_certain_only_when_nothing_can_put_another_item_in_the_place_of_the_change() {
    let lib = ("src/lib.rs", "pub mod math;\npub mod imp;\n");
    let imp = ("src/imp.rs", "pub fn add() -> i32 { 1 }\n");
    let math = ("src/math.rs", "pub fn add() -> i32 { panic!() }\n");
    let it = "#[test]\nfn t() { assert_eq!(demo::math::add(), 1); }\n";
    let other = "#[allow(unused_imports)]\nuse demo::math::add;\nfn other() -> i32 { 1 }\nstruct Fns { add: fn() -> i32 }\n";
    let field = format!("{other}#[test]\nfn t() {{ let Fns {{ add }} = Fns {{ add: other }}; assert_eq!(add(), 1); }}\n");
    let field_if =
        format!("{other}#[test]\nfn t() {{ if let Some(Fns {{ add }}) = Some(Fns {{ add: other }}) {{ assert_eq!(add(), 1); }} }}\n");
    let cases: Vec<(&str, Files, &[&str])> = vec![
        ("control", vec![lib, imp, math, ("tests/it.rs", it)], &["tests/it.rs:2 t certain"]),
        (
            "an import and calls",
            vec![lib, imp, math, ("tests/it.rs", "use demo::{imp, math::add};\n#[test]\nfn t() { imp::add(); assert_eq!(add(), 1); }\n")],
            &["tests/it.rs:3 t certain"],
        ),
        ("a field pattern", vec![lib, imp, math, ("tests/it.rs", &field)], &["tests/it.rs:6 t guessed"]),
        ("a field pattern in if let", vec![lib, imp, math, ("tests/it.rs", &field_if)], &["tests/it.rs:6 t guessed"]),
        (
            "a binding with the name of the alias",
            vec![
                lib,
                imp,
                math,
                (
                    "tests/it.rs",
                    "use demo::math::add as plus;\nfn other() -> i32 { 1 }\n#[test]\nfn t() { if let Some(plus) = Some(other as fn() -> i32) { plus(); } }\n",
                ),
            ],
            &["tests/it.rs:4 t guessed"],
        ),
        (
            "a function under cfg",
            vec![
                lib,
                imp,
                ("src/math.rs", "#[cfg(windows)]\npub fn add() -> i32 { panic!() }\n#[cfg(not(windows))]\npub use crate::imp::add;\n"),
                ("tests/it.rs", it),
            ],
            &["tests/it.rs:2 t guessed"],
        ),
        (
            "an inline module instead of the file",
            vec![
                ("src/lib.rs", "#[cfg(windows)]\npub mod math;\n#[cfg(not(windows))]\npub mod math { pub fn add() -> i32 { 1 } }\n"),
                math,
                ("tests/it.rs", it),
            ],
            &["tests/it.rs:2 t guessed"],
        ),
        (
            "a module alias instead of the file",
            vec![
                (
                    "src/lib.rs",
                    "#[cfg(windows)]\npub mod math;\n#[cfg(not(windows))]\nmod imp;\n#[cfg(not(windows))]\npub use imp as math;\n",
                ),
                imp,
                math,
                ("tests/it.rs", it),
            ],
            &["tests/it.rs:2 t guessed"],
        ),
        (
            "another path for the module",
            vec![("src/lib.rs", "#[cfg_attr(unix, path = \"imp.rs\")]\npub mod math;\n"), imp, math, ("tests/it.rs", it)],
            &["tests/it.rs:2 t guessed"],
        ),
        (
            "two imports under cfg",
            vec![
                lib,
                imp,
                math,
                (
                    "tests/it.rs",
                    "#[cfg(not(windows))]\nuse demo::imp::add;\n#[cfg(windows)]\nuse demo::math::add;\n#[test]\nfn t() { assert_eq!(add(), 1); }\n",
                ),
            ],
            &["tests/it.rs:6 t guessed"],
        ),
        (
            "a glob in a nearer block",
            vec![
                lib,
                imp,
                math,
                (
                    "tests/it.rs",
                    "#[allow(unused_imports)]\nuse demo::math::add;\n#[test]\nfn t() { use demo::imp::*; assert_eq!(add(), 1); }\n",
                ),
            ],
            &[],
        ),
        ("a file no target compiles", vec![lib, imp, math, ("tests/data/it.rs", it)], &["tests/data/it.rs:2 t guessed"]),
        (
            "tokens of a macro",
            vec![lib, imp, math, ("tests/it.rs", "#[test]\nfn t() { let _ = stringify!(demo::math::add()); }\n")],
            &["tests/it.rs:2 t guessed"],
        ),
        (
            "a unit test under cfg, and tokens of a macro",
            vec![
                lib,
                imp,
                (
                    "src/math.rs",
                    "pub fn add() -> i32 { panic!() }\n#[cfg(test)]\nmod tests {\n    use super::add;\n    #[test]\n    fn plain() { add(); }\n    #[cfg(windows)]\n    #[test]\n    fn windows() { add(); }\n    #[test]\n    fn tokens() { stringify!(add()); }\n}\n",
                ),
            ],
            &["src/math.rs:6 tests::plain certain", "src/math.rs:9 tests::windows guessed", "src/math.rs:11 tests::tokens guessed"],
        ),
    ];
    let mut wrong = Vec::new();
    for (name, mut files, want) in cases {
        files.push(DEMO);
        let repo = Repo::new(&files);
        repo.edit("src/math.rs", "panic!()", "panic!(\"x\")");
        let got = selected(&repo.tests(&["diff"]));
        if got != want {
            wrong.push(format!("{name}: {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));

    // Neither a nested function nor a local crate name reaches the change.
    for (math, it) in [
        ("pub fn outer() -> i32 {\n    fn add() -> i32 { panic!() }\n    add()\n}\npub use crate::imp::add;\n", it),
        (math.1, "mod fake { pub mod math { pub fn add() -> i32 { 1 } } }\nuse fake as demo;\n#[test]\nfn t() { demo::math::add(); }\n"),
    ] {
        let repo = Repo::new(&[DEMO, lib, imp, ("src/math.rs", math), ("tests/it.rs", it)]);
        repo.edit("src/math.rs", "panic!()", "panic!(\"x\")");
        let got = selected(&repo.tests(&["diff"]));
        assert!(!got.iter().any(|t| t.ends_with("certain")), "{got:?}");
    }
}

#[test]
fn a_selection_is_not_complete_when_a_test_in_another_form_reaches_the_change() {
    let unit = "pub fn add() -> i32 { 1 }\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn unit() { super::add(); }\n";
    let with = |more: &str| format!("{unit}{more}}}\n");
    let go = ("a.go", "package a\n\nfunc add() int { return 1 }\n");
    let gomod = ("go.mod", "module a\n\ngo 1.21\n");
    let go_unit = ("a_test.go", "package a\n\nimport \"testing\"\n\nfunc TestUnit(t *testing.T) { add() }\n");
    let plain = with("");
    let quickcheck = with("    #[quickcheck]\n    fn prop(n: u8) -> bool { super::add() == 1 }\n");
    let web = with("    #[wasm_bindgen_test]\n    fn web() { super::add(); }\n");
    let attribute = with("    #[cfg_attr(unix, test)]\n    fn nix() { super::add(); }\n");
    let own_doc = format!("/// ```\n/// assert_eq!(demo::add(), 1);\n/// ```\n{plain}");
    let far_doc = format!("{plain}/// ```\n/// demo::add();\n/// ```\npub fn far() {{}}\n");
    let text_doc = format!("/// ```text\n/// add\n/// ```\n/// Calls add.\n{plain}");
    let cases: Vec<(&str, Files, bool)> = vec![
        ("control", vec![("src/lib.rs", &plain)], true),
        ("a doc comment without a doc test", vec![("src/lib.rs", &text_doc)], true),
        ("quickcheck", vec![("src/lib.rs", &quickcheck)], false),
        ("wasm_bindgen_test", vec![("src/lib.rs", &web)], false),
        ("cfg_attr test", vec![("src/lib.rs", &attribute)], false),
        ("its own doc test", vec![("src/lib.rs", &own_doc)], false),
        ("a doc test elsewhere", vec![("src/lib.rs", &far_doc)], false),
        ("go control", vec![gomod, go, go_unit], true),
        (
            "go fuzz target",
            vec![gomod, go, go_unit, ("b_test.go", "package a\n\nimport \"testing\"\n\nfunc FuzzAdd(f *testing.F) { add() }\n")],
            false,
        ),
        (
            "go example",
            vec![
                gomod,
                go,
                go_unit,
                ("b_test.go", "package a\n\nimport \"fmt\"\n\nfunc ExampleAdd() {\n\tfmt.Println(add())\n\t// Output: 1\n}\n"),
            ],
            false,
        ),
    ];
    let mut wrong = Vec::new();
    for (name, mut files, complete) in cases {
        files.push(DEMO);
        let repo = Repo::new(&files);
        if files.contains(&go) {
            repo.edit("a.go", "return 1", "return 2");
        } else {
            repo.edit("src/lib.rs", "{ 1 }", "{ 2 }");
        }
        let v = repo.tests(&["diff"]);
        let notes = v["coverage"]["notes"].as_array().unwrap().len();
        if v["coverage"]["complete"] != json!(complete) || (notes == 0) != complete || !selected(&v).iter().any(|t| t.ends_with("certain"))
        {
            wrong.push(format!("{name}: {:?} {}", selected(&v), v["coverage"]));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

fn order(v: &Value) -> Vec<String> {
    let row = |t: &Value| format!("{} {} {}", t["name"].as_str().unwrap(), t["certainty"].as_str().unwrap(), t["distance"]);
    v["tests"].as_array().unwrap().iter().map(row).collect()
}

#[test]
fn tests_come_nearest_first_with_the_calls_that_lead_to_the_change() {
    let code = "fn changed() -> i32 { 1 }
fn near() -> i32 { changed() }
fn far() -> i32 { near() }
#[test]
fn a_far() { assert_eq!(far(), 1); }
#[test]
fn b_near() { assert_eq!(near(), 1); }
#[test]
fn c_direct() { assert_eq!(changed(), 1); }
";
    let repo = Repo::new(&[("lib.rs", code)]);
    repo.edit("lib.rs", "{ 1 }", "{ 2 }");
    let v = repo.tests(&[]);
    assert_eq!(order(&v), ["c_direct certain 1", "b_near certain 2", "a_far certain 3"]);
    assert_eq!(
        v["tests"][1]["via"],
        json!([{"name": "near", "path": "lib.rs", "line": 7}, {"name": "changed", "path": "lib.rs", "line": 2}])
    );
    let text = String::from_utf8(repo.fox(&["tests"]).stdout).unwrap();
    assert!(text.contains("a_far  calls far > near > changed"), "{text}");
}

#[test]
fn a_selection_that_cannot_be_trusted_says_run_all_and_why() {
    let repo = Repo::new(&[("Cargo.toml", "[package]\nname = \"a\"\nversion = \"0.1.0\"\n"), ("src/lib.rs", CHAIN)]);
    repo.edit("src/lib.rs", "{ 1 }", "{ 2 }");
    assert_eq!(repo.tests(&[])["full_run"], json!({"needed": false, "why": []}));
    repo.edit("Cargo.toml", "0.1.0", "0.2.0");
    let v = repo.tests(&[]);
    assert_eq!(v["full_run"], json!({"needed": true, "why": ["Cargo.toml changed, and any test may depend on it"]}));
    let text = String::from_utf8(repo.fox(&["tests"]).stdout).unwrap();
    assert!(text.contains("run all: Cargo.toml changed"), "{text}");
}

#[test]
fn a_pytest_fixture_leads_to_the_tests_that_take_it() {
    let repo = Repo::new(&[
        ("app.py", "def make():\n    return 1\n"),
        (
            "tests/conftest.py",
            "import pytest\nfrom app import make\n\n@pytest.fixture\ndef thing():\n    return make()\n\n@pytest.fixture\ndef outer(thing):\n    return thing\n",
        ),
        (
            "tests/test_a.py",
            "def test_direct(thing):\n    assert thing\n\ndef test_outer(outer):\n    assert outer\n\ndef test_other():\n    pass\n",
        ),
        ("test_elsewhere.py", "def test_same_name(thing):\n    assert thing\n"),
    ]);
    repo.edit("app.py", "return 1", "return 2");
    assert_eq!(order(&repo.tests(&[])), ["test_direct guessed 2", "test_outer guessed 3"]);
}

#[test]
fn a_test_file_that_imports_changed_top_level_code_is_possible() {
    let repo = Repo::new(&[
        ("package.json", "{\"name\":\"web\",\"devDependencies\":{\"vitest\":\"1\"}}"),
        ("src/limits.ts", "export const LIMIT = 1;\n"),
        ("src/limits.test.ts", "import { LIMIT } from './limits';\nit('has a limit', () => { expect(LIMIT).toBe(1); });\n"),
        ("src/other.test.ts", "it('is something else', () => {});\n"),
    ]);
    repo.edit("src/limits.ts", "= 1", "= 2");
    let v = repo.tests(&[]);
    assert_eq!(order(&v), ["has a limit guessed 1"]);
    assert_eq!(v["tests"][0]["via"][0]["name"], "src/limits.ts");
}

#[test]
fn swift_and_gradle_tests_get_a_command() {
    let repo = Repo::new(&[
        ("Package.swift", "// swift-tools-version:5.9\n"),
        ("Sources/App/Sum.swift", "func addUp(_ a: Int) -> Int {\n    return a\n}\n"),
        (
            "Tests/AppTests/SumTests.swift",
            "import XCTest\n\nfinal class SumTests: XCTestCase {\n    func testSum() {\n        XCTAssertEqual(addUp(1), 1)\n    }\n    func helper() {}\n}\n",
        ),
        ("settings.gradle.kts", ""),
        ("core/build.gradle.kts", "plugins { kotlin(\"jvm\") }\n"),
        ("core/src/main/kotlin/a/Total.kt", "package a\n\nclass Total {\n    fun totalOf(x: Int): Int {\n        return x\n    }\n}\n"),
        (
            "core/src/test/kotlin/a/TotalTest.kt",
            "package a\n\nclass TotalTest {\n    @Test\n    fun totals() {\n        assertEquals(1, Total().totalOf(1))\n    }\n}\n",
        ),
    ]);
    let swift = repo.tests(&["addUp"]);
    assert_eq!(swift["tests"][0]["name"], "SumTests/testSum");
    assert_eq!(swift["commands"][0]["argv"], json!(["swift", "test", "--filter", "[.](SumTests/testSum)([(].*)?$"]));
    let gradle = repo.tests(&["totalOf"]);
    assert_eq!(gradle["tests"][0]["name"], "TotalTest.totals");
    assert_eq!(gradle["commands"][0]["argv"], json!(["gradle", ":core:test", "--tests", "a.TotalTest.totals"]));
}

#[test]
fn vite_plus_runs_vitest_with_the_settings_of_the_project() {
    let repo = Repo::new(&[
        ("pnpm-lock.yaml", ""),
        ("web/package.json", "{\"name\":\"web\",\"scripts\":{\"test\":\"vp test run --config ../vite.config.ts\"}}"),
        ("web/a.ts", "export function add() { return 1; }\n"),
        ("web/a.test.ts", "import { add } from './a';\nit.effect('adds', () => { add(); });\n"),
    ]);
    let v = repo.tests(&["add"]);
    let argv: Vec<&str> = v["commands"][0]["argv"].as_array().unwrap().iter().map(|a| a.as_str().unwrap()).collect();
    assert_eq!(argv, ["pnpm", "exec", "vp", "test", "run", "--config=../vite.config.ts", "a.test.ts", "-t", "^\\s*(adds)$"]);
}

fn depends(v: &Value, path: &str) -> (Vec<String>, bool) {
    let d = &v["depends"];
    let row = d["tests"].as_array().unwrap().iter().find(|t| t["path"] == path).unwrap();
    let on = row["on"].as_array().unwrap().iter().map(|i| d["files"][i.as_u64().unwrap() as usize].as_str().unwrap().to_string()).collect();
    (on, row["complete"].as_bool().unwrap())
}

#[test]
fn a_test_file_names_the_files_it_depends_on() {
    let repo = Repo::new(&[
        ("package.json", "{\"name\":\"root\",\"devDependencies\":{\"vitest\":\"1\"}}"),
        ("packages/lib/package.json", "{\"name\":\"@x/lib\",\"exports\":{\"./sum\":\"./src/sum.ts\"}}"),
        ("packages/lib/src/sum.ts", "import { one } from './one.js';\nexport function sum() { return one(); }\n"),
        ("packages/lib/src/one.ts", "export function one() { return 1; }\n"),
        ("packages/lib/src/unused.ts", "export const a = 1;\n"),
        ("app/a.ts", "import { sum } from '@x/lib/sum';\nexport function add() { return sum(); }\n"),
        ("app/a.test.ts", "import { add } from './a';\nit('adds', () => { add(); });\n"),
        ("app/b.test.ts", "import { add } from './a';\nit('reads', () => { add(); readFileSync('x'); });\n"),
    ]);
    let v = repo.tests(&["add", "--depends"]);
    let (on, complete) = depends(&v, "app/a.test.ts");
    assert_eq!(
        on,
        ["app/a.test.ts", "app/a.ts", "package.json", "packages/lib/package.json", "packages/lib/src/one.ts", "packages/lib/src/sum.ts"]
    );
    assert!(complete);
    assert!(!depends(&v, "app/b.test.ts").1);
    assert_eq!(repo.tests(&["add"]).get("depends"), None);
}

#[test]
fn python_and_go_test_files_name_their_modules_and_packages() {
    let repo = Repo::new(&[
        ("pytest.ini", "[pytest]\n"),
        ("src/app/__init__.py", ""),
        ("src/app/sums.py", "from . import ones\n\ndef add_all():\n    return ones.ONE\n"),
        ("src/app/ones.py", "ONE = 1\n"),
        ("src/app/unused.py", ""),
        ("tests/conftest.py", ""),
        ("tests/test_sums.py", "from app.sums import (\n    add_all,\n)\n\ndef test_all():\n    add_all()\n"),
        ("go.mod", "module example.com/shop\n"),
        ("till/till.go", "package till\n\nimport \"example.com/shop/price\"\n\nfunc Total() int { return price.One() }\n"),
        ("till/till_test.go", "package till\n\nimport \"testing\"\n\nfunc TestTotal(t *testing.T) { Total() }\n"),
        ("price/price.go", "package price\n\nfunc One() int { return 1 }\n"),
        ("price/price_test.go", "package price\n"),
        ("other/other.go", "package other\n"),
    ]);
    let (python, complete) = depends(&repo.tests(&["add_all", "--depends"]), "tests/test_sums.py");
    assert_eq!(
        python,
        ["go.mod", "pytest.ini", "src/app/__init__.py", "src/app/ones.py", "src/app/sums.py", "tests/conftest.py", "tests/test_sums.py"]
    );
    assert!(complete);
    let (go, complete) = depends(&repo.tests(&["Total", "--depends"]), "till/till_test.go");
    assert_eq!(go, ["go.mod", "price/price.go", "pytest.ini", "till/till.go", "till/till_test.go"].map(String::from).to_vec());
    assert!(complete);
}

#[test]
fn a_test_file_that_usually_changes_with_the_code_comes_after_the_direct_tests() {
    let repo = Repo::new(&[
        (
            "lib.rs",
            "fn changed() -> i32 { 1 }\nfn near() -> i32 { changed() }\n#[test]\nfn direct() { changed(); }\n#[test]\nfn far() { near(); }\n",
        ),
        ("tests/end_to_end.rs", "#[test]\nfn starts_the_program() { assert!(true); }\n"),
    ]);
    for i in 2..6 {
        repo.edit("lib.rs", &format!("{{ {} }}", i - 1), &format!("{{ {i} }}"));
        repo.edit("tests/end_to_end.rs", "true", if i == 5 { "true" } else { "1 == 1 || true" });
        repo.commit();
    }
    repo.edit("lib.rs", "{ 5 }", "{ 6 }");
    let v = repo.tests(&[]);
    assert_eq!(order(&v), ["direct certain 1", "starts_the_program guessed null", "far certain 2"]);
    assert_eq!(v["tests"][1]["history"], json!({"path": "lib.rs", "together": 4, "of": 5}));
    let text = String::from_utf8(repo.fox(&["tests"]).stdout).unwrap();
    assert!(text.contains("starts_the_program  its file changed with lib.rs in 4 of 5 commits"), "{text}");
}

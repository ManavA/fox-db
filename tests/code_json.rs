use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;

struct Fixture {
    repo: tempfile::TempDir,
    home: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let f = Self { repo: tempfile::tempdir().unwrap(), home: tempfile::tempdir().unwrap() };
        assert!(Command::new("git").args(["init", "-q"]).current_dir(f.repo.path()).status().unwrap().success());
        f.write("lib.py", "def target():\n    pass\n\ndef first():\n    target()\n\ndef second():\n    target()\n\ndef outer():\n    first()\n\ndef shared():\n    pass\n");
        f.write("other.py", "def shared():\n    pass\n");
        f.write("app/ui/theme/Palette.kt", "package app.ui.theme\nclass Palette {\n    fun tintFor(x: Int): Int = x\n}\n");
        f.write("app/feature/Screen.kt", "package app.feature\nclass Screen {\n    fun draw() = theme.current.colors.tintFor(1)\n}\n");
        f.fox(&["index", "."]);
        f
    }

    fn write(&self, path: impl AsRef<Path>, content: &str) {
        let path = self.repo.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn fox(&self, args: &[&str]) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_fox"))
            .args(args)
            .current_dir(self.repo.path())
            .env("FOXDB_HOME", self.home.path())
            .env("FOXDB_CLAUDE_PROJECTS", self.home.path().join("none"))
            .env("FOXDB_NO_DAEMON", "1")
            .env("FOXDB_NO_REFRESH", "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap()
    }

    fn graph(&self, target: &str, rel: &str, extra: &[&str]) -> Value {
        self.graph_with_stale(target, rel, extra, false)
    }

    fn graph_with_stale(&self, target: &str, rel: &str, extra: &[&str], stale: bool) -> Value {
        let mut args = vec!["code", target, "--rel", rel, "--json"];
        args.extend_from_slice(extra);
        let stdout = self.fox(&args);
        let graph: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"));
        assert_eq!(graph["version"], 1);
        assert_eq!(graph["target"], target);
        assert_eq!(graph["rel"], rel);
        assert!(graph["coverage"]["complete"].is_boolean());
        assert!(graph["coverage"]["notes"].is_array());
        assert_eq!(graph["stale"], stale, "{graph}");
        graph
    }
}

#[test]
fn callers_include_sites_and_source() {
    let graph = Fixture::new().graph("target", "callers", &[]);
    assert_eq!(graph["matches"][0]["name"], "target");
    assert_eq!(graph["matches"][0]["path"], "lib.py");
    assert_eq!(graph["matches"][0]["line"], 1);
    assert!(graph["matches"][0]["handle"].is_string());
    assert_eq!(graph["ambiguous"], false);
    let edges = graph["edges"].as_array().unwrap();
    assert_eq!(edges.len(), 2);
    for (edge, (name, line)) in edges.iter().zip([("first", 5), ("second", 8)]) {
        assert_eq!(edge["name"], name);
        assert_eq!(edge["path"], "lib.py");
        assert_eq!(edge["line"], line);
        assert!(edge["handle"].is_string());
        assert_eq!(edge["code"].as_str().unwrap().trim(), "target()");
        assert_eq!(edge["certainty"], "certain");
        assert!(edge["resolver"].is_string());
        assert_eq!(edge["depth"], 1);
    }
    assert_eq!(graph["next_cursor"], Value::Null);
}

#[test]
fn impact_includes_transitive_dependents() {
    let graph = Fixture::new().graph("target", "impact", &["--depth", "2"]);
    let edges = graph["edges"].as_array().unwrap();
    assert_eq!(edges.len(), 3);
    assert_eq!(edges[2]["name"], "outer");
    assert_eq!(edges[2]["line"], 10);
    assert_eq!(edges[2]["depth"], 2);
    assert_eq!(edges[2]["certainty"], "certain");
}

#[test]
fn missing_target_has_no_matches_or_edges() {
    let graph = Fixture::new().graph("missing_function", "callers", &[]);
    assert_eq!(graph["matches"], json!([]));
    assert_eq!(graph["edges"], json!([]));
    assert_eq!(graph["ambiguous"], false);
    assert_eq!(graph["coverage"]["complete"], false);
    assert_eq!(graph["next_cursor"], Value::Null);
}

#[test]
fn ambiguous_name_lists_both_matches() {
    let graph = Fixture::new().graph("shared", "callers", &[]);
    assert_eq!(graph["ambiguous"], true);
    let matches = graph["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 2);
    assert!(matches.iter().all(|m| m["name"] == "shared"));
    assert_ne!(matches[0]["handle"], matches[1]["handle"]);
}

#[test]
fn cursor_resumes_at_the_next_edge() {
    let f = Fixture::new();
    let all = f.graph("target", "callers", &[]);
    let first = f.graph("target", "callers", &["--budget", "45"]);
    let cursor = first["next_cursor"].as_u64().unwrap();
    assert_eq!(first["edges"].as_array().unwrap(), &all["edges"].as_array().unwrap()[..1]);
    let last = f.graph("target", "callers", &["--budget", "45", "--cursor", &cursor.to_string()]);
    assert_eq!(last["edges"].as_array().unwrap(), &all["edges"].as_array().unwrap()[1..]);
    assert_eq!(last["next_cursor"], Value::Null);
}

#[test]
fn name_guesses_keep_the_text_renderers_certainty() {
    let f = Fixture::new();
    for rel in ["callers", "impact"] {
        let text = f.fox(&["code", "tintFor", "--rel", rel]);
        assert!(text.contains("Screen.draw") && text.contains("guess by name"), "{text}");
        let graph = f.graph("tintFor", rel, &[]);
        assert_eq!(graph["edges"][0]["name"], "Screen.draw");
        assert_eq!(graph["edges"][0]["certainty"], "guessed");
        assert_eq!(graph["coverage"]["complete"], false);
    }
}

#[test]
fn impact_includes_all_top_level_use_lines() {
    let f = Fixture::new();
    f.write("entry.py", "from lib import target\ntarget()\ntarget()\n");
    f.fox(&["index", "."]);
    let graph = f.graph("target", "impact", &[]);
    let lines: Vec<_> = graph["edges"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|edge| edge["path"] == "entry.py" && edge["handle"].is_null())
        .map(|edge| edge["line"].as_i64().unwrap())
        .collect();
    assert_eq!(lines, [2, 3]);
}

#[test]
fn incomplete_python_coverage_keeps_proven_callers() {
    let f = Fixture::new();
    f.write("alias.py", "from lib import target\nalias = target\n");
    f.fox(&["index", "."]);
    let text = f.fox(&["code", "target", "--rel", "callers"]);
    assert!(text.contains("2 call sites in 1 files, likely"), "{text}");
    let graph = f.graph("target", "callers", &[]);
    assert_eq!(graph["coverage"]["complete"], false);
    let edges = graph["edges"].as_array().unwrap();
    assert_eq!(edges.len(), 2);
    assert!(edges.iter().all(|edge| edge["certainty"] == "certain"));
}

#[test]
fn impact_distinguishes_proven_and_guessed_top_level_lines() {
    let f = Fixture::new();
    f.write("mixed.py", "def mixed_target(): pass\nmixed_target()\nunknown.mixed_target()\n");
    f.fox(&["index", "."]);
    let graph = f.graph("mixed_target", "impact", &[]);
    let edges = graph["edges"].as_array().unwrap();
    assert_eq!(edges.len(), 2, "{graph}");
    for (edge, (line, certainty)) in edges.iter().zip([(2, "certain"), (3, "guessed")]) {
        assert_eq!(edge["line"], line, "{graph}");
        assert_eq!(edge["certainty"], certainty, "{graph}");
    }
    let text = f.fox(&["code", "mixed_target", "--rel", "impact"]);
    assert!(text.contains(":3 (top) guess"), "{text}");
}

fn stale_python_impact(changed: &str) {
    let f = Fixture::new();
    f.write("target.py", "def leaf(): pass\n");
    f.write("middle.py", "from target import leaf\ndef middle():\n    leaf()\n");
    f.write("outer.py", "from middle import middle\ndef outer():\n    middle()\n");
    f.fox(&["index", "."]);
    let clean = f.graph("leaf", "impact", &["--depth", "2"]);
    let edges = clean["edges"].as_array().unwrap();
    assert_eq!(edges.len(), 2, "{clean}");
    assert!(edges.iter().all(|e| e["certainty"] == "certain"), "{clean}");

    if changed == "middle" {
        f.write("middle.py", "from target import leaf\ndef middle():\n    return 123\n");
    } else {
        f.write("outer.py", "from middle import middle\ndef outer():\n    return 123\n");
    }
    let graph = f.graph_with_stale("leaf", "impact", &["--depth", "2"], true);
    let edges = graph["edges"].as_array().unwrap();
    assert_eq!(edges.len(), 2, "{graph}");
    assert_eq!(edges[0]["name"], "middle");
    if changed == "middle" {
        assert_eq!(edges[0]["certainty"], "guessed", "{graph}");
    }
    assert_eq!(edges[1]["name"], "outer");
    assert_eq!(edges[1]["depth"], 2);
    assert_eq!(edges[1]["certainty"], "guessed", "{graph}");
    let text = f.fox(&["code", "leaf", "--rel", "impact", "--depth", "2"]);
    assert!(text.contains("stale") && text.lines().any(|l| l.contains(" outer ") && l.contains("guess")), "{text}");
}

#[test]
fn impact_downgrades_dependents_through_a_stale_middle() {
    stale_python_impact("middle");
}

#[test]
fn impact_warns_when_only_a_depth_two_file_is_stale() {
    stale_python_impact("outer");
}

#[test]
fn python_sibling_bytecode_keeps_the_source_import_certain() {
    let f = Fixture::new();
    f.write("app.py", "from lib import target\ndef caller():\n    target()\n");
    f.fox(&["index", "."]);
    f.write("lib.pyc", "");

    let check = |certainty| {
        for rel in ["callers", "impact"] {
            let graph = f.graph("target", rel, &[]);
            let edge = graph["edges"].as_array().unwrap().iter().find(|edge| edge["name"] == "caller").unwrap();
            assert_eq!(edge["certainty"], certainty, "{graph}");
            let out = f.fox(&["code", "target", "--rel", rel]);
            assert!(out.lines().any(|line| line.contains(" caller ") && line.contains("guess") == (certainty == "guessed")), "{out}");
        }
    };

    check("certain");
    f.write("lib/__init__.pyc", "");
    check("guessed");
}

#[test]
fn ignored_python_package_can_shadow_an_indexed_module() {
    let f = Fixture::new();
    f.write(".gitignore", "pkg/\n");
    f.write("pkg.py", "def leaf(): pass\n");
    f.write("app.py", "from pkg import leaf\ndef caller():\n leaf()\n");
    f.write("outer.py", "from app import caller\ndef outer():\n caller()\n");
    f.fox(&["index", "."]);

    let check = |certainty| {
        for (rel, names) in [("callers", &["caller"][..]), ("impact", &["caller", "outer"][..])] {
            let graph = f.graph("leaf", rel, &["--depth", "2"]);
            let edges = graph["edges"].as_array().unwrap();
            let out = f.fox(&["code", "leaf", "--rel", rel, "--depth", "2"]);
            assert_eq!(edges.len(), names.len(), "{graph}");
            for (i, (edge, name)) in edges.iter().zip(names).enumerate() {
                assert_eq!(edge["name"], *name, "{graph}");
                assert_eq!(edge["depth"], i + 1, "{graph}");
                assert_eq!(edge["certainty"], certainty, "{graph}");
                assert!(
                    out.lines().any(|line| { line.contains(&format!(" {name} ")) && line.contains("guess") == (certainty == "guessed") }),
                    "{out}"
                );
            }
        }
    };

    check("certain");
    f.write("pkg/__init__.py", "def leaf(): return 'package'\n");
    check("guessed");
    f.fox(&["index", "."]);
    check("guessed");
    std::fs::remove_dir_all(f.repo.path().join("pkg")).unwrap();
    check("certain");
    f.write("pkg.so", "");
    check("guessed");
}

#[test]
fn impact_follows_a_longer_certain_path_past_a_guessed_shortcut() {
    let f = Fixture::new();
    f.write("flow.py", "def leaf(): pass\ndef bridge():\n leaf()\ndef dep():\n unknown.leaf()\n bridge()\ndef outer():\n dep()\n");
    f.write("entry.py", "from flow import dep\nunknown.leaf(); dep()\n");
    f.fox(&["index", "."]);
    let graph = f.graph("leaf", "impact", &["--depth", "3"]);
    let edges = graph["edges"].as_array().unwrap();
    for name in ["outer", "(top)"] {
        let mut matches = edges.iter().filter(|edge| edge["name"] == name && (name != "(top)" || edge["path"] == "entry.py"));
        let edge = matches.next().unwrap_or_else(|| panic!("{graph}"));
        assert!(matches.next().is_none(), "{graph}");
        assert_eq!(edge["depth"], 3, "{graph}");
        assert_eq!(edge["certainty"], "certain", "{graph}");
    }
    let out = f.fox(&["code", "leaf", "--rel", "impact", "--depth", "3"]);
    let (_, third) = out.split_once("\nd3\n").unwrap_or(("", ""));
    for name in ["outer", "(top)"] {
        assert!(third.lines().any(|row| row.split_whitespace().nth(1) == Some(name) && !row.contains(" guess")), "{out}");
    }
}

fn stale_scip_edge(rel: &str) {
    let f = Fixture::new();
    let go = include_str!("fixtures/scip/shapes.go");
    f.write("go.mod", "module example.com/shapes\n\ngo 1.21\n");
    f.write("shapes.go", go);
    f.fox(&["index", "."]);
    std::fs::write(f.repo.path().join("shapes.scip"), include_bytes!("fixtures/scip/shapes-scip-go-0.2.9.scip")).unwrap();
    f.fox(&["scip", "import", "shapes.scip", "--trust-mtime"]);
    let fresh = f.graph("Total", rel, &[]);
    let edge = &fresh["edges"][0];
    assert_eq!(edge["name"], "useTotal", "{fresh}");
    assert_eq!(edge["certainty"], "certain");
    f.write("shapes.go", &go.replace("return Total([]Shape{Square{Side: 2}})", "return 123"));
    let graph = f.graph_with_stale("Total", rel, &[], true);
    let edge = &graph["edges"][0];
    assert_eq!(edge["name"], "useTotal", "{graph}");
    assert_eq!(edge["certainty"], "guessed", "{graph}");
    assert_eq!(edge["resolver"], "scip", "{graph}");
    assert_eq!(fresh["edges"][0]["resolver"], "scip", "{fresh}");
    let text = f.fox(&["code", "Total", "--rel", rel]);
    assert!(text.contains("stale") && text.lines().any(|l| l.contains("useTotal ") && l.contains("guess")), "{text}");
}

#[test]
fn callers_downgrades_stale_scip_evidence() {
    stale_scip_edge("callers");
}

#[test]
fn impact_downgrades_stale_scip_evidence() {
    stale_scip_edge("impact");
}

#[test]
fn callers_distinguishes_proven_and_guessed_lines_in_one_caller() {
    let f = Fixture::new();
    f.write("mixed.py", "def mixed_target(): pass\ndef mixed_caller():\n    mixed_target()\n    unknown.mixed_target()\n");
    f.fox(&["index", "."]);
    let graph = f.graph("mixed_target", "callers", &[]);
    let edges = graph["edges"].as_array().unwrap();
    assert_eq!(edges.len(), 2, "{graph}");
    for (edge, (line, certainty)) in edges.iter().zip([(3, "certain"), (4, "guessed")]) {
        assert_eq!(edge["line"], line, "{graph}");
        assert_eq!(edge["certainty"], certainty, "{graph}");
    }
    let text = f.fox(&["code", "mixed_target", "--rel", "callers"]);
    assert!(text.lines().any(|l| l.contains(":4 mixed_caller") && l.contains("guess")), "{text}");
}

#[test]
fn callers_keeps_the_proof_when_a_line_also_has_a_guess() {
    let f = Fixture::new();
    f.write("mixed.py", "def mixed_target(): pass\nmixed_target(); unknown.mixed_target()\n");
    f.fox(&["index", "."]);
    let graph = f.graph("mixed_target", "callers", &[]);
    let edges = graph["edges"].as_array().unwrap();
    assert_eq!(edges.len(), 1, "{graph}");
    assert_eq!(edges[0]["line"], 2, "{graph}");
    assert_eq!(edges[0]["certainty"], "certain", "{graph}");
}

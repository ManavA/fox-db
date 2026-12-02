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
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap()
    }

    fn graph(&self, target: &str, rel: &str, extra: &[&str]) -> Value {
        let mut args = vec!["code", target, "--rel", rel, "--json"];
        args.extend_from_slice(extra);
        let stdout = self.fox(&args);
        let graph: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"));
        assert_eq!(graph["version"], 1);
        assert_eq!(graph["target"], target);
        assert_eq!(graph["rel"], rel);
        assert!(graph["coverage"]["complete"].is_boolean());
        assert!(graph["coverage"]["notes"].is_array());
        assert_eq!(graph["stale"], false);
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
fn likely_python_callers_are_not_certain() {
    let f = Fixture::new();
    f.write("alias.py", "from lib import target\nalias = target\n");
    f.fox(&["index", "."]);
    let text = f.fox(&["code", "target", "--rel", "callers"]);
    assert!(text.contains("2 call sites in 1 files, likely"), "{text}");
    let graph = f.graph("target", "callers", &[]);
    assert_eq!(graph["coverage"]["complete"], false);
    let edges = graph["edges"].as_array().unwrap();
    assert_eq!(edges.len(), 2);
    assert!(edges.iter().all(|edge| edge["certainty"] == "guessed"));
}

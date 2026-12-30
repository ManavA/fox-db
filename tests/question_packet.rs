//! `fox packet "<question>"` and `fox_graph rel=packet`: callers and 2-hop impact of the symbols a
//! question names, computed up front, certain rows apart from guesses, trimmed to a budget.

use foxdb::{db, inventory, mcp, project, qpacket, tsindex};
use std::sync::Mutex;

static SERIAL: Mutex<()> = Mutex::new(());

fn inline_project(files: &[(&str, &str)]) -> (tempfile::TempDir, tempfile::TempDir, project::Project) {
    let home = tempfile::tempdir().unwrap();
    // SAFETY: every test in this file holds SERIAL.
    unsafe { std::env::set_var("FOXDB_HOME", home.path()) };
    let repo = tempfile::tempdir().unwrap();
    for (path, text) in files {
        let f = repo.path().join(path);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, text).unwrap();
    }
    let mut c = db::open_rw().unwrap();
    let p = project::ensure(&c, &project::locate(repo.path())).unwrap();
    inventory::index_project(&mut c, &p).unwrap();
    tsindex::index_project(&mut c, &p).unwrap();
    (home, repo, p)
}

fn packet(p: &project::Project, q: &str, budget: usize) -> String {
    qpacket::run(&db::open_ro().unwrap(), p, q, budget).unwrap()
}

const CHAIN: &[(&str, &str)] = &[
    ("lib/core.c", "int leaf(int x) { return x + 1; }\nint mid(int x) { return leaf(x); }\nint top_fn(void) { return mid(1); }\n"),
    ("app/main.c", "int leaf(int x);\nint main(void) { return leaf(2); }\n"),
    (
        "app/more.c",
        "int first_far_caller(void) { return mid(2); }\nint second_far_caller(void) { return mid(3); }\nint third_far_caller(void) { return mid(4); }\n",
    ),
];

#[test]
fn packet_lists_definition_callers_and_two_hop_impact() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_h, _r, p) = inline_project(CHAIN);
    let out = packet(&p, "List every function that calls `leaf`. Do not edit files.", 2000);
    assert!(out.contains("lib/core.c:1 | int leaf(int x)"), "{out}");
    assert!(out.contains("callers of ~c:") && out.contains(" mid c:") && out.contains(" main c:"), "{out}");
    assert!(out.contains("2 call sites in 2 files"), "{out}");
    let d2 = out.find("\nd2\n").unwrap_or_else(|| panic!("{out}"));
    assert!(out[d2..].contains("top_fn"), "{out}");
    // Impact d1 is the two callers again: counted, not repeated.
    assert!(out.contains("(2 more d1 dependents are the callers listed above, not repeated)"), "{out}");
    assert_eq!(out.matches(" mid c:").count(), 1, "{out}");
    // The accounting line keeps its verdict wording.
    assert!(out.contains("all accounted for in indexed"), "{out}");
    assert_eq!(out, packet(&p, "List every function that calls `leaf`. Do not edit files.", 2000), "deterministic");
}

#[test]
fn unindexed_names_are_left_out() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_h, _r, p) = inline_project(CHAIN);
    let out = packet(&p, "Who calls mid_level and `leaf` on x86_64?", 2000);
    assert!(out.contains("callers of ~c:"), "{out}");
    assert!(!out.contains("x86_64") || out.contains("not indexed: x86_64"), "{out}");
    assert!(!out.contains("of `x86_64`"), "{out}");
}

#[test]
fn path_hint_picks_the_definition() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_h, _r, p) = inline_project(&[
        ("fs/exec.c", "static int helper(void) { return 0; }\nint do_exec(void) { return helper(); }\n"),
        ("drivers/tty/tty.c", "static int helper(void) { return 2; }\nint tty_open(void) { return helper(); }\n"),
    ]);
    let out = packet(&p, "List every caller of `helper` (defined at drivers/tty/tty.c:1).", 2000);
    assert!(out.contains("drivers/tty/tty.c:1 | static int helper"), "{out}");
    assert!(out.contains("drivers/tty/tty.c:2 tty_open c:") && !out.contains("fs/exec.c:2 do_exec c:"), "{out}");
}

#[test]
fn guess_rows_sit_apart_from_certain_rows() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_h, _r, p) = inline_project(&[
        ("kernel/sched/core.c", "int wake_task(int p) { return 1; }\nstatic int pick(void) { return wake_task(0); }\n"),
        ("kernel/kthread.c", "int kthread_start(void) { return wake_task(0); }\n"),
        ("fs/exec.c", "int do_exec(void) { return wake_task(0); }\n"),
        // A second definition of the name: what the calls elsewhere reach is a guess.
        ("lib/fake.c", "static int wake_task(int p) { return 2; }\n"),
    ]);
    let out = packet(&p, "Who calls `wake_task` (defined at kernel/sched/core.c:1)?", 2000);
    let split = out.find("guesses by name").unwrap_or_else(|| panic!("{out}"));
    let (certain, guesses) = out.split_at(split);
    assert!(!certain.lines().any(|l| l.starts_with("  :") && l.contains(" guess by name")), "{out}");
    assert!(certain.contains(" pick c:"), "{out}");
    assert!(guesses.contains("kernel/kthread.c:1 kthread_start") && guesses.contains("fs/exec.c:1 do_exec"), "{out}");
    assert!(guesses.contains("guess by name"), "{out}");
    assert!(!certain.contains(" exec.c (1)") && !certain.contains("\nd2\n"), "{out}");
    assert!(out.contains("may be incomplete"), "{out}");
}

#[test]
fn budget_drops_the_deepest_rows_first() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_h, _r, p) = inline_project(CHAIN);
    let q = "List every function that calls `leaf`.";
    let full = packet(&p, q, 2000);
    let budget = full.len() / 4 - 10;
    let out = packet(&p, q, budget);
    assert!(out.len() <= budget * 4, "{} > {}\n{out}", out.len(), budget * 4);
    assert!(!out.contains("third_far_caller") && out.contains(" mid c:") && out.contains(" main c:"), "{out}");
    assert!(out.contains("left out to fit the budget") && !out.contains("[packet cut"), "{out}");
}

#[test]
fn no_symbol_falls_back_to_find() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_h, _r, p) = inline_project(CHAIN);
    let out = packet(&p, "where is the core library code", 800);
    assert!(out.starts_with("no name in the question resolves"), "{out}");
    assert!(out.contains("core.c"), "{out}");
}

#[test]
fn cli_and_mcp_serve_the_packet() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (h, r, p) = inline_project(CHAIN);
    let q = "List every function that calls `leaf`.";
    let want = packet(&p, q, 800);
    let run = |dir: &std::path::Path, extra: &[&str]| {
        let o = std::process::Command::new(env!("CARGO_BIN_EXE_fox"))
            .arg("packet")
            .arg(q)
            .args(extra)
            .current_dir(dir)
            .env("FOXDB_HOME", h.path())
            .env("FOXDB_NO_DAEMON", "1")
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap()
    };
    assert_eq!(run(r.path(), &["--budget", "800"]).trim_end(), want.trim_end());
    let elsewhere = tempfile::tempdir().unwrap();
    assert_eq!(run(elsewhere.path(), &["--project", &p.name, "--budget", "800"]).trim_end(), want.trim_end());

    let rels = mcp::tools()[1]["inputSchema"]["properties"]["rel"]["enum"].clone();
    assert!(rels.as_array().unwrap().iter().any(|v| v == "packet"), "{rels}");
    let here = std::env::current_dir().unwrap();
    std::env::set_current_dir(r.path()).unwrap();
    let got = mcp::call_tool("fox_graph", &serde_json::json!({"rel": "packet", "target": q, "budget": 800}));
    std::env::set_current_dir(here).unwrap();
    assert_eq!(got.unwrap().trim_end(), want.trim_end());
}

#[test]
fn unknown_qualifier_does_not_authorize_a_bare_name_match() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, _repo, p) = inline_project(CHAIN);
    let out = packet(&p, "Who calls `Nonexistent.leaf`?", 800);
    assert!(!out.contains("== Nonexistent.leaf"), "{out}");
}

#[test]
fn missing_names_fit_the_packet_budget() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, _repo, p) = inline_project(CHAIN);
    let q = (0..100).map(|i| format!("`not_indexed_{i}` ")).collect::<String>();
    let out = packet(&p, &q, 100);
    assert!(out.len() <= 400, "{} bytes", out.len());
}

#[test]
fn equally_plausible_definitions_are_not_presented_as_a_single_proven_target() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, _repo, p) = inline_project(&[
        ("a.c", "static int helper(void) { return 1; }\nint a(void) { return helper(); }\n"),
        ("b.c", "static int helper(void) { return 2; }\nint b(void) { return helper(); }\n"),
    ]);
    let out = packet(&p, "Who calls `helper`?", 800);
    let shows_both = ["a.c:1", "b.c:1"].iter().all(|&location| out.lines().any(|line| line.starts_with("def ") && line.contains(location)));
    assert!(shows_both || out.contains("ambiguous"), "{out}");
    assert!(!out.contains("== helper"), "{out}");
    let out = packet(&p, "Who calls `helper` (at a.c:1 and b.c:1)?", 800);
    assert!(out.contains("ambiguous: helper") && !out.contains("== helper"), "{out}");
}

#[test]
fn tiny_budgets_bound_regular_and_fallback_packets() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, _repo, p) = inline_project(CHAIN);
    for q in ["Who calls `leaf`?", "Who calls `nonexistent`?"] {
        for budget in [0, 1, 20] {
            let out = packet(&p, q, budget);
            assert!(out.len() <= 4 * budget, "{out}");
        }
    }
}

#[test]
fn mixed_indexes_resolve_only_a_unique_definition() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo, p) = inline_project(CHAIN);
    std::fs::write(repo.path().join("App.swift"), "func leaf() {}\n").unwrap();
    db::open_rw()
        .unwrap()
        .execute(
            r#"INSERT INTO node(project_id, kind, key, name, sig, lang, tier, source, path, line, meta, updated_at)
         VALUES (?1, 'symbol', 'swift-leaf', 'leaf', 'leaf()', 'swift', 3, 'indexstore', 'App.swift', 1,
         '{"k":"func","parent":"A","mod":"App"}', 0)"#,
            [p.id],
        )
        .unwrap();
    let out = packet(&p, "Who calls `leaf`?", 800);
    assert!(out.contains("ambiguous: leaf") && !out.contains("== leaf"), "{out}");
    let out = packet(&p, "Who calls `leaf` at lib/core.c:1?", 800);
    assert!(out.contains("def ~c:") && out.contains("lib/core.c:1"), "{out}");
    let out = packet(&p, "Who calls `Fake.A.leaf`?", 800);
    assert!(out.contains("not indexed: Fake.A.leaf") && !out.contains("== Fake.A.leaf"), "{out}");
    let out = packet(&p, "Who calls `App.A.leaf`?", 800);
    assert!(out.contains("def s:") && out.contains("App.swift:1"), "{out}");
}

#[test]
fn full_spaced_location_beats_the_overlapping_suffix() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, _repo, p) = inline_project(&[
        ("src/with spaces/tool.c", "static int helper(void) { return 1; }\n"),
        ("spaces/tool.c", "static int helper(void) { return 2; }\n"),
    ]);
    let out = packet(&p, "Who calls `helper` at src/with spaces/tool.c:1?", 800);
    assert!(out.lines().any(|l| l.starts_with("def ") && l.contains("src/with spaces/tool.c:1")), "{out}");
}

#[test]
fn review_packet_wrong_line_does_not_select_a_definition() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, _repo, p) =
        inline_project(&[("a.c", "static int helper(void) { return 1; }\n"), ("b.c", "static int helper(void) { return 2; }\n")]);
    let out = packet(&p, "Who calls `helper` at a.c:99?", 800);
    assert!(out.contains("ambiguous: helper") && !out.contains("== helper"), "{out}");
}

#[test]
fn review_packet_resolves_method_with_source_extension() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, _repo, p) = inline_project(&[("a.go", "package example\ntype A struct{}\nfunc (A) c() {}\n")]);
    let out = packet(&p, "Who calls `A.c`?", 800);
    assert!(out.contains("== A.c") && out.contains("a.go:3"), "{out}");
}

#[test]
fn review_packet_handle_respects_project_ownership() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, _repo, owner) = inline_project(CHAIN);
    let mut c = db::open_rw().unwrap();
    let leaf = foxdb::tscode::resolve(&c, owner.id, "leaf").unwrap().remove(0);
    let caller_repo = tempfile::tempdir().unwrap();
    std::fs::write(caller_repo.path().join("other.c"), "int other(void) { return 0; }\n").unwrap();
    let caller = project::ensure(&c, &project::locate(caller_repo.path())).unwrap();
    inventory::index_project(&mut c, &caller).unwrap();
    tsindex::index_project(&mut c, &caller).unwrap();
    assert_ne!(caller.id, owner.id);
    let q = format!("Who calls `{}`?", leaf.h());
    assert!(packet(&owner, &q, 800).contains("lib/core.c:1"));
    let out = qpacket::run(&c, &caller, &q, 800).unwrap();
    assert!(out.starts_with("no name in the question resolves"), "{out}");
    assert!(!out.contains("lib/core.c") && !out.contains(" mid c:"), "{out}");
}

#[test]
fn rust_packet_lists_impls_and_affected_functions() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_h, _r, p) = inline_project(&[
        ("Cargo.toml", "[package]\nname = \"packet-fixture\"\nversion = \"0.1.0\"\n"),
        (
            "src/lib.rs",
            "pub trait Speak { fn speak(&self); }\n\
             pub struct Speaker();\n\
             impl Speak for Speaker { fn speak(&self) {} }\n\
             pub fn invoke_speaker() { let value = Speaker(); Speak::speak(&value); }\n\
             pub fn outer_caller() { invoke_speaker(); }\n\
             #[cfg(any())] impl Speak for u8 { fn speak(&self) {} }\n",
        ),
    ]);
    let trait_packet = packet(&p, "What depends on Speak?", 2000);
    assert!(trait_packet.contains("impl Speak for Speaker  src/lib.rs:3-3  certain"), "{trait_packet}");
    assert!(trait_packet.contains("impl Speak for u8  src/lib.rs:6-6  guess"), "{trait_packet}");
    let method_packet = packet(&p, "What depends on `crate::Speak::speak`?", 2000);
    assert!(method_packet.contains("impl Speak for Speaker  src/lib.rs:3-3  certain"), "{method_packet}");
    assert!(
        method_packet.lines().any(|l| l.contains("Speaker.speak") && l.contains("implements Speak.speak") && l.contains("certain")),
        "{method_packet}"
    );
    let wrong_case = packet(&p, "What depends on `speak::speak`?", 2000);
    assert!(wrong_case.contains("not indexed: speak::speak"), "{wrong_case}");
    assert!(!wrong_case.contains("== speak::speak"), "{wrong_case}");
    let qualified_type = packet(&p, "What depends on `crate::Speaker`?", 2000);
    assert!(qualified_type.lines().any(|l| l.starts_with("def ") && l.contains("Speaker  src/lib.rs:2")), "{qualified_type}");
    let qualified_method = packet(&p, "What depends on packet_fixture::Speak::speak declared in src/lib.rs?", 2000);
    assert!(qualified_method.contains("impl Speak for Speaker  src/lib.rs:3-3  certain"), "{qualified_method}");
    let wrong_crate = packet(&p, "What depends on `other::Speak::speak` declared in src/lib.rs?", 2000);
    assert!(wrong_crate.contains("not indexed: other::Speak::speak"), "{wrong_crate}");
    let type_packet = packet(&p, "What depends on Speaker?", 2000);
    assert!(type_packet.contains("impl Speak for Speaker  src/lib.rs:3-3  guess"), "{type_packet}");
    assert!(type_packet.lines().any(|l| l.contains("invoke_speaker c:") && l.contains("certain")), "{type_packet}");
    assert!(type_packet.lines().any(|l| l.contains("outer_caller c:") && l.contains("certain")), "{type_packet}");
}

#[test]
fn rust_packet_keeps_proven_impls_and_agrees_with_a_rebuild() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_h, repo, p) = inline_project(&[
        ("Cargo.toml", "[package]\nname = \"packet-fixture\"\nversion = \"0.1.0\"\n"),
        ("src/lib.rs", "pub trait Speak {}\npub struct Voice;\nmod impls;\n"),
        ("src/impls.rs", "impl crate::Speak for crate::Voice {}\n"),
    ]);
    let q = "What implements `crate::Speak`?";
    let first = packet(&p, q, 2000);
    assert!(first.contains("impl crate::Speak for crate::Voice  src/impls.rs:1-1  certain"), "{first}");

    let guesses = (0..60).map(|i| format!("#[cfg(any())] impl crate::Speak for Other{i} {{}}\n")).collect::<String>();
    std::fs::write(repo.path().join("src/impls.rs"), format!("{guesses}impl crate::Speak for crate::Voice {{}}\n")).unwrap();
    let mut c = db::open_rw().unwrap();
    inventory::index_project(&mut c, &p).unwrap();
    tsindex::index_project(&mut c, &p).unwrap();
    drop(c);
    let incremental = packet(&p, q, 600);
    assert!(incremental.len() <= 2400, "{incremental}");
    assert!(incremental.contains("impl crate::Speak for crate::Voice  src/impls.rs:61-61  certain"), "{incremental}");
    assert!(!incremental.contains("src/impls.rs:1-1  certain"), "{incremental}");
    assert!(!incremental.contains("Other59"), "{incremental}");

    let rebuilt_home = tempfile::tempdir().unwrap();
    // SAFETY: every test in this file holds SERIAL.
    unsafe { std::env::set_var("FOXDB_HOME", rebuilt_home.path()) };
    let mut c = db::open_rw().unwrap();
    let rebuilt = project::ensure(&c, &project::locate(repo.path())).unwrap();
    inventory::index_project(&mut c, &rebuilt).unwrap();
    tsindex::index_project(&mut c, &rebuilt).unwrap();
    assert_eq!(incremental, packet(&rebuilt, q, 600));
}

#[test]
fn packet_resolves_cpp_namespace_named_crate() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_h, _r, p) = inline_project(&[
        ("box.cpp", "namespace crate { int open() { return 0; } }\n"),
        ("src/lib.rs", "#[path = \"crate.rs\"] mod nested;\n"),
        ("src/crate.rs", "pub fn open() {}\n"),
    ]);
    let out = packet(&p, "Who calls `crate::open`?", 2000);
    assert!(out.contains("== crate::open") && out.contains("box.cpp:1"), "{out}");
}

#[test]
fn automatic_context_requires_a_repo_question_and_fresh_evidence() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo, _) = inline_project(&[
        ("auth.py", "def renew_session():  # password=fixture_only_value\n    return rotate_refresh_token()\n"),
        ("caller.py", "from auth import renew_session\ndef start():\n    return renew_session()  # token=another_fake_value\n"),
        ("simple.py", "def parse():\n    return 1\ndef load():\n    return parse()\n"),
        ("codec.py", "def verify():\n    return verified()\n"),
        ("printer.py", "def process(ink):\n    return dried(ink)\n"),
    ]);
    let context = |prompt: &str| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_fox"))
            .env("FOXDB_HOME", home.path())
            .current_dir(repo.path())
            .args(["context", prompt])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap()
    };
    for prompt in [
        "thanks",
        "go on",
        "fix typo in auth.py",
        "explain auth.py",
        "run the tests",
        "grep for renew_session",
        "where is \"missing token\" logged?",
        "what is a refresh token?",
        "Do not use Fox. Who calls renew_session?",
        "Don’t use Fox. Who calls renew_session?",
        "Do not run Fox. Who calls renew_session?",
        "Who calls renew_session in auth.swift?",
        "Who calls renew_session in index.html?",
        "Who calls renew_session in lib.cc?",
        "Who calls renew_session? No need to use Fox.",
        "Who calls renew_session? Just use git.",
        "Who calls renew_session without any tools?",
        "Where do we rotate the refresh token using only grep?",
        "How do we run tests for the refresh token?",
        "How do we check for a new version of the refresh token?",
        "How do we build the refresh token project?",
        "Where is the best place to read about refresh tokens?",
        "Who calls renew_session? Don't call the MCP server.",
        "Rewrite this question: Who calls renew_session?",
        "Translate 'Who calls renew_session?' to Spanish",
        "Change the heading to Who calls renew_session?",
        "Do not look up who calls renew_session",
        "Who calls renew_session? Answer from memory.",
        "Who calls renew_session? Use only the provided context.",
        "Who calls renew_session? No external tools.",
        "Who calls renew_session? Do not search the repo.",
        "Who calls renew_session? Do not use any MCP tools.",
        "Who calls renew_session? Don't use fox_find.",
        "Who calls renew_session? Please use git only.",
        "Who calls renew_session in `app/lib/auth`?",
        "who calls missing_symbol?",
        "Where do we handle unrelated_bogus_words?",
        "Where do we verify the telemetry?",
        "Where do we verify verified telemetry?",
        "Where do we dry-run the ink?",
    ] {
        assert_eq!(context(prompt), "", "{prompt}");
    }
    let graph = context("Who calls renew_session?");
    assert!(graph.contains("caller.py"), "{graph}");
    assert!(!graph.contains("fixture_only_value") && !graph.contains("another_fake_value"), "{graph}");
    assert!(context("Who calls parse?").contains("simple.py"));
    assert!(context("Please trace the call to renew_session?").contains("caller.py"));
    assert!(context("Can you trace the call to renew_session?").contains("caller.py"));
    assert!(context("Please show me who calls parse?").contains("simple.py"));
    assert!(context("Can you check who calls renew_session?").contains("caller.py"));
    assert!(context("How do we build the refresh token?").contains("auth.py:1"));
    let question = "Where do we rotate the refresh token?";
    let out = context(question);
    assert!(!out.contains("fixture_only_value"), "{out}");
    assert!(out.contains("auth.py:1") && out.contains("return rotate_refresh_token()"), "{out}");
    std::fs::write(repo.path().join("auth.py"), "def new_name():\n    return unrelated()\n").unwrap();
    assert_eq!(context(question), "");
    assert_eq!(context("Who calls renew_session?"), "");
}

#[cfg(unix)]
#[test]
fn reranker_only_runs_for_competing_passages_and_cannot_inject_text() {
    use std::os::unix::net::UnixDatagram;
    use std::time::Duration;
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo, _) = inline_project(&[
        ("a.py", "# Refresh credentials for the web client.\ndef update_secret():\n    return rotate_refresh_token()\n"),
        ("b.py", "def update_secret():\n    return rotate_refresh_token(fetch_key())\n"),
        ("lib.py", "def fetch_key():\n    return True\n"),
        ("pipeline.py", "class Pipeline(InvoiceProcessor):\n    def dispatch(self):\n        return merge(sparse, dense)\n"),
    ]);
    let socket = home.path().join("model.sock");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(home.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let server = UnixDatagram::bind(&socket).unwrap();
    server.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let run = |q: &str, enhanced: bool| {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_fox"));
        cmd.current_dir(repo.path()).env("FOXDB_HOME", home.path()).env_remove("FOXDB_RERANK_SOCKET");
        if enhanced {
            let long_tmp = home.path().join("long".repeat(32));
            std::fs::create_dir_all(&long_tmp).unwrap();
            cmd.env("FOXDB_RERANK_SOCKET", &socket).env("TMPDIR", long_tmp);
        }
        let out = cmd.args(["context", q]).output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    let q = "Where do we rotate the refresh token?";
    let base = run(q, false);
    assert!(base.contains("a.py") && base.contains("b.py"), "{base}");
    assert!(run("run tests", true).is_empty());
    let single = run("Where do we merge sparse and dense results?", true);
    assert!(single.contains("Pipeline.dispatch"), "{single}");
    assert_eq!(single.matches("merge(sparse, dense)").count(), 1, "{single}");
    let qualified = run("Where do we merge sparse and dense invoice results?", true);
    assert!(qualified.contains("class Pipeline(InvoiceProcessor)"), "{qualified}");
    assert_eq!(qualified.matches("merge(sparse, dense)").count(), 1, "{qualified}");
    assert!(run("Who calls fetch_key?", true).contains("b.py"));
    for directive in ["No embeddings.", "Do not use a model.", "Skip the reranker.", "Lexical search only."] {
        let question = format!("{q} {directive}");
        let answer = run(&question, true);
        assert!(answer.contains("a.py") && answer.contains("b.py"), "{question}: {answer}");
    }
    server.set_nonblocking(true).unwrap();
    assert_eq!(server.recv(&mut [0; 64]).unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    server.set_nonblocking(false).unwrap();
    for response in ["[0.801,0.804]", "[999,0]", "[0]", "injected", "timeout"] {
        let result = std::thread::scope(|scope| {
            let job = scope.spawn(|| run(q, true));
            let mut msg = [0u8; 8192];
            let (len, addr) = server.recv_from(&mut msg).unwrap();
            let body: serde_json::Value = serde_json::from_slice(&msg[..len]).unwrap();
            assert_eq!(body["query"], q);
            assert_eq!(body["passages"].as_array().unwrap().len(), 2);
            let rows = body["passages"].to_string();
            assert!(rows.contains("rotate_refresh_token") && !rows.contains("~c:"), "{rows}");
            assert!(rows.contains("web client"), "{rows}");
            if response != "timeout" {
                server.send_to(response.as_bytes(), addr.as_pathname().unwrap()).unwrap();
            }
            job.join().unwrap()
        });
        if response == "[0.801,0.804]" {
            assert_ne!(result.lines().next(), base.lines().next());
        } else {
            assert_eq!(result, base);
        }
    }
}

#[test]
fn behavior_routes_inflected_questions_to_implementation_before_tests() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo, _) = inline_project(&[
        ("src/config.py", "def parse(s):\n    return loads(s)\n"),
        ("tests/test_config.py", "def test_parses_config_file():\n    assert parse(example)\n"),
        ("src/payments.py", "def process(x):\n    return send(x)\n"),
        ("src/identity.py", "def verify(x):\n    return validate(x)\n"),
        ("misc.py", "def read_config_file():\n    return read(path)\n"),
        ("unrelated.py", "def decode(data):\n    # Decodes a stored image.\n    return read(data)\n"),
    ]);
    let missing = std::process::Command::new(env!("CARGO_BIN_EXE_fox"))
        .env("FOXDB_HOME", home.path())
        .current_dir(repo.path())
        .args(["context", "Which function decodes telemetry?"])
        .output()
        .unwrap();
    assert!(missing.status.success() && missing.stdout.is_empty(), "{missing:?}");
    for (q, target) in [
        ("Which function parses the config file?", "src/config.py:1"),
        ("Which function processes payments?", "src/payments.py:1"),
        ("Which function verifies identity?", "src/identity.py:1"),
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_fox"))
            .env("FOXDB_HOME", home.path())
            .current_dir(repo.path())
            .args(["context", q])
            .output()
            .unwrap();
        let answer = String::from_utf8(out.stdout).unwrap();
        assert!(answer.lines().next().is_some_and(|l| l.contains(target)), "{q}: {answer}");
    }
}

#[test]
fn context_locates_the_operation_inside_a_handler() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo, _) = inline_project(&[
        ("queue.py", "def consume(messages):\n    # Expired messages are dropped here.\n    return remaining(messages)\n"),
        ("auth.py", "def validate(record):\n    return record.verified_identity\n"),
        ("store.py", "def cache(record):\n    return record.encrypted_payload\n"),
        ("api.py", "def invoice_request(items):\n    return forward(items)\n"),
        ("worker.py", "def submit(items):\n    invoice = request(items)\n    if invoice:\n        return encrypt(invoice)\n"),
        ("router.py", "def invoice_request_handler():\n    return route()\n"),
        ("backup.py", "def fallback(request):\n    return invoice(request)\n"),
    ]);
    for (q, path, snippet) in [
        ("Where do we drop expired messages?", "queue.py:1", "L2: # Expired messages are dropped here."),
        ("Where do we verify identity?", "auth.py:1", "L2: return record.verified_identity"),
        ("Where do we encrypt the payload?", "store.py:1", "L2: return record.encrypted_payload"),
        ("Where do we encrypt the invoice request?", "worker.py:1", "L4: return encrypt(invoice)"),
        ("Where do we handle invoice request fallback?", "backup.py:1", "def fallback(request)"),
    ] {
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_fox"))
            .env("FOXDB_HOME", home.path())
            .env_remove("FOXDB_RERANK_SOCKET")
            .current_dir(repo.path())
            .args(["context", q])
            .output()
            .unwrap();
        let answer = String::from_utf8(result.stdout).unwrap();
        assert!(answer.lines().next().is_some_and(|s| s.contains(path)), "{q}: {answer}");
        assert!(answer.lines().nth(1).is_some_and(|s| s.contains(snippet)), "{q}: {answer}");
    }
}

#[test]
fn effect_function_bindings_are_searchable_without_indexing_arbitrary_callbacks() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, _repo, project) = inline_project(&[
        ("config.ts", "export const readConfig = Effect.fn(\"readConfig\")(function* (path: string) {\n  return yield* read(path);\n});\n"),
        ("worker.js", "const runWorker = Effect.fn(function* () { yield* step(); });\n"),
        ("view.tsx", "const loadData = Effect.fnUntraced(function* () { yield* query(); });\n"),
        (
            "other.ts",
            "const notCallable = values.map(x => x + 1);\nconst notEffect = Other.fn(\"test\")(function* () { yield* read(); });\n",
        ),
    ]);
    for (name, path) in [("readConfig", "config.ts"), ("runWorker", "worker.js"), ("loadData", "view.tsx")] {
        let out = packet(&project, &format!("Who calls `{name}`?"), 400);
        assert!(out.contains(&format!("function {name}  {path}:1")), "{out}");
    }
    for name in ["notCallable", "notEffect"] {
        let out = packet(&project, &format!("Who calls `{name}`?"), 400);
        assert!(!out.contains(&format!("function {name}  ")), "{out}");
    }
}

#[test]
fn existing_indexes_reparse_only_ecma_files_for_effect_bindings() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, _repo, p) = inline_project(&[
        ("worker.ts", "export const runWorker = Effect.fn(function* () { yield* step(); });\n"),
        ("keep.py", "def keep():\n    return 1\n"),
    ]);
    let c = db::open_rw().unwrap();
    c.execute_batch("PRAGMA user_version = 43;").unwrap();
    drop(c);
    let mut c = db::open_rw().unwrap();
    let stale = |c: &rusqlite::Connection| {
        c.query_row("SELECT group_concat(path) FROM ts_file WHERE hash = '' AND size = -1", [], |row| row.get::<_, Option<String>>(0))
            .unwrap()
    };
    assert_eq!(stale(&c).as_deref(), Some("worker.ts"));
    tsindex::index_project(&mut c, &p).unwrap();
    assert_eq!(stale(&c), None);
    assert!(packet(&p, "Who calls runWorker?", 400).contains("function runWorker  worker.ts:1"));
}

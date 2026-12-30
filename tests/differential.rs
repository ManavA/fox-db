//! Differential test of incremental indexing: a tree is indexed once, then edited step by step;
//! after each edit the incremental index must hold exactly what a fresh full index of the same
//! tree holds (every reference's target and ambiguity, every symbol's kind), so `callers`,
//! `refs` and `impact` answer the same.
use foxdb::{db, inventory, project, tsindex};
use std::path::Path;
use std::sync::Mutex;

static SERIAL: Mutex<()> = Mutex::new(());

/// One edit: write (path, Some(text)) or remove (path, None) files.
type Edit<'a> = (&'a str, &'a [(&'a str, Option<&'a str>)]);

fn set_home(h: &Path) {
    // SAFETY: tests touching FOXDB_HOME hold SERIAL.
    unsafe { std::env::set_var("FOXDB_HOME", h) };
}

fn index(repo: &Path) -> project::Project {
    let mut c = db::open_rw().unwrap();
    let p = project::ensure(&c, &project::locate(repo)).unwrap();
    inventory::index_project(&mut c, &p).unwrap();
    tsindex::index_project(&mut c, &p).unwrap();
    p
}

/// What the index holds, without ids: references with their targets, and symbol kinds.
fn dump() -> Vec<String> {
    let c = db::open_ro().unwrap();
    let mut out: Vec<String> = vec![];
    let mut q = c
        .prepare(
            "SELECT r.path, r.line, r.name, r.kind, r.amb, COALESCE(n.path,''), COALESCE(n.name,''), COALESCE(n.line,0),
                    CASE WHEN r.slot < 0 THEN '-' ELSE '' END, COALESCE(s.path,''), COALESCE(s.name,''), COALESCE(s.line,0)
             FROM ts_ref r LEFT JOIN node n ON n.id = r.dst AND r.dst != 0 LEFT JOIN node s ON s.id = abs(r.slot) AND r.slot != 0",
        )
        .unwrap();
    let rows = q
        .query_map([], |r| {
            Ok(format!(
                "ref {}:{} {} {} amb={} -> {}:{}:{} slot={}{}:{}:{}",
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, String>(9)?,
                r.get::<_, String>(10)?,
                r.get::<_, i64>(11)?,
            ))
        })
        .unwrap();
    out.extend(rows.flatten());
    let mut q = c
        .prepare("SELECT path, name, line, COALESCE(json_extract(meta,'$.k'),'') FROM node WHERE kind = 'symbol' AND source = 'treesitter'")
        .unwrap();
    let rows = q
        .query_map([], |r| {
            Ok(format!("sym {}:{} {} {}", r.get::<_, String>(0)?, r.get::<_, i64>(2)?, r.get::<_, String>(1)?, r.get::<_, String>(3)?))
        })
        .unwrap();
    out.extend(rows.flatten());
    out.sort();
    out
}

/// Index `files`, apply `edits` one by one, and after each compare the incremental index with a
/// fresh full index of the same tree.
fn check(files: &[(&str, &str)], edits: &[Edit]) {
    let inc_home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    for (path, text) in files {
        let f = repo.path().join(path);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, text).unwrap();
    }
    set_home(inc_home.path());
    index(repo.path());
    for (what, changes) in edits {
        for (path, text) in *changes {
            let f = repo.path().join(path);
            match text {
                Some(t) => {
                    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
                    std::fs::write(&f, t).unwrap();
                }
                None => std::fs::remove_file(&f).unwrap(),
            }
        }
        set_home(inc_home.path());
        index(repo.path());
        let inc = dump();
        let full_home = tempfile::tempdir().unwrap();
        set_home(full_home.path());
        index(repo.path());
        let full = dump();
        set_home(inc_home.path());
        let only_inc: Vec<&String> = inc.iter().filter(|x| !full.contains(x)).collect();
        let only_full: Vec<&String> = full.iter().filter(|x| !inc.contains(x)).collect();
        assert!(only_inc.is_empty() && only_full.is_empty(), "after {what}:\nincremental only: {only_inc:#?}\nfull only: {only_full:#?}");
    }
}

const PY_BASE: &str = "class Base:\n    def run(self):\n        return self.hook()\n\n    def hook(self):\n        return 0\n";
const PY_MIXIN: &str = "class Mixin:\n    def hook(self):\n        return 1\n\n    def step(self):\n        return 2\n";

#[test]
fn python_edits_match_a_full_index() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check(
        &[
            ("base.py", PY_BASE),
            ("mixin.py", PY_MIXIN),
            ("pa/__init__.py", ""),
            ("pa/base.py", PY_BASE),
            ("pb/__init__.py", ""),
            ("pb/base.py", "class Base:\n    def other(self):\n        return 9\n"),
            (
                "sub.py",
                "from base import Base\nfrom mixin import Mixin\n\n\nclass Sub(Base, Mixin):\n    def go(self):\n        return self.step()\n",
            ),
            ("deep.py", "from sub import Sub\n\n\nclass Deep(Sub):\n    def dd(self):\n        return self.hook()\n"),
            ("imp.py", "from pa.base import Base\n\n\nclass Imp(Base):\n    def ii(self):\n        return self.hook()\n"),
            ("imp2.py", "from pa.base import Base\nfrom mixin import Mixin\n\n\nclass Imp2(Mixin, Base):\n    pass\n"),
            ("sup.py", "from base import Base\n\n\nclass S2(Base):\n    def hook(self):\n        return super().hook()\n"),
        ],
        &[
            (
                "reorder bases",
                &[(
                    "sub.py",
                    Some(
                        "from base import Base\nfrom mixin import Mixin\n\n\nclass Sub(Mixin, Base):\n    def go(self):\n        return self.step()\n",
                    ),
                )],
            ),
            (
                "re-target an import",
                &[("imp.py", Some("from pb.base import Base\n\n\nclass Imp(Base):\n    def ii(self):\n        return self.hook()\n"))],
            ),
            (
                "re-target a subclass's import",
                &[("imp2.py", Some("from pb.base import Base\nfrom mixin import Mixin\n\n\nclass Imp2(Mixin, Base):\n    pass\n"))],
            ),
            (
                "add a subclass file",
                &[("sub2.py", Some("from base import Base\nfrom mixin import Mixin\n\n\nclass Sub2(Mixin, Base):\n    pass\n"))],
            ),
            (
                "add a lonely class",
                &[(
                    "lonely.py",
                    Some("class Lonely:\n    def zz(self):\n        return self.yy()\n\n    def yy(self):\n        return 1\n"),
                )],
            ),
            (
                "add a method",
                &[(
                    "deep.py",
                    Some(
                        "from sub import Sub\n\n\nclass Deep(Sub):\n    def dd(self):\n        return self.hook()\n\n    def hook(self):\n        return 5\n",
                    ),
                )],
            ),
            (
                "shadow with an attribute",
                &[(
                    "mixin.py",
                    Some("def _x(self):\n    return 0\n\n\nclass Mixin:\n    hook = _x\n\n    def step(self):\n        return 2\n"),
                )],
            ),
            (
                "expression base",
                &[(
                    "sub2.py",
                    Some("from base import Base\n\n\ndef make():\n    return object\n\n\nclass Sub2(make(), Base):\n    pass\n"),
                )],
            ),
            (
                "add a method to a base",
                &[(
                    "base.py",
                    Some(
                        "class Base:\n    def run(self):\n        return self.hook()\n\n    def hook(self):\n        return 0\n\n    def step(self):\n        return 3\n",
                    ),
                )],
            ),
            (
                "change a root's bases",
                &[("base.py", Some("from mixin import Mixin\n\n\nclass Base(Mixin):\n    def run(self):\n        return self.hook()\n"))],
            ),
            ("add a third same-name base", &[("pc/base.py", Some("class Base:\n    def hook(self):\n        return 7\n"))]),
            ("remove it again", &[("pc/base.py", None)]),
            (
                "make an import name the only base",
                &[(
                    "sub.py",
                    Some(
                        "from pa.base import Base\nfrom mixin import Mixin\n\n\nclass Sub(Mixin, Base):\n    def go(self):\n        return self.step()\n",
                    ),
                )],
            ),
            ("remove a subclass file", &[("sub2.py", None)]),
            ("remove a base file", &[("mixin.py", None)]),
            ("restore the base file", &[("mixin.py", Some(PY_MIXIN))]),
        ],
    );
}

#[test]
fn cpp_edits_match_a_full_index() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check(
        &[
            ("base.hpp", "class Engine { public: void start() {} };\nclass Pump { public: void start() {} };\n"),
            ("a.hpp", "#include \"base.hpp\"\nnamespace other { struct Car { Engine engine; Pump* pump; }; }\n"),
            (
                "u.cpp",
                "#include \"a.hpp\"\n#include <memory>\nvoid drive(other::Car& c) { c.engine.start(); c.pump->start(); }\nvoid local() { Engine e; e.start(); }\nvoid up(std::unique_ptr<Pump> p) { p->start(); }\nint ext(std::string& s) { return s.size(); }\nvoid al(a::E2& e) { e.start(); }\n",
            ),
            ("al.hpp", "#include \"base.hpp\"\nnamespace a { using E2 = Engine; }\n"),
            ("t.hpp", "typedef int (*op_fn)(int);\nstruct Ops { op_fn run; };\n"),
            (
                "t.cpp",
                "#include \"t.hpp\"\nstatic int impl(int x) { return x; }\nint use(Ops *o) { return o->run(1); }\nOps g = { impl };\n",
            ),
        ],
        &[
            (
                "add a same-name class in a namespace",
                &[("b.hpp", Some("#include \"base.hpp\"\nnamespace other { class Engine : public Pump {}; }\n"))],
            ),
            ("retype a field", &[("a.hpp", Some("#include \"base.hpp\"\nnamespace other { struct Car { Pump engine; Pump* pump; }; }\n"))]),
            ("remove the class", &[("b.hpp", None)]),
            (
                "add an overload",
                &[(
                    "base.hpp",
                    Some("class Engine { public: void start() {} void start(int) {} };\nclass Pump { public: void start() {} };\n"),
                )],
            ),
            (
                "make a method virtual",
                &[("base.hpp", Some("class Engine { public: virtual void start() {} };\nclass Pump { public: void start() {} };\n"))],
            ),
            ("retype the typedef", &[("t.hpp", Some("typedef int op_fn;\nstruct Ops { op_fn run; };\n"))]),
            ("restore the typedef", &[("t.hpp", Some("typedef int (*op_fn)(int);\nstruct Ops { op_fn run; };\n"))]),
            ("add a library-named class", &[("s.hpp", Some("namespace mylib { class string { public: int size() { return 0; } }; }\n"))]),
            ("add a class named like an alias", &[("e2.hpp", Some("namespace q { class E2 { public: void start() {} }; }\n"))]),
            ("add a class", &[("z.cpp", Some("class Zed { public: void start() {} };\n"))]),
        ],
    );
}

#[test]
fn c_edits_match_a_full_index() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check(
        &[
            ("types.h", "typedef int (*op_fn)(int);\ntypedef op_fn op2_fn;\n"),
            ("ops.h", "#include \"types.h\"\nstruct ops {\n\top_fn run;\n\top2_fn stop;\n\tint (*plain)(int);\n};\n"),
            ("impl.c", "#include \"ops.h\"\nstatic int a_run(int x) { return x; }\nstatic struct ops a_ops = {\n\t.run = a_run,\n};\n"),
            ("call.c", "#include \"ops.h\"\nint drive(struct ops *o) { return o->run(1) + o->stop(2) + o->plain(3); }\n"),
        ],
        &[
            ("retype the typedef", &[("types.h", Some("typedef int op_fn;\ntypedef op_fn op2_fn;\n"))]),
            ("restore it", &[("types.h", Some("typedef int (*op_fn)(int);\ntypedef op_fn op2_fn;\n"))]),
            (
                "store another function",
                &[(
                    "impl2.c",
                    Some("#include \"ops.h\"\nstatic int b_run(int x) { return x; }\nvoid b_init(struct ops *o) { o->run = b_run; }\n"),
                )],
            ),
            (
                "retype a field",
                &[("ops.h", Some("#include \"types.h\"\nstruct ops {\n\tint run;\n\top2_fn stop;\n\tint (*plain)(int);\n};\n"))],
            ),
            ("remove a file", &[("impl.c", None)]),
        ],
    );
}

/// A name defined only in a subclass becomes reachable from an ancestor's call when a class in
/// between gains or loses that ancestor as a base (also for a call in a nested function).
#[test]
fn python_descendant_names_follow_base_changes() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let a = "class A:\n    def run(self):\n        return self.x()\n";
    let a_nested = "class A:\n    def run(self):\n        def inner():\n            return self.x()\n        return inner()\n";
    let c_plain = "class C:\n    pass\n";
    let c_sub = "from a import A\n\n\nclass C(A):\n    pass\n";
    let d = "from c import C\n\n\nclass D(C):\n    def x(self):\n        return 1\n";
    // n1, then n2 (its reverse).
    check(
        &[("a.py", a), ("c.py", c_plain), ("d.py", d)],
        &[("C gains A", &[("c.py", Some(c_sub))]), ("C loses A", &[("c.py", Some(c_plain))])],
    );
    // n14.
    check(&[("a.py", a_nested), ("c.py", c_plain), ("d.py", d)], &[("C gains A", &[("c.py", Some(c_sub))])]);
}

/// Go: a call through a package variable, then through a local, of a same-name free function
/// follows edits of either.
#[test]
fn go_value_receiver_edits_match_a_full_index() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let global = "package fzf\n\nimport \"os/exec\"\n\nvar cmd = exec.Command(\"x\")\n\nfunc label() { cmd.Run() }\n";
    let local = "package fzf\n\nimport \"os/exec\"\n\nfunc label() {\n\tcmd := exec.Command(\"x\")\n\tcmd.Run()\n}\n";
    let core = "package fzf\n\nfunc Run() {}\n";
    check(
        &[("go.mod", "module example.com/f\n"), ("core.go", core), ("tmux.go", global)],
        &[
            ("cmd becomes a local", &[("tmux.go", Some(local))]),
            ("Run goes away", &[("core.go", None)]),
            ("Run and the variable come back", &[("core.go", Some(core)), ("tmux.go", Some(global))]),
        ],
    );
}

/// C: a macro standing for a function, and calls through it, follow edits of either.
#[test]
fn c_alias_macro_edits_match_a_full_index() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check(
        &[
            ("r.h", "int abbrev_ref(const char *n, int k);\n#define abbrev_branch(n) abbrev_ref((n), 1)\n"),
            ("r.c", "#include \"r.h\"\nint abbrev_ref(const char *n, int k) { return k; }\n"),
            ("s.c", "#include \"r.h\"\nint show(const char *n) { return abbrev_branch(n); }\n"),
        ],
        &[
            (
                "retarget the macro",
                &[("r.h", Some("int abbrev_ref(const char *n, int k);\n#define abbrev_branch(n) (abbrev_ref((n), 2) + 1)\n"))],
            ),
            ("restore it", &[("r.h", Some("int abbrev_ref(const char *n, int k);\n#define abbrev_branch(n) abbrev_ref((n), 1)\n"))]),
            (
                "move the function",
                &[("r.c", None), ("r2.c", Some("#include \"r.h\"\nint abbrev_ref(const char *n, int k) { return k; }\n"))],
            ),
            (
                "a file-local macro of the name",
                &[(
                    "s.c",
                    Some("#include \"r.h\"\n#define abbrev_branch(n) other(n)\nint show(const char *n) { return abbrev_branch(n); }\n"),
                )],
            ),
        ],
    );
}

/// Rust: calls through module paths, `Self`, `self` and macro arguments follow edits of the
/// modules they name.
#[test]
fn rust_edits_match_a_full_index() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let main = "mod db;\nmod util;\nfn main() {\n    db::open();\n    crate::util::help();\n    assert!(util::help());\n}\n";
    check(
        &[
            ("src/main.rs", main),
            (
                "src/db.rs",
                "pub fn open() {}\npub struct S;\nimpl S {\n    fn a(&self) {\n        self.b();\n        Self::c();\n    }\n    fn b(&self) {}\n    fn c() {}\n}\n",
            ),
            ("src/util.rs", "pub fn help() -> bool {\n    super::db::open();\n    true\n}\n"),
        ],
        &[
            ("a second open elsewhere", &[("src/other.rs", Some("pub fn open() {}\npub fn help() -> bool {\n    false\n}\n"))]),
            (
                "move open",
                &[(
                    "src/db.rs",
                    Some("pub struct S;\nimpl S {\n    fn a(&self) {\n        self.b();\n        Self::c();\n    }\n    fn c() {}\n}\n"),
                )],
            ),
            ("b on another type", &[("src/other.rs", Some("pub fn open() {}\npub struct T;\nimpl T {\n    fn b(&self) {}\n}\n"))]),
            ("rename the module", &[("src/util.rs", None), ("src/helpers.rs", Some("pub fn help() -> bool {\n    true\n}\n"))]),
        ],
    );
}

/// A schema-28 store holding Rust rows of the older parse (`write!` scored as the method
/// `write`) matches a fresh full index once it opens: Rust files parse again and re-score.
#[test]
fn rust_rows_of_schema_28_match_a_full_index_after_upgrade() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(repo.path().join("src")).unwrap();
    std::fs::write(
        repo.path().join("src/lib.rs"),
        "pub struct P {\n    w: Vec<u8>,\n}\nimpl P {\n    fn write(&mut self, b: &[u8]) {\n        self.w.extend_from_slice(b);\n    }\n    fn go(&mut self) {\n        write!(self.w, \"x\").unwrap();\n        search(1);\n    }\n    fn search(&self, x: u8) {\n        let _ = x;\n    }\n}\nfn search(x: u8) {\n    let _ = x;\n}\n",
    )
    .unwrap();
    set_home(home.path());
    index(repo.path());
    {
        let c = db::open_rw().unwrap();
        c.execute_batch(
            "UPDATE ts_ref SET via = NULL, amb = 0, dst = (SELECT id FROM node WHERE kind = 'symbol' AND name = 'write') WHERE name = 'write';
             PRAGMA user_version = 28;",
        )
        .unwrap();
    }
    index(repo.path());
    let upgraded = dump();
    let full_home = tempfile::tempdir().unwrap();
    set_home(full_home.path());
    index(repo.path());
    let full = dump();
    set_home(home.path());
    assert_eq!(upgraded, full);
}

#[test]
fn python_proof_invalidation_matches_a_full_index() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let origin = "def target():\n    pass\n";
    let app = "from origin import target\n\n\ndef run():\n    target()\n";
    check(
        &[("origin.py", origin), ("app.py", app)],
        &[
            ("add a monkeypatch", &[("patch.py", Some("import origin\norigin.target = lambda: None\n"))]),
            ("patch another name", &[("patch.py", Some("import origin\nsetattr(origin, 'other', None)\n"))]),
            ("patch every name", &[("patch.py", Some("import origin\n\n\ndef put(name):\n    setattr(origin, name, None)\n"))]),
            ("patch a class", &[("patch.py", Some("from kinds import Box\n\nBox.target = None\n"))]),
            ("add the class", &[("kinds.py", Some("class Box:\n    pass\n"))]),
            ("remove a monkeypatch", &[("patch.py", None)]),
            ("rebind the exported name", &[("origin.py", Some("def target():\n    pass\n\ntarget = lambda: None\n"))]),
            ("restore the export", &[("origin.py", Some(origin))]),
            ("add a competing package", &[("origin/__init__.py", Some("target = lambda: None\n"))]),
            ("remove the competing package", &[("origin/__init__.py", None)]),
            ("move the export into a package", &[("origin.py", None), ("origin/__init__.py", Some(origin))]),
            ("add a same-name child module", &[("origin/target.py", Some(""))]),
            ("remove the child module", &[("origin/target.py", None)]),
        ],
    );
}

/// Compare the stored graph as well as reference resolution, including unresolved and
/// ambiguous references. Tree-sitter keys contain the project id and per-file symbol ordinal.
fn semantic_snapshot(repo: &Path, home: &Path) -> Vec<String> {
    set_home(home);
    let mut c = db::open_rw().unwrap();
    let p = project::ensure(&c, &project::locate(repo)).unwrap();
    let stats = inventory::index_inventory(&mut c, &p).unwrap();
    tsindex::index_project_with(&mut c, &p, stats.delta.as_ref()).unwrap();
    inventory::mark_indexed(&c, &p).unwrap();

    let mut q = c
        .prepare(
            "WITH symbols AS (
                 SELECT *, substr(key, length('t:' || project_id || ':') + 1) AS identity
                 FROM node WHERE kind = 'symbol' AND source = 'treesitter'
             ), snapshot(row) AS (
                 SELECT json_array('symbol', s.identity, s.path, s.name, s.line, s.end_line, s.sig, s.lang, s.stale,
                                   json_remove(s.meta, '$.pid'), parent.identity)
                 FROM symbols s LEFT JOIN symbols parent ON parent.id = json_extract(s.meta, '$.pid')
                 UNION ALL
                 SELECT json_array('ref', r.path, r.line, r.name, r.kind, r.recv, r.via, r.rtype, r.amb,
                                   CASE WHEN r.src != 0 THEN COALESCE(src.identity, '!missing') END,
                                   CASE WHEN r.dst != 0 THEN COALESCE(dst.identity, '!missing') END,
                                   sign(r.slot), slot.identity)
                 FROM ts_ref r LEFT JOIN symbols src ON src.id = r.src
                               LEFT JOIN symbols dst ON dst.id = r.dst
                               LEFT JOIN symbols slot ON slot.id = abs(r.slot)
                 UNION ALL
                 SELECT json_array('edge', src.identity, dst.identity, e.kind, e.confidence)
                 FROM edge e LEFT JOIN symbols src ON src.id = e.src
                             LEFT JOIN symbols dst ON dst.id = e.dst
                 WHERE e.source = 'treesitter'
             ) SELECT row FROM snapshot ORDER BY row",
        )
        .unwrap();
    q.query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
}

/// A sorted difference preserves multiplicity when identical references occur on one line.
fn snapshot_difference<'a>(left: &'a [String], right: &[String]) -> Vec<&'a str> {
    let mut right = right.iter().peekable();
    let mut difference = Vec::new();
    for row in left {
        while right.peek().is_some_and(|next| *next < row) {
            right.next();
        }
        if right.next_if_eq(&row).is_none() {
            difference.push(row.as_str());
        }
    }
    difference
}

struct Seeded(u64);

impl Seeded {
    fn pick(&mut self, size: usize) -> usize {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((self.0 >> 32) % size as u64) as usize
    }
}

fn git(repo: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .current_dir(repo)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["-c", "user.name=Index Test", "-c", "user.email=index-test@example.invalid", "-c", "core.hooksPath=/dev/null"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
}

fn commit_fixture(repo: &Path) {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "Update fixture", "--allow-empty"]);
}

struct Fixture {
    dir: &'static str,
    primary: &'static str,
    renamed: &'static str,
    caller: &'static str,
    caller_text: &'static str,
    definitions: [&'static str; 3],
}

impl Fixture {
    fn write_definition(&self, repo: &Path, name: &str, variant: usize) {
        std::fs::write(repo.join(self.dir).join(name), self.definitions[variant]).unwrap();
    }
}

const LANGUAGES: [Fixture; 5] = [
    Fixture {
        dir: "rust",
        primary: "tools.rs",
        renamed: "helper.rs",
        caller: "lib.rs",
        caller_text: "mod tools;\npub fn run() -> u32 { tools::count() }\n",
        definitions: ["pub fn count() -> u32 { 1 }\n", "pub fn other_count() -> u32 { 2 }\n", "\npub fn count() -> u32 { 300 }\n"],
    },
    Fixture {
        dir: "c",
        primary: "tools.c",
        renamed: "helper.c",
        caller: "main.c",
        caller_text: "int run(void) { return count(); }\n",
        definitions: ["int count(void) { return 1; }\n", "int other_count(void) { return 2; }\n", "\nint count(void) { return 300; }\n"],
    },
    Fixture {
        dir: "go",
        primary: "tools.go",
        renamed: "helper.go",
        caller: "main.go",
        caller_text: "package sample\nfunc Run() int { return Count() }\n",
        definitions: [
            "package sample\nfunc Count() int { return 1 }\n",
            "package sample\nfunc OtherCount() int { return 2 }\n",
            "package sample\n\nfunc Count() int { return 300 }\n",
        ],
    },
    Fixture {
        dir: "ts",
        primary: "tools.ts",
        renamed: "helper.ts",
        caller: "main.ts",
        caller_text: "import { count } from './tools';\nexport function run() { return count(); }\n",
        definitions: [
            "export function count() { return 1; }\n",
            "export function otherCount() { return 2; }\n",
            "\nexport function count() { return 300; }\n",
        ],
    },
    Fixture {
        dir: "python",
        primary: "tools.py",
        renamed: "helper.py",
        caller: "main.py",
        caller_text: "from tools import count\n\ndef run():\n    return count()\n",
        definitions: ["def count():\n    return 1\n", "def other_count():\n    return 2\n", "\ndef count():\n    return 300\n"],
    },
];

#[test]
fn seeded_repository_edits_match_a_full_index() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for seed in [1, 47, 7229] {
        let mut rng = Seeded(seed);
        let inc_home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        git(root, &["init", "-qb", "main"]);
        for fixture in &LANGUAGES {
            let dir = root.join(fixture.dir);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join(fixture.caller), fixture.caller_text).unwrap();
            fixture.write_definition(root, fixture.primary, 0);
        }
        std::fs::write(root.join("c/spare.c"), "int count(void) { return 4; }\n").unwrap();
        commit_fixture(root);
        git(root, &["checkout", "-qb", "alternate"]);
        for fixture in &LANGUAGES {
            fixture.write_definition(root, fixture.primary, 1);
        }
        commit_fixture(root);
        git(root, &["checkout", "-q", "main"]);

        let initial = semantic_snapshot(root, inc_home.path());
        assert!(initial.iter().any(|row| row.starts_with("[\"edge\",")));
        let mut branch = "main";
        let mut history = Vec::new();
        let mut next_checkout = 1 + rng.pick(4);
        for step in 0..20 {
            let action = if step == next_checkout {
                next_checkout += 2 + rng.pick(4);
                commit_fixture(root);
                branch = if branch == "main" { "alternate" } else { "main" };
                git(root, &["checkout", "-q", branch]);
                format!("checkout {branch}")
            } else {
                let fixture = &LANGUAGES[rng.pick(LANGUAGES.len())];
                let dir = root.join(fixture.dir);
                let (name, other) = if dir.join(fixture.renamed).exists() {
                    (fixture.renamed, fixture.primary)
                } else {
                    (fixture.primary, fixture.renamed)
                };
                let action = match (dir.join(name).exists(), rng.pick(3)) {
                    (true, 0) => {
                        std::fs::rename(dir.join(name), dir.join(other)).unwrap();
                        format!("rename {name} to {other}")
                    }
                    (true, 1) => {
                        std::fs::remove_file(dir.join(name)).unwrap();
                        format!("delete {name}")
                    }
                    _ => {
                        let current = std::fs::read(dir.join(name)).ok();
                        // Different sizes make these edits detectable even with coarse file timestamps.
                        let choices: Vec<_> = (0..fixture.definitions.len())
                            .filter(|&i| current.as_ref().is_none_or(|bytes| bytes.len() != fixture.definitions[i].len()))
                            .collect();
                        let variant = choices[rng.pick(choices.len())];
                        fixture.write_definition(root, name, variant);
                        format!("write {name} variant {variant}")
                    }
                };
                format!("{}/{branch}: {action}", fixture.dir)
            };
            history.push(action);
            let inc = semantic_snapshot(root, inc_home.path());
            let full_home = tempfile::tempdir().unwrap();
            let full = semantic_snapshot(root, full_home.path());
            if inc != full {
                let only_inc = snapshot_difference(&inc, &full);
                let only_full = snapshot_difference(&full, &inc);
                panic!("seed {seed}, step {step}, operations {history:#?}\nincremental only: {only_inc:#?}\nfull only: {only_full:#?}");
            }
        }
        set_home(inc_home.path());
    }
}

/// Go: calls through typed receivers follow edits of the type's embeds, a constructor's
/// result, a second method, a second type of the embedded name, the type's removal and an
/// import alias.
#[test]
fn go_typed_receiver_edits_match_a_full_index() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let types = "package store\n\ntype Store struct{}\n\ntype Log struct{}\n\ntype Audit struct {\n\t*Store\n}\n\nfunc New() *Store { return nil }\n";
    let put = "package store\n\nfunc (s *Store) Put(k string) {}\n";
    let svc = "package svc\n\nimport \"example.com/fx/store\"\n\nfunc F(s *store.Store) {\n\ts.Put(\"a\")\n\ta := store.Audit{}\n\ta.Put(\"b\")\n\tst := store.New()\n\tst.Put(\"c\")\n}\n";
    let embeds_log = types.replace("\t*Store\n", "\t*Log\n");
    let new_log = types.replace("func New() *Store", "func New() *Log");
    let no_store = types.replace("type Store struct{}\n", "");
    let aliased = svc.replace("import \"", "import st0 \"").replace("store.", "st0.");
    check(
        &[("go.mod", "module example.com/fx\n"), ("store/types.go", types), ("store/put.go", put), ("svc/svc.go", svc)],
        &[
            ("the embed changes", &[("store/types.go", Some(embeds_log.as_str()))]),
            ("the constructor's result changes", &[("store/types.go", Some(new_log.as_str()))]),
            (
                "a second Put appears",
                &[("store/types.go", Some(types)), ("store/log.go", Some("package store\n\nfunc (l *Log) Put(k string) {}\n"))],
            ),
            ("a second Store type appears", &[("store/dup_test.go", Some("package store_test\n\ntype Store struct{}\n"))]),
            ("the type goes away", &[("store/dup_test.go", None), ("store/types.go", Some(no_store.as_str()))]),
            ("the import gets an alias", &[("store/types.go", Some(types)), ("svc/svc.go", Some(aliased.as_str()))]),
        ],
    );
}

/// TypeScript: calls through typed receivers follow a class rename, an import source change
/// and an added overload.
#[test]
fn ts_typed_receiver_edits_match_a_full_index() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let user = "export class UserService {\n  load(id: string): string {\n    return id;\n  }\n}\n";
    let app = "import { UserService } from \"./user\";\n\nexport function f(u: UserService) {\n  return u.load(\"a\") + new UserService().load(\"b\");\n}\n";
    let renamed = user.replace("UserService", "Users");
    let other = app.replace("./user", "./other");
    check(
        &[("src/user.ts", user), ("src/other.ts", user), ("src/app.ts", app)],
        &[
            ("the class is renamed", &[("src/user.ts", Some(renamed.as_str()))]),
            ("the import source changes", &[("src/user.ts", Some(user)), ("src/app.ts", Some(other.as_str()))]),
            (
                "an overload is added",
                &[(
                    "src/other.ts",
                    Some(
                        "export class UserService {\n  load(id: string): string;\n  load(id: number): string;\n  load(id: any): string {\n    return String(id);\n  }\n}\n",
                    ),
                )],
            ),
        ],
    );
}

/// Go: two packages define `ParseRow`, equally referenced. After a comment-only edit of the first,
/// the incremental index prefers the same definition as a fresh full index.
#[test]
fn ambiguous_name_preference_matches_a_full_index() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let m1 = "package m1\n\nfunc ApplyBatch() {\n\tParseRow()\n}\n\nfunc ParseRow() {}\n";
    let m2 = "package m2\n\nfunc ApplyNode() {\n\tParseRow()\n}\n\nfunc ParseRow() {}\n";
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(repo.path().join("m1")).unwrap();
    std::fs::create_dir_all(repo.path().join("m2")).unwrap();
    std::fs::write(repo.path().join("go.mod"), "module mr\n\ngo 1.22\n").unwrap();
    std::fs::write(repo.path().join("m1/m1.go"), m1).unwrap();
    std::fs::write(repo.path().join("m2/m2.go"), m2).unwrap();
    let preferred = |home: &Path| {
        set_home(home);
        let p = index(repo.path());
        let c = db::open_ro().unwrap();
        foxdb::tscode::resolve(&c, p.id, "ParseRow").unwrap().into_iter().map(|s| s.path).collect::<Vec<_>>()
    };
    let inc_home = tempfile::tempdir().unwrap();
    preferred(inc_home.path());
    std::fs::write(repo.path().join("m1/m1.go"), format!("{m1}// edited\n")).unwrap();
    let inc = preferred(inc_home.path());
    let full_home = tempfile::tempdir().unwrap();
    let full = preferred(full_home.path());
    assert_eq!(inc, full);
}

/// Python: more same-name definitions than the resolver's candidate cap. After an edit renumbers
/// the first file's symbol, the incremental index still offers the same candidates, in the same
/// order, as a fresh full index.
#[test]
fn capped_candidates_match_a_full_index() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let body = "def target():\n    pass\n";
    let repo = tempfile::tempdir().unwrap();
    for i in 0..320 {
        std::fs::write(repo.path().join(format!("a{i:03}.py")), body).unwrap();
    }
    let candidates = |home: &Path| {
        set_home(home);
        let p = index(repo.path());
        let c = db::open_ro().unwrap();
        foxdb::tscode::resolve(&c, p.id, "target").unwrap().into_iter().map(|s| s.path).collect::<Vec<_>>()
    };
    let inc_home = tempfile::tempdir().unwrap();
    candidates(inc_home.path());
    std::fs::write(repo.path().join("a000.py"), format!("{body}# edited\n")).unwrap();
    let inc = candidates(inc_home.path());
    let full_home = tempfile::tempdir().unwrap();
    let full = candidates(full_home.path());
    assert_eq!(inc, full);
}

/// Every kind of edit that can make a C call certain or stop it from being so.
#[test]
fn c_call_proofs_match_a_full_index() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let call = "#include \"t.h\"\nint first(void) { return target(); }\n";
    check(
        &[
            ("t.h", "int target(void);\n"),
            ("t.c", "#include \"t.h\"\nint target(void) { return 1; }\n"),
            ("a.c", call),
            ("b.c", "#include \"t.h\"\nint second(void) { return target() + 1; }\n"),
            ("note.py", "def other():\n    return 1\n"),
        ],
        &[
            ("nothing", &[]),
            ("a file of another language", &[("note.py", Some("def target():\n    return 2\n"))]),
            ("a call that moved", &[("a.c", Some("#include \"t.h\"\n\nint first(void) { return target(); }\n"))]),
            ("a definition that moved", &[("t.c", Some("#include \"t.h\"\n\nint target(void) { return 3; }\n"))]),
            ("a pointer to it elsewhere", &[("c.c", Some("int target(void);\nint (*p)(void) = target;\n"))]),
            ("the pointer gone", &[("c.c", Some("int nothing(void) { return 0; }\n"))]),
            ("a second definition", &[("c.c", Some("int target(void) { return 9; }\n"))]),
            ("its file gone", &[("c.c", None)]),
            ("a macro in the header", &[("t.h", Some("#define target other\nint target(void);\n"))]),
            ("the header as before", &[("t.h", Some("int target(void);\n"))]),
            ("another prototype", &[("t.h", Some("int target(int a);\n"))]),
            ("the prototype as before", &[("t.h", Some("int target(void);\n"))]),
            ("the header gone", &[("t.h", None)]),
            ("the header back", &[("t.h", Some("int target(void);\n"))]),
            ("a new function", &[("t.c", Some("#include \"t.h\"\nint more(void) { return 1; }\nint target(void) { return more(); }\n"))]),
            ("the callers gone", &[("a.c", None), ("b.c", None)]),
            ("a caller back", &[("a.c", Some(call))]),
        ],
    );
}

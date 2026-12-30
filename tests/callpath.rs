//! `rel=path`: one chain of calls, with the source line of each.

use foxdb::{cli, db, inventory, project, tsindex};

/// A Go server: main starts it, the handler is an interface, and a test calls the end directly.
const FILES: &[(&str, &str)] = &[
    ("go.mod", "module shop\n\ngo 1.22\n"),
    ("main.go", "package main\n\nimport \"shop/web\"\n\nfunc main() {\n\tweb.Serve()\n}\n"),
    (
        "web/web.go",
        "package web\n\ntype Handler interface {\n\tHandle(n int) int\n}\n\ntype cart struct{}\n\nfunc (c *cart) Handle(n int) int {\n\treturn total(n)\n}\n\nfunc Serve() {\n\tvar h Handler = &cart{}\n\tdispatch(h)\n}\n\nfunc dispatch(h Handler) {\n\th.Handle(1)\n}\n",
    ),
    (
        "web/total.go",
        "package web\n\nfunc total(n int) int {\n\treturn tax(n)\n}\n\nfunc tax(n int) int {\n\treturn n\n}\n\nfunc lonely() {}\n",
    ),
    ("web/total_test.go", "package web\n\nimport \"testing\"\n\nfunc TestTax(t *testing.T) {\n\ttax(1)\n}\n"),
];

#[test]
fn a_path_shows_each_call_through_an_interface_up_to_an_entry_point() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    // SAFETY: the only test of this binary.
    unsafe { std::env::set_var("FOXDB_HOME", home.path()) };
    for (path, text) in FILES {
        let file = repo.path().join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }
    let mut c = db::open_rw().unwrap();
    let p = project::ensure(&c, &project::locate(repo.path())).unwrap();
    inventory::index_project(&mut c, &p).unwrap();
    tsindex::index_project(&mut c, &p).unwrap();
    let path = |args: &[&str]| {
        let args = ["code"].iter().chain(args).chain(&["--rel", "path", "--budget", "2000"]).map(|s| s.to_string());
        cli::code(&cli::parse(args.collect()).unwrap(), repo.path(), None).unwrap()
    };
    let in_order = |out: &str, parts: &[&str]| {
        let mut rest = out;
        for part in parts {
            let at = rest.find(part).unwrap_or_else(|| panic!("{part} is missing or out of order:\n{out}"));
            rest = &rest[at + part.len()..];
        }
    };
    let whole = [
        "function main  main.go:5",
        "main.go:6 | web.Serve()",
        "function Serve",
        "web/web.go:15 | dispatch(h)",
        "function dispatch",
        "web/web.go:19 | h.Handle(1)",
        "Handler.Handle",
        "cart.Handle",
        "may run here",
        "web/web.go:10 | return total(n)",
        "function total",
        "web/total.go:4 | return tax(n)",
        "function tax",
    ];
    let out = path(&["main", "--to", "tax"]);
    assert!(out.starts_with("path from main to tax: 6 steps"), "{out}");
    in_order(&out, &whole);
    let out = path(&["tax"]);
    assert!(out.starts_with("path to tax from an entry point: 6 steps") && !out.contains("TestTax"), "{out}");
    in_order(&out, &whole);
    let out = path(&["tax", "--to", "main"]);
    assert!(out.starts_with("no path the way asked; the other way: path from main to tax"), "{out}");
    assert!(path(&["TestTax", "--to", "tax"]).contains("web/total_test.go:6 | tax(1)"));
    assert!(path(&["main", "--to", "lonely"]).starts_with("no path between"));
    assert!(path(&["lonely"]).contains("nothing in the index calls it"));
    assert!(path(&["main", "--to", "absent"]).starts_with("no function matches \"absent\""));
}

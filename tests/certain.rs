//! A call is certain only when the source proves its target.

use foxdb::{code, db, inventory, project, tsindex};

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The lines of `file` whose call of `symbol` is certain. `!` in a source line marks a call that
/// must be certain, `?` one that must not be. `path:name` names one of several definitions.
fn check(symbol: &str, files: &[(&str, &str)]) {
    let mut want = vec![];
    for (path, text) in files {
        for (i, l) in text.lines().enumerate() {
            if l.contains("/*!*/") {
                want.push(format!("{}:{}", path.rsplit('/').next().unwrap(), i + 1));
            }
        }
    }
    want.sort();
    let (got, out) = certain_lines(&[symbol], files);
    assert_eq!(got, want, "certain callers of {symbol}\n{out}");
}

/// The `file:line` of every certain call of `symbols`, and what fox printed.
fn certain_lines(symbols: &[&str], files: &[(&str, &str)]) -> (Vec<String>, String) {
    certain_rows("callers", symbols, files)
}

fn certain_rows(rel: &str, symbols: &[&str], files: &[(&str, &str)]) -> (Vec<String>, String) {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    // SAFETY: every test of this binary goes through SERIAL.
    unsafe { std::env::set_var("FOXDB_HOME", home.path()) };
    let repo = tempfile::tempdir().unwrap();
    for (path, text) in files {
        let f = repo.path().join(path);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, text.replace("/*!*/", "").replace("/*?*/", "")).unwrap();
    }
    let mut c = db::open_rw().unwrap();
    let p = project::ensure(&c, &project::locate(repo.path())).unwrap();
    inventory::index_project(&mut c, &p).unwrap();
    tsindex::index_project(&mut c, &p).unwrap();
    let (mut got, mut all) = (vec![], String::new());
    for symbol in symbols {
        let handle = symbol.rsplit_once(':').map(|(path, name)| {
            let id: i64 =
                c.query_row("SELECT id FROM node WHERE kind = 'symbol' AND path = ?1 AND name = ?2", [path, name], |r| r.get(0)).unwrap();
            format!("c:{id:x}")
        });
        let out = code::run(
            &c,
            &p,
            handle.as_deref().unwrap_or(symbol),
            &code::CodeOpts { rel, depth: 1, budget: 20000, cursor: 0, fallback: false },
        )
        .unwrap();
        assert!(out.contains(&format!("{rel} of ")), "{out}");
        let mut file = "";
        for l in out.lines() {
            if let Some(site) = l.strip_prefix("  :") {
                if !site.contains("guess") && !site.contains(" only definition") {
                    got.push(format!("{file}:{}", site.split_whitespace().next().unwrap()));
                }
            } else if let Some((f, _)) = l.split_once(" (") {
                file = f.trim();
            } else if rel == "impact" && l.ends_with(".py") {
                file = l.trim();
            }
        }
        all += &out;
    }
    got.sort();
    (got, all)
}

#[test]
fn java() {
    check(
        "Foo.leaf",
        &[
            (
                "p/Foo.java",
                "package p;\nclass Foo {\n  Foo leaf() { return this; }\n  void own() { leaf(); } /*!*/\n  void self() { this.leaf(); } /*!*/\n}\n",
            ),
            ("p/Kid.java", "package p;\nclass Kid extends Foo {\n  void up() { leaf(); } /*!*/\n  void sup() { super.leaf(); } /*!*/\n}\n"),
            (
                "p/Use.java",
                "package p;\nclass Use<T> {\n  private Foo field; private T t; Object any;\n  void a(Foo x) { x.leaf(); } /*!*/\n  void b(Object x) { x.leaf(); } /*?*/\n  void c() { Foo x = make(); x.leaf(); } /*!*/\n  void d() { var x = new Foo(); x.leaf(); } /*!*/\n  void e() { var x = make(); x.leaf(); } /*?*/\n  void f() { field.leaf(); } /*!*/\n  void g() { this.field.leaf(); } /*!*/\n  void h(Object field) { field.leaf(); } /*?*/\n  void i() { new Foo().leaf(); } /*!*/\n  void j() { Foo.leaf(); } /*!*/\n  void k(Foo[] x) { x.leaf(); } /*?*/\n  void l(java.util.List<Foo> x) { x.forEach(y -> y.leaf()); } /*?*/\n  void m() { make().leaf(); } /*?*/\n  void n() { t.leaf(); } /*?*/\n  void o(Object x) { ((Foo) x).leaf(); } /*!*/\n  void q(Kid x) { x.leaf(); } /*!*/\n  void r(Object x) { if (x instanceof Foo y) { y.leaf(); } } /*!*/\n  void s() { leaf(); } /*?*/\n}\n",
            ),
            ("q/Far.java", "package q;\nimport lib.Foo;\nclass Far {\n  void a(Foo x) { x.leaf(); } /*?*/\n}\n"),
            ("q/Near.java", "package q;\nimport p.Foo;\nclass Near {\n  void a(Foo x) { x.leaf(); } /*!*/\n}\n"),
            ("q/None.java", "package q;\nclass None {\n  void a(Foo x) { x.leaf(); } /*?*/\n}\n"),
        ],
    );
}

#[test]
fn an_overload_is_a_guess() {
    check(
        "Foo.leaf",
        &[(
            "p/Foo.java",
            "package p;\nclass Foo {\n  void leaf(String a) { }\n  void leaf(int a) { }\n  void own() { leaf(1); } /*?*/\n}\n",
        )],
    );
}

#[test]
fn an_anonymous_class_hides_the_methods_around_it() {
    check(
        "Use.leaf",
        &[(
            "p/Use.java",
            "package p;\nimport lib.Task;\nclass Use {\n  void leaf() { }\n  interface Own { void run(); }\n  void a() {\n    new Task() { public void run() {\n      leaf(); /*?*/\n    } };\n    new Own() { public void run() {\n      leaf(); /*!*/\n    } };\n    Runnable r = () -> leaf(); /*!*/\n  }\n}\n",
        )],
    );
}

#[test]
fn kotlin() {
    check(
        "Foo.leaf",
        &[
            (
                "p/Foo.kt",
                "package p\nopen class Foo {\n  fun leaf() = this\n  fun own() { leaf() } /*!*/\n  fun self() { this.leaf() } /*!*/\n}\n",
            ),
            ("p/Kid.kt", "package p\nclass Kid : Foo() {\n  fun up() { leaf() } /*!*/\n}\n"),
            (
                "p/Use.kt",
                "package p\nclass Use<T>(private val field: Foo, val any: Any, val t: T) {\n  private val made = Foo()\n  fun a(x: Foo) { x.leaf() } /*!*/\n  fun b(x: Any) { x.leaf() } /*?*/\n  fun c(x: Foo?) { x?.leaf() } /*!*/\n  fun d() { val x = Foo(); x.leaf() } /*!*/\n  fun e() { val x = make(); x.leaf() } /*?*/\n  fun f() { field.leaf() } /*!*/\n  fun g() { this.made.leaf() } /*!*/\n  fun h(l: List<Foo>) { l.forEach { it.leaf() } } /*?*/\n  fun i(field: Any) { field.leaf() } /*?*/\n  fun j() { Foo().leaf() } /*!*/\n  fun k() { t.leaf() } /*?*/\n  fun l(x: Foo) { x.apply { leaf() } } /*?*/\n  fun m(x: Kid) { x.leaf() } /*!*/\n  fun n() { leaf() } /*?*/\n}\nfun Foo.ext() { leaf() } /*!*/\n",
            ),
        ],
    );
}

#[test]
fn csharp() {
    check(
        "Foo.Leaf",
        &[
            (
                "a/Foo.cs",
                "namespace N {\nclass Foo {\n  public Foo Leaf() { return this; }\n  void Own() { Leaf(); } /*!*/\n  void Self() { this.Leaf(); } /*!*/\n}\n}\n",
            ),
            ("a/Kid.cs", "namespace N;\nclass Kid : Foo {\n  void Up() { Leaf(); } /*!*/\n  void Sup() { base.Leaf(); } /*!*/\n}\n"),
            (
                "a/Use.cs",
                "using System;\nnamespace N.Sub {\nclass Use<T> {\n  private Foo field; T t; public Foo Prop { get; set; }\n  void A(Foo x) { x.Leaf(); } /*!*/\n  void B(object x) { x.Leaf(); } /*?*/\n  void C() { var x = new Foo(); x.Leaf(); } /*!*/\n  void D() { var x = Make(); x.Leaf(); } /*?*/\n  void E() { field.Leaf(); } /*!*/\n  void F() { this.Prop.Leaf(); } /*!*/\n  void G(dynamic field) { field.Leaf(); } /*?*/\n  void H() { new Foo().Leaf(); } /*!*/\n  void I() { Foo.Leaf(); } /*!*/\n  void J(Foo x) { x?.Leaf(); } /*!*/\n  void K() { t.Leaf(); } /*?*/\n  void L(object x) { (x as Foo).Leaf(); } /*!*/\n  void M(object x) { if (x is Foo y) { y.Leaf(); } } /*!*/\n  void P() { foreach (var x in All()) { x.Leaf(); } } /*?*/\n  void Q(Kid x) { x.Leaf(); } /*!*/\n  void R() { Leaf(); } /*?*/\n}\n}\n",
            ),
            ("b/Far.cs", "using Lib;\nclass Far {\n  void A(Foo x) { x.Leaf(); } /*?*/\n}\n"),
            ("b/Near.cs", "using N;\nclass Near {\n  void A(Foo x) { x.Leaf(); } /*!*/\n}\n"),
        ],
    );
}

#[test]
fn swift() {
    check(
        "Foo.leaf",
        &[
            (
                "S/Foo.swift",
                "class Foo {\n  func leaf() -> Foo { self }\n  func own() { leaf() } /*!*/\n  func me() { self.leaf() } /*!*/\n}\n",
            ),
            ("S/Kid.swift", "class Kid: Foo {\n  func up() { leaf() } /*!*/\n}\nextension Foo {\n  func more() { leaf() } /*!*/\n}\n"),
            (
                "S/Use.swift",
                "class Use<T> {\n  private let field: Foo\n  let made = Foo()\n  var t: T\n  func a(x: Foo) { x.leaf() } /*!*/\n  func b(x: Any) { x.leaf() } /*?*/\n  func c(with x: Foo?) { x?.leaf() } /*!*/\n  func d() { let x = Foo(); x.leaf() } /*!*/\n  func e() { let x = make(); x.leaf() } /*?*/\n  func f() { field.leaf() } /*!*/\n  func g() { self.made.leaf() } /*!*/\n  func h(l: [Foo]) { l.forEach { $0.leaf() } } /*?*/\n  func i(field: Any) { field.leaf() } /*?*/\n  func j() { Foo().leaf() } /*!*/\n  func k() { Foo.leaf() } /*!*/\n  func l() { t.leaf() } /*?*/\n  func m() { if let made = other() { made.leaf() } } /*?*/\n  func n(x: Kid) { x.leaf() } /*!*/\n  func o() { leaf() } /*?*/\n}\n",
            ),
        ],
    );
}

#[test]
fn swift_free_function() {
    check(
        "leaf",
        &[
            ("S/Leaf.swift", "func leaf() {}\nfunc near() { leaf() } /*!*/\n"),
            (
                "S/Use.swift",
                "class Use {\n  func a() { leaf() } /*!*/\n  func b(x: Any) { x.leaf() } /*?*/\n}\nlet top: Void = leaf() /*!*/\n",
            ),
        ],
    );
}

#[test]
fn dart() {
    check(
        "Foo.leaf",
        &[
            (
                "lib/foo.dart",
                "class Foo {\n  Foo leaf() => this;\n  void own() { leaf(); } /*!*/\n  void self() { this.leaf(); } /*!*/\n}\n",
            ),
            ("lib/all.dart", "export 'foo.dart';\n"),
            (
                "lib/use.dart",
                "import 'all.dart';\nclass Kid extends Foo {\n  void up() { leaf(); } /*!*/\n}\nclass Use<T> {\n  final Foo field; T t; final made = Foo();\n  void a(Foo x) { x.leaf(); } /*!*/\n  void b(dynamic x) { x.leaf(); } /*?*/\n  void c() { var x = Foo(); x.leaf(); } /*!*/\n  void d() { var x = make(); x.leaf(); } /*?*/\n  void e() { field.leaf(); } /*!*/\n  void f() { this.made.leaf(); } /*!*/\n  void g(List<Foo> l) { l.forEach((x) => x.leaf()); } /*?*/\n  void h(dynamic field) { field.leaf(); } /*?*/\n  void i() { Foo().leaf(); } /*!*/\n  void j() { Foo.leaf(); } /*!*/\n  void k(Foo x) { x..leaf(); } /*!*/\n  void l() { t.leaf(); } /*?*/\n  void m(Foo x) { x.leaf<int>(); } /*!*/\n  void n() { leaf(); } /*?*/\n}\n",
            ),
            ("lib/far.dart", "import 'package:other/foo.dart';\nvoid far(Foo x) { x.leaf(); } /*?*/\n"),
        ],
    );
}

#[test]
fn php() {
    check(
        "Foo.leaf",
        &[
            (
                "a/Foo.php",
                "<?php\nnamespace N;\nclass Foo {\n  function leaf() { return $this; }\n  function own() { $this->leaf(); } /*!*/\n  function st() { self::leaf(); } /*!*/\n}\n",
            ),
            (
                "a/Use.php",
                "<?php\nnamespace N;\nclass Kid extends Foo {\n  function up() { $this->leaf(); } /*!*/\n  function sup() { parent::leaf(); } /*!*/\n}\nclass Use1 {\n  private Foo $field; private $any;\n  function __construct(private ?Foo $promoted) {}\n  function a(Foo $x) { $x->leaf(); } /*!*/\n  function b($x) { $x->leaf(); } /*?*/\n  function c() { $x = new Foo(); $x->leaf(); } /*!*/\n  function d() { $x = make(); $x->leaf(); } /*?*/\n  function e() { $this->field->leaf(); } /*!*/\n  function f() { $this->promoted->leaf(); } /*!*/\n  function g() { $this->any->leaf(); } /*?*/\n  function h() { (new Foo())->leaf(); } /*!*/\n  function i() { Foo::leaf(); } /*!*/\n  function j(Foo $x) { $x = other(); $x->leaf(); } /*?*/\n  function k(Foo|Bar $x) { $x->leaf(); } /*?*/\n  function l($xs) { foreach ($xs as $x) { $x->leaf(); } } /*?*/\n  function m() { leaf(); } /*?*/\n}\n",
            ),
            ("b/Far.php", "<?php\nnamespace M;\nuse Lib\\Foo;\nfunction far(Foo $x) { $x->leaf(); } /*?*/\n"),
            ("b/Near.php", "<?php\nnamespace M;\nuse N\\Foo as F;\nfunction near(F $x) { $x->leaf(); } /*!*/\n"),
        ],
    );
}

#[test]
fn ruby() {
    check(
        "Foo.leaf",
        &[
            (
                "lib/foo.rb",
                "class Foo\n  def leaf; self; end\n  def own; leaf(); end /*!*/\n  def me; self.leaf(); end /*!*/\nend\n"
                    .replace("/*", "#/*")
                    .leak(),
            ),
            (
                "lib/use.rb",
                "class Kid < Foo\n  def up; leaf(); end #/*!*/\nend\nclass Use\n  def a(x); x.leaf(); end #/*?*/\n  def b; x = Foo.new; x.leaf(); end #/*!*/\n  def c; x = make; x.leaf(); end #/*?*/\n  def d; x = Foo.new; x = other; x.leaf(); end #/*?*/\n  def e; Foo.new.leaf(); end #/*!*/\n  def f; Foo.leaf(); end #/*!*/\n  def g(l); l.each { |x| x.leaf() }; end #/*?*/\n  def h; leaf(); end #/*?*/\nend\n",
            ),
        ],
    );
}

#[test]
fn a_ruby_block_may_change_self() {
    check(
        "Use.leaf",
        &[(
            "use.rb",
            "class Use\n  def leaf; end\n  def a; app { leaf() }; end #/*?*/\n  def b(l); l.each { |x| leaf() }; end #/*!*/\nend\n",
        )],
    );
}

#[test]
fn scala() {
    check(
        "Foo.leaf",
        &[
            (
                "p/Foo.scala",
                "package p\nclass Foo {\n  def leaf(): Foo = this\n  def own() = { leaf() } /*!*/\n  def self() = { this.leaf() } /*!*/\n}\n",
            ),
            (
                "p/Use.scala",
                "package p\nclass Kid extends Foo {\n  def up() = { leaf() } /*!*/\n}\nclass Use[T](val field: Foo, t: T) {\n  def a(x: Foo) = { x.leaf() } /*!*/\n  def b(x: Any) = { x.leaf() } /*?*/\n  def c() = { val x = new Foo; x.leaf() } /*!*/\n  def d() = { val x = make(); x.leaf() } /*?*/\n  def e() = { field.leaf() } /*!*/\n  def f(l: List[Foo]) = { l.map(x => x.leaf()) } /*?*/\n  def g() = { new Foo().leaf() } /*!*/\n  def h() = { t.leaf() } /*?*/\n  def i() = { leaf() } /*?*/\n}\n",
            ),
        ],
    );
}

#[test]
fn objective_c() {
    check(
        "Foo.leaf",
        &[
            ("Foo.m", "@implementation Foo\n- (void)leaf { }\n- (void)own { [self leaf]; } /*!*/\n@end\n"),
            (
                "Use.m",
                "@implementation Use { Foo *_field; }\n- (void)a:(Foo *)x { [x leaf]; } /*!*/\n- (void)b:(id)x { [x leaf]; } /*?*/\n- (void)c { Foo *x = [Foo new]; [x leaf]; } /*!*/\n- (void)d { id x = [self make]; [x leaf]; } /*?*/\n- (void)e { [_field leaf]; } /*!*/\n- (void)f { [Foo leaf]; } /*!*/\n- (void)g { [[Foo alloc] leaf]; } /*!*/\n@end\n",
            ),
        ],
    );
}

#[test]
fn lua() {
    check(
        "leaf",
        &[
            (
                "lib/foo.lua",
                "local M = {}\nfunction M.leaf(a) end\nfunction M:own() self:leaf() end --/*!*/\nfunction M.other() M.leaf(1) end --/*!*/\nfunction M.bad(x) x.leaf(1) end --/*?*/\nfunction M.bare() leaf(1) end --/*?*/\nreturn M\n",
            ),
            (
                "use.lua",
                "local foo = require('lib.foo')\nlocal function a() foo.leaf(1) end --/*!*/\nlocal function b(x) x:leaf() end --/*?*/\n",
            ),
        ],
    );
}

#[test]
fn go() {
    let fill = "package a\n\ntype Foo struct{}\n\nfunc (f *Foo) Leaf() {}\n\ntype Box struct {\n\tfoo   *Foo\n\tother Other\n}\n";
    check(
        "Foo.Leaf",
        &[
            ("go.mod", "module example.com/m\n"),
            ("a/a.go", fill),
            (
                "a/use.go",
                "package a\n\nfunc (b *Box) one() { b.foo.Leaf() } /*!*/\nfunc (b *Box) two() { b.other.Leaf() } /*?*/\nfunc three(f *Foo) { f.Leaf() } /*!*/\nfunc four() { make().Leaf() } /*?*/\nfunc five(b *Box) { b.foo.next.Leaf() } /*?*/\n",
            ),
        ],
    );
}

#[test]
fn the_number_of_arguments_picks_an_overload() {
    check(
        "Foo.leaf",
        &[(
            "p/Foo.java",
            "package p;\nclass Foo {\n  void leaf(int a) { }\n  void own() { leaf(1); } /*!*/\n  void two() { leaf(1, 2); } /*?*/\n  void leaf(int a, int b) { }\n  void one(Foo x) { x.leaf(1); } /*!*/\n}\n",
        )],
    );
    check(
        "Foo.leaf",
        &[(
            "p/Foo.kt",
            "package p\nclass Foo {\n  fun leaf(a: Int, b: Int = 1) { }\n  fun leaf(a: Int, b: Int, c: Int) { }\n  fun a() { leaf(1) } /*!*/\n  fun b() { leaf(1, 2) } /*!*/\n  fun c() { leaf(1, 2, 3) } /*?*/\n}\n",
        )],
    );
}

#[test]
fn a_ruby_definition_or_another_object_is_no_own_call() {
    check(
        "Foo.leaf?",
        &[("foo.rb", "class Foo\n  def leaf?(a)\n    super || other.leaf?(a) #/*?*/\n  end\n  def b; leaf?(1); end #/*!*/\nend\n")],
    );
}

#[test]
fn a_swift_type_nested_elsewhere_does_not_hide_a_type() {
    check(
        "Done.leaf",
        &[
            ("Done.swift", "class Done {\n  func leaf() { }\n}\n"),
            ("Request.swift", "class Request {\n  struct Done { }\n}\n"),
            ("Use.swift", "func use(x: Done) { x.leaf() } /*!*/\n"),
            ("More.swift", "extension Request {\n  func use(x: Done) { x.leaf() } /*?*/\n}\n"),
        ],
    );
}

#[test]
fn an_unknown_receiver_is_a_guess_in_the_other_languages() {
    check(
        "Foo.leaf",
        &[
            ("src/lib.rs", "mod foo;\nmod user;\n"),
            ("src/foo.rs", "pub struct Foo;\nimpl Foo {\n    pub fn leaf(&self) {}\n    fn own(&self) { self.leaf() } /*!*/\n}\n"),
            (
                "src/user.rs",
                "fn a(o: impl Fn() -> u8) { other(o).leaf(); } /*?*/\nfn b() { let o = other(1); o.leaf(); } /*?*/\nfn c(o: &crate::foo::Foo) { crate::foo::Foo::leaf(o); } /*!*/\n",
            ),
        ],
    );
    check("Foo.leaf", &[("foo.py", "class Foo:\n    def leaf(self):\n        pass\n"), ("use.py", "def a(o):\n    o.leaf() #/*?*/\n")]);
    check("Foo.leaf", &[("foo.ts", "export class Foo {\n  leaf() {}\n}\n"), ("use.ts", "export function a(o: any) { o.leaf(); } /*?*/\n")]);
    check("Foo.leaf", &[("foo.js", "export class Foo {\n  leaf() {}\n}\n"), ("use.js", "export function a(o) { o.leaf(); } /*?*/\n")]);
    check(
        "Foo.leaf",
        &[
            ("foo.hpp", "class Foo {\n public:\n  void leaf() {}\n};\n"),
            (
                "use.cpp",
                "#include \"foo.hpp\"\ntemplate <class T> void a(T o) { o.leaf(); } /*?*/\nvoid b() { auto o = other(); o.leaf(); } /*?*/\n",
            ),
        ],
    );
}

#[test]
fn a_variable_of_the_name_hides_the_method() {
    check(
        "Foo.leaf",
        &[(
            "S/Foo.swift",
            "class Foo {\n  var other: Int = 0\n  func leaf() {}\n  func a(leaf: () -> Void) { leaf() } /*?*/\n  func b() { let leaf = { 1 }; leaf() } /*?*/\n  func c() { let other = 1; leaf() } /*!*/\n}\n",
        )],
    );
    check("Foo.leaf", &[("S/Foo.swift", "class Foo {\n  var leaf: ((Int) -> Void)?\n  func leaf(_ a: Int) { leaf?(a) } /*?*/\n}\n")]);
    check(
        "Foo.leaf",
        &[(
            "p/Foo.kt",
            "class Foo {\n  fun leaf(): Foo = this\n  fun a(leaf: () -> Unit) { leaf() } /*?*/\n  fun b() { val leaf = { 1 }; leaf() } /*?*/\n  fun c() { val leaf = leaf() } /*!*/\n  fun e() { when (val leaf = leaf()) { else -> 1 } } /*!*/\n  fun d(leaf: Int) { leaf() } /*!*/\n}\n",
        )],
    );
    check(
        "Foo.Leaf",
        &[(
            "Foo.cs",
            "class Foo {\n  void Leaf() { }\n  void A(System.Action Leaf) { Leaf(); } /*?*/\n  void B(int x) { Leaf(); } /*!*/\n}\n",
        )],
    );
    check(
        "Foo.leaf",
        &[(
            "lib/foo.dart",
            "class Foo {\n  void leaf() {}\n  void a(void Function() leaf) { leaf(); } /*?*/\n  void b(int x) { leaf(); } /*!*/\n}\n",
        )],
    );
    check(
        "Foo.leaf",
        &[(
            "Foo.scala",
            "class Foo {\n  def leaf(): Int = 1\n  def a(leaf: () => Int): Int = leaf() /*?*/\n  def b(x: Int): Int = leaf() /*!*/\n  def c(): Int = { val leaf = () => 2; leaf() } /*?*/\n}\n",
        )],
    );
    check("leaf", &[("lib/a.dart", "final leaf = make<void Function()>();\nclass A {\n  void a() { leaf(); } /*!*/\n}\n")]);
}

const TS_CLEAN: &str = "const SLASH = /\\//g;\nexport function clean(url: string) { return url.replace(SLASH, '\\n'); }\n";

/// `clean` called through a relative import, in a project with `configs` for `tsc`.
fn ts_config(certain: bool, configs: &[(&str, &str)]) {
    let mark = if certain { "/*!*/" } else { "/*?*/" };
    let app = format!("import {{ clean }} from './util';\nclean('a'); {mark}\n");
    let mut files = vec![("src/node/util.ts", TS_CLEAN), ("src/node/app.ts", &app)];
    files.extend(configs);
    check("clean", &files);
}

#[test]
fn a_typescript_config_that_leaves_relative_imports_alone_keeps_calls_certain() {
    ts_config(
        true,
        &[
            ("tsconfig.base.json", "\u{feff}{ \"compilerOptions\": { \"strict\": true, }, }\n"),
            (
                "src/node/tsconfig.json",
                "{\n  // the base\n  \"extends\": \"../../tsconfig.base\",\n  \"compilerOptions\": {\n    /* \"rootDirs\": [] */\n    \"baseUrl\": \".\",\n    \"paths\": { \"tool/*\": [\"../tool/*\"], \"url\": [\"https://x//y\"], },\n  },\n}\n",
            ),
        ],
    );
    ts_config(true, &[("tsconfig.json", r#"{"extends": ["./a.json", "./b.json"]}"#), ("a.json", "{}"), ("b.json", "{}")]);
    ts_config(
        true,
        &[
            ("tsconfig.json", r#"{"extends": "@conf/strict"}"#),
            ("node_modules/@conf/strict/tsconfig.json", r#"{"compilerOptions":{"strict":true}}"#),
        ],
    );
    ts_config(
        true,
        &[
            ("tsconfig.json", r#"{"extends": ["conf", "other/base"]}"#),
            ("node_modules/conf/package.json", r#"{"tsconfig": "./strict.json"}"#),
            ("node_modules/conf/strict.json", "{}"),
            ("node_modules/other/package.json", r#"{"exports": {"./base": "./real.json"}}"#),
            ("node_modules/other/real.json", "{}"),
        ],
    );
    ts_config(
        true,
        &[("tsconfig.json", r#"{"files": [], "references": [{"path": "./app"}]}"#), ("app/tsconfig.json", r#"{"compilerOptions":{}}"#)],
    );
}

#[test]
fn a_typescript_config_that_can_move_a_relative_import_keeps_calls_guesses() {
    let roots = r#"{"compilerOptions":{"rootDirs":["src","gen"]}}"#;
    let cases: &[&[(&str, &str)]] = &[
        &[("tsconfig.json", r#"{"extends": "./base.json"}"#), ("base.json", roots)],
        &[("tsconfig.json", r#"{"extends": ["./a.json", "./base.json"]}"#), ("a.json", "{}"), ("base.json", roots)],
        &[("tsconfig.json", r#"{"extends": "./base.json"}"#), ("base.json", r#"{"compilerOptions":{"moduleSuffixes":[".ios",""]}}"#)],
        &[("tsconfig.json", r#"{"extends": "@conf/strict"}"#), ("node_modules/@conf/strict/tsconfig.json", roots)],
        &[("tsconfig.json", r#"{"files": [], "references": [{"path": "./tsconfig.app.json"}]}"#), ("tsconfig.app.json", roots)],
        // The package says which file its name leads to.
        &[
            ("tsconfig.json", r#"{"extends": "@conf/strict"}"#),
            ("node_modules/@conf/strict/package.json", r#"{"tsconfig": "strict.json"}"#),
            ("node_modules/@conf/strict/tsconfig.json", "{}"),
            ("node_modules/@conf/strict/strict.json", roots),
        ],
        &[
            ("tsconfig.json", r#"{"extends": "conf/base"}"#),
            ("node_modules/conf/package.json", r#"{"exports": {"./base": "./real.json"}}"#),
            ("node_modules/conf/base.json", "{}"),
            ("node_modules/conf/real.json", roots),
        ],
        &[
            ("tsconfig.json", r#"{"extends": "conf/base"}"#),
            ("node_modules/conf/package.json", r#"{"exports": {"./*": {"import": "./real/*.json"}}}"#),
            ("node_modules/conf/base.json", "{}"),
        ],
        &[("tsconfig.json", r#"{"compilerOptions":{"paths":{"./util":["./other"]}}}"#)],
        // Settings fox cannot read.
        &[("tsconfig.json", r#"{"extends": "./missing.json"}"#)],
        &[("tsconfig.json", r#"{"extends": "@conf/missing"}"#)],
        &[("tsconfig.json", r#"{"extends": "../outside.json"}"#)],
        &[("tsconfig.json", r#"{"extends": "./loop.json"}"#), ("loop.json", r#"{"extends": "./tsconfig.json"}"#)],
        &[("tsconfig.json", "{ \"extends\": ")],
        &[("tsconfig.json", r#"{"extends": 4}"#)],
        &[("tsconfig.json", r#"{"compilerOptions":{"paths":4}}"#)],
    ];
    for configs in cases {
        ts_config(false, configs);
    }
}

#[test]
fn a_typescript_import_that_is_also_used_as_a_value_keeps_its_calls_certain() {
    check(
        "clean",
        &[
            (
                "util.ts",
                "import { later } from './app';\nexport function clean(url: string) { later(); return url; }\nexport const all = [clean];\n",
            ),
            (
                "app.ts",
                "import { clean } from './util';\nconst re = /\\d+/;\ntype T = typeof clean;\nexport function later() {}\nclean('a'); /*!*/\n['b'].map(clean);\nexport const table = { clean, other: clean, 'clean': 1 };\nconst name = 'clean';\ntable.clean('c');\nexport { clean };\n",
            ),
            ("alias.ts", "import { clean as tidy } from './util';\nfunction clean2(clean: any) { clean('a'); /*?*/ }\ntidy('a'); /*!*/\n"),
        ],
    );
}

#[test]
fn a_function_of_an_ecmascript_module_is_certain_without_an_export() {
    check("tidy", &[("a.ts", "function tidy() {}\nexport const x = [tidy];\ntidy(); /*!*/\nfunction f() { tidy(); /*!*/ }\n")]);
    // Classic scripts share one global scope.
    check("tidy", &[("a.js", "function tidy() {}\ntidy(); /*?*/\n"), ("b.js", "tidy = function () {};\n")]);
}

#[test]
fn a_typescript_name_that_something_else_can_bind_is_a_guess() {
    let shadows = [
        "function f(clean: any) { clean('a'); } /*?*/",
        "function f() { const clean = (s: string) => s; clean('a'); } /*?*/",
        "function f({ clean }: any) { clean('a'); } /*?*/",
        "function f({ a: clean }: any) { clean('a'); } /*?*/",
        "function f([clean]: any) { clean('a'); } /*?*/",
        "function f(...clean: any) { clean('a'); } /*?*/",
        "function f({ clean = null }: any) { clean('a'); } /*?*/",
        "function f() { function clean(s: string) {} clean('a'); } /*?*/",
        "function f() { class clean {} clean('a'); } /*?*/",
        "function f(xs: any) { for (const clean of xs) clean('a'); } /*?*/",
        "function f() { try {} catch (clean: any) { clean('a'); } } /*?*/",
        "const f = (clean: any) => clean('a'); /*?*/",
        "const f = function clean() { clean('a'); }; /*?*/",
        "namespace N { export function clean(s: string) {} clean('a'); } /*?*/",
        "namespace N { export enum clean { a } (clean as any)('a'); clean('a'); } /*?*/",
        "namespace N { import clean = M.clean; clean('a'); } /*?*/",
        "function f(cl\\u0065an: any) { clean('a'); } /*?*/",
        "eval('var x'); clean('a'); /*?*/",
        // Test tools that put another module in the place of the import.
        "vi.mock('./util'); clean('a'); /*?*/",
        "jest.doMock('./util', () => ({})); clean('a'); /*?*/",
        "jest.unstable_mockModule('./util', () => ({})); clean('a'); /*?*/",
        "mock.module('./util', {}); clean('a'); /*?*/",
        "import * as util from './util'; vi.spyOn(util, 'clean'); clean('a'); /*?*/",
        "import * as util from './util'; vi.spyOn(util as any, 'clean'); clean('a'); /*?*/",
        "const util = require('./util'); jest.spyOn(util, 'clean'); clean('a'); /*?*/",
        "const util = await import('./util'); vi.spyOn(util, 'clean'); clean('a'); /*?*/",
        "const { spyOn } = jest; spyOn(util, 'clean'); clean('a'); /*?*/",
        "const { spyOn: watch } = jest; watch(util, 'clean'); clean('a'); /*?*/",
        "function f(util: any, name: any) { vi.spyOn(util, name); } clean('a'); /*?*/",
        "sinon.stub(util, 'clean'); clean('a'); /*?*/",
        "jest['mock']('./util', () => ({})); clean('a'); /*?*/",
        "const { mock } = jest; mock('./util', () => ({})); clean('a'); /*?*/",
        "const { mock: put } = jest; put('./util', () => ({})); clean('a'); /*?*/",
        "import { mock as put } from 'vitest'; put('./util', () => ({})); clean('a'); /*?*/",
        "const put = vi.mock; put('./util', () => ({})); clean('a'); /*?*/",
        "jest.useFakeTimers().mock('./util', () => ({})); clean('a'); /*?*/",
        "enum E { clean = 1, other = clean('a') } /*?*/",
    ];
    for body in shadows {
        check("util.ts:clean", &[("util.ts", TS_CLEAN), ("app.ts", &format!("import {{ clean }} from './util';\n{body}\n"))]);
    }
    let writes = [
        "clean = other;",
        "(clean) = other;",
        "(clean as any) = other;",
        "clean! = other;",
        "[clean] = [other];",
        "({ clean } = { clean: other });",
        "({ a: clean } = { a: other });",
        "({ clean = other } = {});",
        "for (clean of [other]) {}",
        "clean ||= other;",
        "cl\\u0065an = other;",
        "function g() { clean = other; }",
        "export { other as cl\\u0065an };",
        "eval('clean = other');",
    ];
    for write in writes {
        let util = format!("export function other(s: string) {{}}\nexport function clean(s: string) {{}}\nclean('own'); /*?*/\n{write}\n");
        check("util.ts:clean", &[("util.ts", &util), ("app.ts", "import { clean } from './util';\nclean('a'); /*?*/\n")]);
    }
}

#[test]
fn a_typescript_import_whose_module_is_in_doubt_is_a_guess() {
    let app = ("app.ts", "import { clean } from './util';\nclean('a'); /*?*/\n");
    for other in ["util.tsx", "util.js", "util.d.ts", "util/index.ts", "util.mts"] {
        check("util.ts:clean", &[("util.ts", TS_CLEAN), app, (other, "export function clean(s) {}\n")]);
    }
    let cases: &[(&str, &str)] = &[
        // Two packages of one name, a workspace package and an alias.
        ("app.ts", "import { clean } from '@scope/util';\nclean('a'); /*?*/\n"),
        ("app.ts", "import { clean } from 'util';\nclean('a'); /*?*/\n"),
        ("app.ts", "import { clean } from '~/util';\nclean('a'); /*?*/\n"),
        ("app.ts", "import { clean } from '#util';\nclean('a'); /*?*/\n"),
        // Conditional imports.
        ("app.ts", "const { clean } = flag ? await import('./util') : await import('./other');\nclean('a'); /*?*/\n"),
        ("app.ts", "let clean: any;\nif (flag) ({ clean } = require('./util'));\nclean('a'); /*?*/\n"),
        // A type is no value.
        ("app.ts", "import { type clean } from './util';\nclean('a'); /*?*/\n"),
        ("app.ts", "import { clean } from './util' with { type: 'x' };\nclean('a'); /*?*/\n"),
    ];
    for &case in cases {
        check(
            "packages/util/util.ts:clean",
            &[
                ("packages/util/util.ts", TS_CLEAN),
                ("packages/util/package.json", r#"{"name":"@scope/util"}"#),
                ("packages/copy/package.json", r#"{"name":"@scope/util"}"#),
                ("packages/util/app.ts", case.1),
            ],
        );
    }
    // Declarations that merge: only the implementation runs.
    check(
        "util.ts:clean",
        &[
            ("util.ts", TS_CLEAN),
            (
                "merge.ts",
                "import { clean } from './util';\ndeclare module './util' { export function clean(n: number): void }\nclean('a'); /*?*/\n",
            ),
        ],
    );
}

#[test]
fn a_typescript_mock_of_something_else_keeps_a_call_certain() {
    for body in [
        "vi.spyOn(console, 'error'); clean('a'); /*!*/",
        "const mock = vi.fn(); mock(); expect(mock.mock.calls[0]).toEqual([]); clean('a'); /*!*/",
        "import { vi, spyOn } from 'vitest'; spyOn(console, 'warn'); clean('a'); /*!*/",
    ] {
        check("util.ts:clean", &[("util.ts", TS_CLEAN), ("app.ts", &format!("import {{ clean }} from './util';\n{body}\n"))]);
    }
}

/// `plan` of `<at>/shop/core.py` called through `from shop.core import plan` by a test and by a
/// module beside it, with `files` around them.
fn py_layout(certain: bool, at: &str, files: &[(&str, &str)]) {
    let mark = if certain { "#/*!*/" } else { "#/*?*/" };
    let call = format!("from shop.core import plan\n\n\ndef run():\n    plan(1)  {mark}\n");
    let (init, core, beside) = (format!("{at}shop/__init__.py"), format!("{at}shop/core.py"), format!("{at}shop/cart.py"));
    let mut all = vec![
        (init.as_str(), ""),
        (core.as_str(), "def plan(n):\n    return n\n"),
        (beside.as_str(), call.as_str()),
        ("tests/test_shop.py", call.as_str()),
    ];
    all.extend(files);
    check(&format!("{core}:plan"), &all);
}

const SETUPTOOLS: &str = "[build-system]\nrequires = [\"setuptools\"]\n[project]\nname = \"shop\"\n";

#[test]
fn a_python_import_reaches_the_package_in_the_source_directory_the_project_states() {
    let toml = |more: &str| format!("{SETUPTOOLS}{more}");
    py_layout(true, "src/", &[("pyproject.toml", SETUPTOOLS)]);
    py_layout(true, "src/", &[("setup.py", "from setuptools import setup\nsetup()\n"), ("setup.cfg", "[metadata]\nname = shop\n")]);
    py_layout(true, "src/", &[("setup.py", "setup(\n    packages=find_packages('src'),\n    package_dir={'': 'src'},\n)\n")]);
    let stated = [
        "[tool.setuptools]\npackage-dir = {\"\" = \"lib\"}\n",
        "[tool.setuptools.packages.find]\nwhere = [\"lib\"]\n",
        "[tool.hatch.build.targets.wheel]\npackages = [\"lib/shop\"]\n",
        "[tool.poetry]\npackages = [{ include = \"shop\", from = \"lib\" }]\n",
        "[tool.pdm.build]\npackage-dir = \"lib\"\n",
    ];
    for more in stated {
        py_layout(true, "lib/", &[("pyproject.toml", &toml(more))]);
    }
    py_layout(
        true,
        "lib/",
        &[("setup.cfg", "[options]\npackage_dir =\n    = lib\npackages = find:\n\n[options.packages.find]\nwhere = lib\n")],
    );
    py_layout(true, "", &[("pyproject.toml", SETUPTOOLS)]);
}

#[test]
fn a_python_import_of_a_package_in_another_directory_is_a_guess() {
    let toml = |more: &str| format!("{SETUPTOOLS}{more}");
    // Nothing says that `src` or `lib` is on the search path.
    py_layout(false, "src/", &[]);
    py_layout(false, "lib/", &[("pyproject.toml", SETUPTOOLS)]);
    let elsewhere = [
        "[tool.setuptools]\npackage-dir = {\"\" = \"lib\"}\n",
        "[tool.setuptools]\npackage-dir = {\"\" = \"src\", \"shop\" = \"lib/other\"}\n",
        "[tool.setuptools.packages.find]\nwhere = [\"lib\"]\n",
        "[tool.setuptools.packages.find]\nwhere = [\"../src\"]\n",
        "[tool.hatch.build.targets.wheel.sources]\n\"src/shop\" = \"store\"\n",
        "[tool.poetry]\npackages = [{ include = \"shop\", from = \"src\", to = \"store\" }]\n",
        "[tool.setuptools\n",
    ];
    for more in elsewhere {
        py_layout(false, "src/", &[("pyproject.toml", &toml(more))]);
    }
    py_layout(false, "src/", &[("setup.cfg", "[options]\npackage_dir =\n    shop = lib/shop\n")]);
    py_layout(false, "src/", &[("setup.py", "setup(package_dir=dirs())\n")]);
    py_layout(false, "src/", &[("setup.py", "setup(packages=['shop'])\n")]);
}

#[test]
fn a_python_import_that_two_packages_can_answer_is_a_guess() {
    let project = ("pyproject.toml", SETUPTOOLS);
    py_layout(false, "src/", &[project, ("shop/__init__.py", ""), ("shop/core.py", "def plan(n):\n    pass\n")]);
    py_layout(false, "src/", &[project, ("shop.py", "def plan(n):\n    pass\n")]);
    py_layout(false, "src/", &[project, ("src/shop.py", "def plan(n):\n    pass\n")]);
    py_layout(false, "src/", &[project, ("src/shop/core/__init__.py", "")]);
    // A second project of the repository with a package of the same name.
    py_layout(false, "src/", &[project, ("extra/src/shop/__init__.py", ""), ("extra/src/shop/core.py", "def plan(n):\n    pass\n")]);
    // The nearest project settings count: this package belongs to another project.
    check(
        "a/src/shop/core.py:plan",
        &[
            ("a/pyproject.toml", SETUPTOOLS),
            ("a/src/shop/__init__.py", ""),
            ("a/src/shop/core.py", "def plan(n):\n    return n\n"),
            ("a/tests/test_a.py", "from shop.core import plan\nplan(1)  #/*!*/\n"),
            ("b/pyproject.toml", SETUPTOOLS),
            ("b/src/till/__init__.py", ""),
            ("b/src/till/core.py", "from shop.core import plan\nplan(1)  #/*?*/\n"),
            ("tools/run.py", "from shop.core import plan\nplan(1)  #/*?*/\n"),
        ],
    );
}

#[test]
fn a_python_name_that_the_source_directory_does_not_settle_is_a_guess() {
    let files = |app: &'static str| {
        [
            ("pyproject.toml", SETUPTOOLS),
            ("src/shop/__init__.py", "from shop.core import plan\n"),
            ("src/shop/core.py", "def plan(n):\n    return n\n"),
            ("src/shop/old.py", "def plan(n):\n    return 0\n"),
            ("tests/test_shop.py", app),
        ]
    };
    let apps = [
        // Re-exports, conditional imports and shadowing.
        "from shop import plan\nplan(1)  #/*?*/\n",
        "try:\n    from shop.core import plan\nexcept ImportError:\n    from shop.old import plan\nplan(1)  #/*?*/\n",
        "from shop.core import plan\nif FAST:\n    from shop.old import plan\nplan(1)  #/*?*/\n",
        "from shop.core import plan\ndef run(plan):\n    plan(1)  #/*?*/\n",
        "from shop.core import plan\ndef run():\n    plan = make()\n    plan(1)  #/*?*/\n",
        "from shop.core import plan\nfrom shop.old import *\nplan(1)  #/*?*/\n",
        // Patches.
        "from shop.core import plan\ndef test(monkeypatch):\n    monkeypatch.setattr('shop.core.plan', None)\n    plan(1)  #/*?*/\n",
        "import shop.core\nfrom shop.core import plan\nshop.core.plan = None\nplan(1)  #/*?*/\n",
        "import sys\nfrom shop.core import plan\nsys.path.insert(0, 'other')\nplan(1)  #/*?*/\n",
    ];
    for app in apps {
        check("src/shop/core.py:plan", &files(app));
    }
}

#[test]
fn a_python_module_named_like_a_standard_one_is_a_guess() {
    let own = "def token_hex():\n    return 1\n";
    let call = "from secrets import token_hex\n\n\ndef go():\n    return token_hex()\n";
    for at in ["src/secrets.py", "secrets.py"] {
        let files = [("pyproject.toml", "[project]\nname = 'x'\n"), (at, own), ("tests/t.py", call)];
        let (got, out) = certain_lines(&["token_hex"], &files);
        assert!(got.is_empty(), "{out}");
    }
}

#[test]
fn a_changed_python_layout_takes_the_certain_label_away() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    // SAFETY: every test of this binary goes through SERIAL.
    unsafe { std::env::set_var("FOXDB_HOME", home.path()) };
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(repo.path().join("src/shop")).unwrap();
    for (path, text) in [
        ("pyproject.toml", SETUPTOOLS),
        ("src/shop/__init__.py", ""),
        ("src/shop/core.py", "def plan(n):\n    return n\n"),
        ("app.py", "from shop.core import plan\nplan(1)\n"),
    ] {
        std::fs::write(repo.path().join(path), text).unwrap();
    }
    let mut c = db::open_rw().unwrap();
    let p = project::ensure(&c, &project::locate(repo.path())).unwrap();
    inventory::index_project(&mut c, &p).unwrap();
    tsindex::index_project(&mut c, &p).unwrap();
    let callers =
        || code::run(&c, &p, "plan", &code::CodeOpts { rel: "callers", depth: 1, budget: 20000, cursor: 0, fallback: false }).unwrap();
    assert!(callers().contains("1 call sites in 1 files, certain"), "{}", callers());
    std::fs::write(repo.path().join("pyproject.toml"), format!("{SETUPTOOLS}[tool.setuptools]\npackage-dir = {{\"\" = \"lib\"}}\n"))
        .unwrap();
    assert!(callers().contains("1 guessed by name"), "{}", callers());
}

#[test]
fn a_go_package_name_counts_until_a_local_variable_hides_it() {
    check(
        "markup/markup.go:Resolve",
        &[
            ("go.mod", "module example.com/m\n"),
            ("markup/markup.go", "package markup\n\nfunc Resolve(s string) string { return s }\n"),
            ("helpers/content.go", "package helpers\n\ntype Spec struct{}\n\nfunc (c *Spec) Resolve(s string) string { return s }\n"),
            (
                "page/page.go",
                "package page\n\nimport (\n\t\"example.com/m/helpers\"\n\t\"example.com/m/markup\"\n)\n\n\
                 func late(s *helpers.Spec, x string) {\n\tx = markup.Resolve(x) /*!*/\n\tvar markup string\n\tmarkup = s.Resolve(x) /*?*/\n\t_ = markup\n}\n\n\
                 func short(x string) {\n\tmarkup := markup.Resolve(x) /*!*/\n\t_ = markup\n}\n\n\
                 func after(x string) {\n\tmarkup := helpers.Spec{}\n\tmarkup.Resolve(x) /*?*/\n}\n\n\
                 func param(markup helpers.Spec, x string) {\n\tmarkup.Resolve(x) /*?*/\n\tif x != \"\" {\n\t\tmarkup := 1\n\t\t_ = markup\n\t}\n}\n\n\
                 func ranged(xs []helpers.Spec) {\n\tfor _, markup := range xs {\n\t\tmarkup.Resolve(\"\") /*?*/\n\t}\n}\n\n\
                 func inner(x string) {\n\tf := func(markup helpers.Spec) { markup.Resolve(x) } /*?*/\n\tf(helpers.Spec{})\n\tmarkup.Resolve(x) /*!*/\n}\n\n\
                 func looped(xs []string) {\n\tfor range xs {\n\t\tmarkup.Resolve(\"\") /*!*/\n\t\tmarkup := 1\n\t\t_ = markup\n\t}\n}\n",
            ),
            (
                "page/hidden.go",
                "package page\n\nimport \"example.com/m/helpers\"\n\nfunc file(x string) {\n\tmarkup.Resolve(x) /*?*/\n}\n\nvar markup = helpers.Spec{}\n",
            ),
        ],
    );
}

const GO_MOD: (&str, &str) = ("go.mod", "module example.com/m\n\ngo 1.24\n");

/// A bare Go call takes no receiver, so it never names a method.
#[test]
fn a_bare_go_call_reaches_no_method_and_no_other_package() {
    for (name, call) in [
        ("close", "close(c)"),
        ("append", "append(b, 1)"),
        ("len", "len(b)"),
        ("copy", "copy(b, b)"),
        ("string", "string(b)"),
        ("error", "error(nil)"),
        ("helper", "helper()"),
    ] {
        let files = [
            GO_MOD,
            (
                "a/a.go",
                &*format!("package a\n\ntype T struct{{}}\n\nfunc (T) {name}() {{}}\n\nfunc Go(b []byte, c chan int) {{ {call} }}\n"),
            ),
            ("b/b.go", &*format!("package b\n\nfunc {name}() {{}}\n\nfunc Near() {{\n\t{name}() /*!*/\n}}\n")),
            ("a/c.go", &*format!("package a\n\nfunc Far(b []byte, c chan int) {{ {call} }}\n")),
        ];
        let (lines, out) = certain_lines(&[&format!("a/a.go:{name}")], &files);
        assert!(lines.is_empty() && out.contains("0 call sites"), "{out}");
        check(&format!("b/b.go:{name}"), &files);
    }
    let load = "package a\n\nfunc Load() {}\n\nfunc Go(Load func()) { Load() } /*?*/\n\n\
                func Near() { Load() } /*!*/\n\nfunc Kind[Load any](x any) { _ = Load(x) } /*?*/\n\n\
                func Local() {\n\ttype Load int\n\t_ = Load(1) /*?*/\n}\n";
    check(
        "a/a.go:Load",
        &[
            GO_MOD,
            ("a/a.go", load),
            ("b/b.go", "package b\n\nimport . \"example.com/m/a\"\n\nfunc Go() { Load() } /*!*/\n"),
            ("c/c.go", "package c\n\nimport . \"example.com/other/a\"\n\nfunc Go() { Load() } /*?*/\n"),
            ("a/a_test.go", "package a_test\n\nfunc Test() { Load() } /*?*/\n"),
            ("d/d.go", "package d\n\nimport \"example.com/m/a\"\n\ntype I interface{ Load() }\n\nfunc Go[a I](x a) { a.Load(x) } /*?*/\n"),
        ],
    );
}

#[test]
fn a_go_function_that_a_build_can_leave_out_is_a_guess() {
    let not_fast = "//go:build !fast\n\n";
    for (mark, limit, file, caller) in [
        ("!", "", "a/load.go", "package a\n"),
        ("?", not_fast, "a/load.go", "package a\n"),
        ("?", not_fast, "a/load.go", "//go:build fast\n\npackage a\n\nvar load = other\n"),
        ("!", not_fast, "a/load.go", "//go:build !fast\n\npackage a\n"),
        ("?", "", "a/load_freebsd.go", "package a\n"),
        ("!", "", "a/load_test.go", "package a\n"),
        ("?", "", "a/load.go", "package a_test\n\nimport . \"example.com/m/a\"\n\nvar load = Load\n"),
    ] {
        check(
            &format!("{file}:load"),
            &[
                GO_MOD,
                (file, &format!("{limit}package a\n\nfunc load() {{}}\n\nfunc Near() {{ load() }} /*!*/\n")),
                ("a/use_test.go", &format!("{caller}\nfunc Go() {{ load() }} /*{mark}*/\n")),
            ],
        );
    }
    check(
        "a/a.go:Int",
        &[
            GO_MOD,
            (
                "a/a.go",
                "package a\n\nfunc Int() int { return 1 }\n\ntype T struct{}\n\nfunc (T) N[Int any](n Int) Int { return Int(n) } /*?*/\n",
            ),
        ],
    );
}

#[test]
fn a_go_receiver_of_another_type_proves_no_method() {
    check(
        "Error",
        &[
            GO_MOD,
            (
                "a/a.go",
                "package a\n\nimport \"bytes\"\n\ntype flagErr struct{}\n\nfunc (e *flagErr) Error() string { return \"\" }\n\n\
                 func Go(err error) { err.Error() } /*?*/\n\nfunc make1() error { return nil }\n\n\
                 func Two() {\n\te := make1()\n\te.Error() /*?*/\n}\n\nfunc buf() *bytes.Buffer { return nil }\n\n\
                 func Three() {\n\te := buf()\n\te.Error() /*?*/\n\tf := &flagErr{}\n\tf.Error() /*!*/\n}\n",
            ),
        ],
    );
}

/// The import path of a Go package is its module's path and its directory there.
#[test]
fn a_go_import_reaches_the_package_in_a_module_root() {
    let call = |import: &str, name: &str| format!("package b\n\nimport \"{import}\"\n\nfunc Go() {{ {name}.Load() }}");
    let load = |name: &str| format!("package {name}\n\nfunc Load() {{}}\n");
    for (module, name) in [
        ("example.com/m", "m"),
        ("example.com/m/v2", "m"),
        ("example.com/go-m", "m"),
        ("gopkg.in/yaml.v3", "yaml"),
        ("example.com/m.go", "m"),
    ] {
        let go_mod = format!("module {module}\n\ngo 1.24\n");
        let library = load(name);
        let user = call(module, name);
        let test = format!("package {name}_test\n\nfunc Load() {{}}\n");
        check("m.go:Load", &[("go.mod", &go_mod), ("a_test.go", &test), ("m.go", &library), ("b/b.go", &format!("{user} /*!*/\n"))]);
        let nested = [
            ("go.mod", "module example.com/top\n\nrequire MODULE v0.0.0\n\nreplace MODULE => ./lib\n".replace("MODULE", module)),
            ("lib/go.mod", go_mod.clone()),
            ("lib/m.go", library.clone()),
            ("b/b.go", format!("{user} /*!*/\n")),
        ];
        check("lib/m.go:Load", &nested.each_ref().map(|(path, text)| (*path, text.as_str())));
        let elsewhere = [("go.mod", "module example.com/other\n".to_string()), ("m.go", library), ("b/b.go", format!("{user} /*?*/\n"))];
        check("m.go:Load", &elsewhere.each_ref().map(|(path, text)| (*path, text.as_str())));
    }
    // The name an import gives is the package's own, not the last part of its path.
    check(
        "m.go:Load",
        &[
            ("go.mod", "module example.com/m\n\ngo 1.24\n"),
            ("m.go", &load("other")),
            ("b/b.go", &format!("{} /*?*/\n", call("example.com/m", "m"))),
            ("c/c.go", &format!("{} /*!*/\n", call("example.com/m", "other"))),
            ("d/d.go", "package d\n\nimport \"example.com/m\"\n\nfunc Go(other T) { other.Load() } /*?*/\n"),
        ],
    );
}

#[test]
fn a_go_import_reaches_only_the_directory_its_path_names() {
    let load = |at: &str| (format!("{at}/e.go"), "package errors\n\nfunc Load() {}\n");
    let case = |sure: bool, import: &str, at: &str, extra: &[(&str, &str)]| {
        let mark = if sure { "/*!*/" } else { "/*?*/" };
        let call = format!("package b\n\nimport \"{import}\"\n\nfunc Go() {{ errors.Load() }} {mark}\n");
        let (path, text) = load(at);
        let mut files = vec![(path.as_str(), text), ("b/b.go", call.as_str())];
        files.extend_from_slice(extra);
        if extra.iter().all(|(path, _)| *path != "go.mod") {
            files.push(GO_MOD);
        }
        check(&format!("{path}:Load"), &files);
    };
    case(true, "example.com/m/errors", "errors", &[]);
    case(false, "errors", "errors", &[]);
    case(false, "github.com/pkg/errors", "errors", &[]);
    case(false, "example.com/other/errors", "other/errors", &[]);
    // A module inside the module, a stated replacement, a vendored copy and a workspace.
    let inner = ("sub/go.mod", "module example.org/sub\n");
    case(false, "example.com/m/sub/errors", "sub/errors", &[inner]);
    case(false, "example.org/sub/errors", "sub/errors", &[inner]);
    let requires = "module example.com/m\n\nrequire (\n\texample.org/sub v0.0.0 // indirect\n)\n\nreplace example.org/sub => ./sub\n";
    case(true, "example.org/sub/errors", "sub/errors", &[inner, ("go.mod", requires)]);
    case(false, "example.org/sub/errors", "sub/errors", &[inner, ("go.mod", requires), ("vendor/modules.txt", "")]);
    for (certain, version) in [(true, "v0.0.0"), (false, "v0.1.0")] {
        let replaced = requires.replace("sub => ", &format!("sub {version} => "));
        case(certain, "example.org/sub/errors", "sub/errors", &[inner, ("go.mod", &replaced)]);
    }
    let elsewhere = "module example.com/m\n\nreplace example.com/m/errors => ./v\n";
    case(false, "example.com/m/errors", "errors", &[("go.mod", elsewhere)]);
    case(true, "example.org/sub/errors", "sub/errors", &[inner, ("go.work", "go 1.24\n\nuse (\n\t.\n\t./sub\n)\n")]);
    case(false, "example.org/sub/errors", "sub/errors", &[inner, ("go.work", "go 1.24\n\nuse .\n")]);
}

/// Which calls stay certain beside `extra`: `core` and `twin` call their own module's `target`,
/// `app` and `alt` import it from `pkg.core` and `pkg.twin`.
fn beside(extra: &[(&str, &str)]) -> (String, String) {
    let near = "def target():\n    pass\n\n\ndef near():\n    target()\n";
    let core = format!("import os\n{near}\n\ndef other():\n    pass\n\n\nclass Box:\n    pass\n\n\nbox = Box()\n");
    let mut files = vec![
        ("pkg/__init__.py", ""),
        ("pkg/core.py", core.as_str()),
        ("pkg/twin.py", near),
        ("app.py", "from pkg.core import target\n\n\ndef run():\n    target()\n"),
        ("alt.py", "from pkg.twin import target\n\n\ndef run():\n    target()\n"),
    ];
    files.retain(|(path, _)| extra.iter().all(|(own, _)| own != path));
    files.extend_from_slice(extra);
    let (lines, out) = certain_lines(&["pkg/core.py:target", "pkg/twin.py:target"], &files);
    let mut names: Vec<_> = lines.iter().map(|line| line.rsplit('/').next().unwrap().split('.').next().unwrap()).collect();
    names.dedup();
    (names.join(" "), out)
}

fn python_writes(cases: &[(&str, &str)]) {
    let wrong: Vec<_> = cases
        .iter()
        .filter_map(|(want, test)| {
            let (got, _) = beside(&[("tests/test_x.py", test)]);
            (got != *want).then(|| format!("want [{want}], got [{got}]:\n{test}"))
        })
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

const ALL: &str = "alt app core twin";
const TWIN: &str = "alt twin";

#[test]
fn a_python_replacement_reaches_the_calls_of_its_module() {
    python_writes(&[
        (TWIN, "import pkg.core\npkg.core.target = None\n"),
        (TWIN, "import pkg.core as c\nc.target = None\n"),
        (TWIN, "from pkg import core\n\ndef test():\n    core.target = None\n"),
        (TWIN, "from pkg import core\n\ndef test():\n    del core.target\n"),
        (TWIN, "from pkg import core\nfor core.target in [1]:\n    pass\n"),
        (TWIN, "from pkg import core\nsetattr(core, 'target', None)\n"),
        (TWIN, "from pkg import core\nimport builtins\nbuiltins.setattr(core, 'target', None)\n"),
        (TWIN, "from pkg import core\nobject.__setattr__(core, 'target', None)\n"),
        (TWIN, "from pkg import core\ndelattr(core, 'target')\n"),
        (TWIN, "def test(monkeypatch):\n    monkeypatch.setattr('pkg.core.target', None)\n"),
        (TWIN, "def test(monkeypatch):\n    monkeypatch.setattr('pkg.core.target', None, raising=False)\n"),
        (TWIN, "def test(monkeypatch):\n    monkeypatch.delattr('pkg.core.target')\n"),
        (TWIN, "import pkg.core\n\ndef test(monkeypatch):\n    monkeypatch.setattr(pkg.core, 'target', None)\n"),
        (TWIN, "import pkg.core\n\ndef test(monkeypatch):\n    monkeypatch.setattr(target=pkg.core, name='target', value=None)\n"),
        (
            TWIN,
            "import pkg.core\n\ndef test(monkeypatch):\n    with monkeypatch.context() as m:\n        m.setattr(pkg.core, 'target', None)\n",
        ),
        (TWIN, "from unittest.mock import patch\n\n@patch('pkg.core.target')\ndef test(m):\n    pass\n"),
        (TWIN, "from unittest import mock\n\ndef test():\n    with mock.patch(target='pkg.core.target', new=None):\n        pass\n"),
        (TWIN, "def test(mocker):\n    mocker.patch('pkg.core.target')\n"),
        (TWIN, "from unittest.mock import patch\nfrom pkg import core\n\ndef test(kw):\n    patch.object(core, 'target', **kw)\n"),
        (TWIN, "from unittest.mock import patch\n\ndef test():\n    patch.multiple('pkg.core', target=None)\n"),
        // Other libraries' ways to say it.
        (TWIN, "from pkg import core\n\ndef test(mocker):\n    mocker.spy(core, 'target')\n"),
        (TWIN, "from pkg import core\n\ndef test(mocker, name):\n    mocker.spy(core, name)\n"),
        ("", "def test(mocker, m):\n    mocker.spy(m, 'target')\n"),
        ("", "def test(mocker, m, name):\n    mocker.spy(m, name)\n"),
        (TWIN, "from pkg import core\n\ndef test(stubs):\n    stubs.Set(core, 'target', None)\n"),
        (TWIN, "import pkg.core\nfrom helpers import swap\n\nwith swap(pkg.core, 'target', None):\n    pass\n"),
        (ALL, "from pkg import core\nassert hasattr(core, 'target') and getattr(core, 'target')\n"),
        // The caller's own copy of an imported name.
        ("alt core twin", "import app\napp.target = None\n"),
        ("alt core twin", "from unittest.mock import patch\n\ndef test():\n    patch('app.target')\n"),
        ("alt core twin", "import app\n\ndef test(name):\n    setattr(app, name, None)\n"),
        // Another name leaves these calls alone.
        (ALL, "import pkg.core\npkg.core.other = None\n"),
        (ALL, "from unittest.mock import patch\n\ndef test(a):\n    patch('pkg.core.other', *a)\n"),
        (ALL, "import pkg\npkg.target = None\n"),
    ]);
}

#[test]
fn a_python_replacement_of_an_unresolved_target_reaches_every_definition_of_the_name() {
    python_writes(&[
        ("", "def test(monkeypatch, o):\n    monkeypatch.setattr(o, 'target', None)\n"),
        ("", "def test(o):\n    o.target = None\n"),
        ("", "def test(monkeypatch):\n    monkeypatch.setattr('elsewhere.target', None)\n"),
        ("", "import importlib\nsetattr(importlib.import_module('pkg.core'), 'target', None)\n"),
        // The name of the module is bound twice, or rebound by another file.
        ("", "from pkg import core\n\ndef test(core):\n    core.target = None\n"),
        ("", "from pkg import core\nfrom pkg import twin as core\ncore.target = None\n"),
        ("", "try:\n    from pkg import core\nexcept ImportError:\n    core = None\ncore.target = None\n"),
        ("", "from pkg import core\nmatch 1:\n    case core:\n        core.target = None\n"),
        ("", "from pkg import core\nfrom other import *\ncore.target = None\n"),
        ("", "from pkg import core\nglobals()['core'] = None\ncore.target = None\n"),
        // An attribute of a module that is neither a submodule nor a class.
        ("", "from pkg.core import box\nbox.target = None\n"),
        ("", "import pkg.core\npkg.core.os.target = None\n"),
        ("", "from unittest.mock import patch\n\n@patch('pkg.core.box.target')\ndef test(m):\n    pass\n"),
        ("", "from unittest.mock import patch\n\n@patch('pkg.none.target')\ndef test(m):\n    pass\n"),
        (ALL, "def test(monkeypatch, o):\n    monkeypatch.setattr(o, 'other', None)\n"),
        (
            ALL,
            "import subprocess\n\ndef test(monkeypatch):\n    monkeypatch.setattr(subprocess, 'run', None)\n    monkeypatch.setattr('sys.argv', [])\n",
        ),
        (
            ALL,
            "import sys\n\ndef test(monkeypatch):\n    monkeypatch.setattr(sys, 'stdin', None)\n    monkeypatch.setattr('builtins.input', None)\n",
        ),
    ]);
    let writer = "import helper\nhelper.core.target = None\n";
    let helper = "from pkg import core\n";
    assert_eq!(beside(&[("helper.py", helper), ("w.py", writer)]).0, "");
    // `helper.core` may be another module by the time `helper` writes through it.
    let helper = "from pkg import core\n\n\ndef put():\n    core.target = None\n";
    assert_eq!(beside(&[("helper.py", helper)]).0, TWIN);
    assert_eq!(beside(&[("helper.py", helper), ("w.py", "import helper\nfrom pkg import twin\nhelper.core = twin\n")]).0, "");
    // Two files answer to `app`.
    let write = "import app\n\n\ndef put():\n    app.target = None\n";
    let near = "def target():\n    pass\n\n\ndef near():\n    target()\n";
    assert_eq!(beside(&[("tests/b/app.py", near), ("tests/a/w.py", write)]).0, "");
    let any = "import helper\nfrom pkg import twin\n\n\ndef put(name):\n    setattr(helper, name, twin)\n";
    assert_eq!(beside(&[("helper.py", helper), ("w.py", any)]).0, "");
}

#[test]
fn a_python_package_that_binds_a_submodule_name_leaves_the_target_open() {
    let write = ("w.py", "import pkg.core\npkg.core.target = None\n");
    let relative = ("pkg/w.py", "from . import core\ncore.target = None\n");
    for (want, init) in [
        (TWIN, ""),
        (TWIN, "from . import core\n"),
        (TWIN, "from .core import other\n"),
        ("", "from . import twin as core\n"),
        ("", "from .twin import *\n"),
        ("", "import pkg.twin\ncore = pkg.twin\n"),
        ("", "def setup():\n    global core\n    from . import twin as core\n"),
        ("", "def __getattr__(name):\n    from . import twin\n    return twin\n"),
    ] {
        for write in [write, relative] {
            let (got, out) = beside(&[("pkg/__init__.py", init), write]);
            assert_eq!(got, want, "{init}{}\n{out}", write.1);
        }
    }
    let swap = ("s.py", "import pkg\nfrom pkg import twin\npkg.core = twin\n");
    assert_eq!(beside(&[write, swap]).0, "");
    let any = ("s.py", "import pkg\nfrom pkg import twin\n\n\ndef put(name):\n    setattr(pkg, name, twin)\n");
    assert_eq!(beside(&[write, any]).0, "");
}

/// Nothing shows that `self`, `cls` or a class is no module: a method takes any first argument,
/// and a decorator or metaclass can return anything.
#[test]
fn a_python_replacement_on_self_or_a_class_reaches_every_definition_of_the_name() {
    let class = |body: &str| format!("from pkg import core\n\n\nclass A:\n{body}");
    let method = |rest: &str| class(&format!("    def put(self, v):\n        self.target = v\n{rest}"));
    python_writes(&[
        ("", &method("")),
        ("", &method("    go = put\n\n\nA.go(core, 1)\n")),
        ("", &method("    T = {'x': put}\n\n\nA.T['x'](core, 1)\n")),
        ("", &method("\n\ngetattr(A, 'put')(core, 1)\n")),
        ("", &class("    @property\n    def put(self):\n        self.target = 1\n\n\nA.put.fget(core)\n")),
        ("", &class("    def __new__(cls, *a):\n        cls.target = 1\n\n\nA.__new__(core)\n")),
        ("", &class("    def put(self, x):\n        match x:\n            case object() as self:\n                self.target = 1\n")),
        ("", "def put(self, v):\n    self.target = v\n"),
        ("", "class A:\n    pass\n\n\nA.target = 2\n"),
        ("", "from pkg import core\n\n\n@lambda _: core\nclass A:\n    pass\n\n\nA.target = 2\n"),
        ("", "from pkg.core import Box\nBox.target = None\n"),
        ("", "from pkg.core import Box\nsetattr(Box, 'target', None)\n"),
        ("", "from unittest.mock import patch\n\n@patch('pkg.core.Box.target')\ndef test(m):\n    pass\n"),
        ("", &class("    def put(self, v):\n        super().__setattr__('target', v)\n")),
        ("", &class("    def put(self, v):\n        self.__setattr__('target', v)\n")),
        ("", &class("    def put(self, v):\n        object.__setattr__(self, 'target', v)\n")),
        // A computed name.
        ("", &class("    def put(self, k, v):\n        setattr(self, k, v)\n")),
        ("", &class("    @classmethod\n    def put(cls, k, v):\n        setattr(cls, k, v)\n")),
        ("", &class("    def put(self, kw):\n        self.__dict__.update(kw)\n")),
        ("", &class("    def put(self, kw):\n        vars(self).update(kw)\n")),
        ("", &class("    def __setattr__(self, k, v):\n        super().__setattr__(k, v)\n")),
        ("", "from pkg.core import Box\n\ndef test(name):\n    setattr(Box, name, None)\n"),
        // Another name.
        (ALL, &class("    def put(self, v):\n        self.other = v\n        super().__setattr__('more', v)\n")),
        (ALL, "from pkg.core import Box\nBox.other = None\nsetattr(Box, 'more', None)\n"),
    ]);
}

#[test]
fn a_python_call_that_is_given_a_module_and_a_name_may_replace_it() {
    python_writes(&[
        (TWIN, "import wrapt\nwrapt.wrap_function_wrapper('pkg.core', 'target', None)\n"),
        (TWIN, "import wrapt\nfrom pkg import core\nwrapt.wrap_function_wrapper(module=core, name='target', wrapper=None)\n"),
        (TWIN, "import wrapt\n\n\n@wrapt.patch_function_wrapper('pkg.core', 'target')\ndef wrap(f, i, a, k):\n    pass\n"),
        (TWIN, "from testfixtures import replace\n\n\n@replace('pkg.core.target', None)\ndef test():\n    pass\n"),
        (TWIN, "from flexmock import flexmock\nfrom pkg import core\nflexmock(core, target=None)\n"),
        (TWIN, "from mockito import when\nfrom pkg import core\nwhen(core).target().thenReturn(2)\n"),
        (TWIN, "import lib\nfrom pkg import core\nlib.patch_all([(core, 'target', 1)])\n"),
        (ALL, "import lib\nimport other\nlib.replace('other.target', None)\nlib.swap(other, 'target')\nlib.log('target')\n"),
        (ALL, "import importlib\nm = importlib.import_module('pkg.core')\n"),
    ]);
}

#[test]
fn a_python_replacement_with_a_computed_name_takes_every_name_of_its_module() {
    python_writes(&[
        (TWIN, "from pkg import core\n\ndef test(name):\n    setattr(core, name, None)\n"),
        (TWIN, "from pkg import core\nsetattr(core, 'tar' 'get', None)\n"),
        (TWIN, "from pkg import core\nsetattr(core, '\\x74arget', None)\n"),
        (TWIN, "from pkg import core\n\ndef test(monkeypatch, name):\n    monkeypatch.setattr(core, f'{name}', None)\n"),
        (TWIN, "from unittest.mock import patch\n\ndef test(kw):\n    patch.multiple('pkg.core', **kw)\n"),
        ("", "def test(o, name):\n    setattr(o, name, None)\n"),
        ("", "def test(args):\n    setattr(*args)\n"),
        ("", "from unittest.mock import patch\n\ndef test(name):\n    patch(name)\n"),
        ("", "def test(monkeypatch, name):\n    monkeypatch.setattr(name, None)\n"),
        ("", "import elsewhere\n\ndef test(name):\n    setattr(elsewhere, name, None)\n"),
        ("", "f = setattr\n"),
    ]);
}

const OWN_FILE: &str = "core twin";

/// What an import finds does not matter to a call of a function in the caller's own file.
#[test]
fn a_python_change_to_what_imports_find_reaches_every_imported_call() {
    python_writes(&[
        (OWN_FILE, "import sys\nsys.path.insert(0, 'x')\n"),
        (OWN_FILE, "from sys import path\npath.insert(0, 'x')\n"),
        (OWN_FILE, "import os\nos.sys.path.insert(0, 'x')\n"),
        (OWN_FILE, "import sys\n\ndef test(helper):\n    helper(sys)\n"),
        (OWN_FILE, "import sys\nsys.modules['pkg.core'] = None\n"),
        (OWN_FILE, "import sys\n\ndef test(monkeypatch):\n    monkeypatch.setitem(sys.modules, 'pkg.core', None)\n"),
        (OWN_FILE, "def test(monkeypatch):\n    monkeypatch.setattr('sys.path', [])\n"),
        (OWN_FILE, "def test(monkeypatch, d):\n    monkeypatch.syspath_prepend(d)\n"),
        (OWN_FILE, "def test(monkeypatch, d):\n    monkeypatch.chdir(d)\n"),
        (OWN_FILE, "def test(monkeypatch, d):\n    with monkeypatch.context() as m:\n        m.chdir(d)\n"),
        // The module a name leads to is open then, so a replacement reaches every definition.
        ("", "import sys\nfrom pkg import twin\nsys.modules['pkg.core'] = twin\nimport pkg.core\npkg.core.target = None\n"),
        (
            "",
            "import sys\nfrom pkg import twin\nsys.modules['pkg.core'] = twin\n\ndef test(monkeypatch):\n    monkeypatch.setattr('pkg.core.target', None)\n",
        ),
        ("", "import sys\nsys.path.insert(0, 'x')\nfrom pkg.core import Box\nBox.target = None\n"),
        ("", "import sys\nsys.modules['pkg.core'].target = None\n"),
        ("", "import sys\n\ndef test(name):\n    setattr(sys.modules['pkg.core'], name, None)\n"),
        ("", "import sys\nsys.modules['pkg.core'].__dict__['target'] = None\n"),
        ("", "import importlib, sys\nimport pkg.core\nsys.path.insert(0, 'x')\nimportlib.reload(pkg.core)\n"),
    ]);
}

#[test]
fn a_python_import_hook_or_a_namespace_reaches_the_whole_project() {
    python_writes(&[
        ("", "def test(code):\n    exec(code)\n"),
        ("", "import sys\nsys.meta_path.insert(0, None)\n"),
        ("", "import sys\nsetattr(sys, 'meta_path', [])\n"),
        ("", "import sys as s\nsetattr(s, 'path_hooks', [])\n"),
        ("", "import pkg.core\npkg.core.__dict__['target'] = None\n"),
        ("", "import pkg.core\nvars(pkg.core)['target'] = None\n"),
        ("", "from unittest.mock import patch\npatch.dict('pkg.core.__dict__', {'target': None})\n"),
        ("", "from unittest.mock import patch\npatch.dict('sys.modules', {})\n"),
        ("", "from unittest.mock import patch\n\ndef test(name):\n    patch.dict(name, {})\n"),
        ("", "import builtins\nbuiltins.compile = None\n"),
        ("", "import builtins\nsetattr(builtins, 'compile', None)\n"),
        ("", "def test(o, f):\n    setattr(o, 'get_data', f)\n"),
        ("", "import pkg.core\nsetattr(pkg.core.box, 'exec_module', None)\n"),
        ("", "from unittest.mock import patch\n\n@patch('importlib.machinery.SourceFileLoader.get_data')\ndef test(m):\n    pass\n"),
        ("", "import _io\nsetattr(_io, 'open_code', None)\n"),
        // A dictionary of another kind, the environment and the fixture as a value write no name.
        (
            ALL,
            "import os\nfrom unittest.mock import patch\n\n\ndef test(monkeypatch, d, helper):\n    monkeypatch.setitem(d, 'target', 1)\n    helper(monkeypatch)\n    patch.dict(os.environ, {})\n    patch.dict('os.environ', {})\n",
        ),
    ]);
    // A module's own `globals()` takes the calls of that module.
    let own = "def target():\n    pass\n\n\ndef near():\n    target()\n\n\ndef put(name):\n    globals()[name] = None\n";
    assert_eq!(beside(&[("pkg/core.py", own)]).0, TWIN);
    // A module `__getattr__` answers only for names the module does not have.
    let own = "def target():\n    pass\n\n\ndef near():\n    target()\n\n\ndef __getattr__(name):\n    return None\n";
    assert_eq!(beside(&[("pkg/core.py", own)]).0, ALL);
}

#[test]
fn a_python_function_passed_as_a_value_is_not_a_certain_call() {
    let near = "def wrap(f):\n    return f()\n\n\ndef target():\n    pass\n\n\ndef near():\n    return wrap(target) #/*?*/\n\n\ndef call():\n    target() #/*!*/\n";
    check("target", &[("m.py", near), ("n.py", "from m import wrap, target\n\n\ndef far():\n    return wrap(target) #/*?*/\n")]);
    // `impact` lists the function that passes it, as a guess: nothing shows that it is called.
    let near = near.replace("/*?*/", "").replace("/*!*/", "");
    let (sure, out) = certain_rows("impact", &["target"], &[("m.py", &near)]);
    assert_eq!(sure, ["m.py:13"], "{out}");
    assert!(out.contains("guess by name | :10 return wrap(target)"), "{out}");
}

/// Lines marked `/*1*/` must say `only definition`, all others must not.
fn check_only(symbol: &str, files: &[(&str, &str)]) -> String {
    let marked = |(path, text): &(&str, &str)| {
        let name = path.rsplit('/').next().unwrap().to_string();
        text.lines().enumerate().filter(|(_, l)| l.contains("/*1*/")).map(|(i, _)| format!("{name}:{}", i + 1)).collect::<Vec<_>>()
    };
    let mut want: Vec<String> = files.iter().flat_map(marked).collect();
    let plain: Vec<(&str, String)> = files.iter().map(|(path, text)| (*path, text.replace("/*1*/", ""))).collect();
    let plain: Vec<(&str, &str)> = plain.iter().map(|(path, text)| (*path, text.as_str())).collect();
    let (_, out) = certain_lines(&[symbol], &plain);
    let (mut got, mut file) = (vec![], "");
    for l in out.lines() {
        if let Some(site) = l.strip_prefix("  :") {
            if site.contains(" only definition") {
                got.push(format!("{file}:{}", site.split_whitespace().next().unwrap()));
            }
        } else if let Some((f, _)) = l.split_once(" (") {
            file = f.trim();
        }
    }
    got.sort();
    want.sort();
    assert_eq!(got, want, "{out}");
    out
}

#[test]
fn an_unproven_call_of_the_only_definition_says_so_and_the_list_is_complete() {
    let go = "package a\n\ntype Pump struct{}\n\nfunc (p *Pump) Prime() {}\n";
    let user = "package a\n\nfunc run() {\n\tp := pick()\n\tp.Prime() /*1*/\n}\n";
    let out = check_only("Prime", &[("go.mod", "module a\n"), ("a/pump.go", go), ("a/run.go", user)]);
    assert!(out.lines().next().unwrap().contains("so the list is complete; 1 call has no compiler proof"), "{out}");
    assert!(out.contains("1 by only definition") && !out.contains("guess"), "{out}");
    // One common word on an object of unknown type: only next to an import of its package.
    let clock = "package clock\n\ntype Stamp struct{}\n\nfunc (s Stamp) Unix() int { return 1 }\n";
    let near = "package near\n\nimport \"a/clock\"\n\nvar _ clock.Stamp\n\nfunc run() {\n\ts := pick()\n\ts.Unix() /*1*/\n}\n";
    let far = "package far\n\nimport (\n\t\"lock\"\n\t\"time\"\n)\n\nvar _ time.Time\n\nfunc run() {\n\ts := pick()\n\ts.Unix()\n}\n";
    check_only("Unix", &[("go.mod", "module a\n"), ("clock/time.go", clock), ("near/near.go", near), ("far/far.go", far)]);
    // A second definition, also as a field, makes it a guess again.
    let field = "package b\n\ntype Kit struct {\n\tPrime func()\n}\n";
    let user = "package a\n\nfunc run() {\n\tp := pick()\n\tp.Prime()\n}\n";
    let out = check_only("Pump.Prime", &[("go.mod", "module a\n"), ("a/pump.go", go), ("a/run.go", user), ("b/kit.go", field)]);
    assert!(!out.contains("the list is complete"), "{out}");
}

#[test]
fn an_import_or_a_scope_that_points_elsewhere_is_not_the_only_definition() {
    let lib = "class Tree:\n    def walk_all(self):\n        return 1\n\n\ndef unpack(x):\n    return x\n";
    let method = "import vendorlib\nfrom app.lib import make\n\n\ndef use():\n    vendorlib.walk_all()\n    tree = make()\n    tree.walk_all() /*1*/\n    walk_all()\n";
    check_only("walk_all", &[("app/__init__.py", ""), ("app/lib.py", lib), ("app/use.py", method)]);
    let bare = "from vendorlib import unpack\n\n\ndef use():\n    unpack(1)\n";
    let none = "def use():\n    unpack(1)\n";
    check_only("unpack", &[("app/__init__.py", ""), ("app/lib.py", lib), ("app/bare.py", bare), ("app/none.py", none)]);
}

//! A call is certain only when the source proves its target.

use foxdb::{code, db, inventory, project, tsindex};

/// The lines of `file` whose call of `symbol` is certain. `!` in a source line marks a call that
/// must be certain, `?` one that must not be.
fn check(symbol: &str, files: &[(&str, &str)]) {
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    // SAFETY: every test of this binary goes through SERIAL.
    unsafe { std::env::set_var("FOXDB_HOME", home.path()) };
    let repo = tempfile::tempdir().unwrap();
    let mut want = vec![];
    for (path, text) in files {
        let f = repo.path().join(path);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, text.replace("/*!*/", "").replace("/*?*/", "")).unwrap();
        for (i, l) in text.lines().enumerate() {
            if l.contains("/*!*/") {
                want.push(format!("{}:{}", path.rsplit('/').next().unwrap(), i + 1));
            }
        }
    }
    let mut c = db::open_rw().unwrap();
    let p = project::ensure(&c, &project::locate(repo.path())).unwrap();
    inventory::index_project(&mut c, &p).unwrap();
    tsindex::index_project(&mut c, &p).unwrap();
    let out = code::run(&c, &p, symbol, &code::CodeOpts { rel: "callers", depth: 1, budget: 20000, cursor: 0, fallback: false }).unwrap();
    let (mut file, mut got) = ("", vec![]);
    for l in out.lines() {
        if let Some(site) = l.strip_prefix("  :") {
            if !site.contains("guess") {
                got.push(format!("{file}:{}", site.split_whitespace().next().unwrap()));
            }
        } else if let Some((f, _)) = l.split_once(" (") {
            file = f.trim();
        }
    }
    want.sort();
    got.sort();
    assert_eq!(got, want, "certain callers of {symbol}\n{out}");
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

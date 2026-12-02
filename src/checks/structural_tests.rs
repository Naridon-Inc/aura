use super::*;
use crate::checks::syntax::{analyze, Vis};

fn read(src: &str, lang: Lang) -> Analysis {
    analyze(src, lang, None).expect("parses")
}

fn changes(before: &str, after: &str, lang: Lang) -> Vec<Change> {
    diff(&read(before, lang), &read(after, lang))
}

fn call_in(src: &str, lang: Lang, name: &str) -> Call {
    read(src, lang).calls.into_iter().find(|c| c.name == name).expect("call")
}

#[test]
fn rust_arity_change_is_a_reshape() {
    let c = changes(
        "pub fn login(user: &str, pass: &str) -> bool { true }\n",
        "pub fn login(user: &str, pass: &str, otp: u32) -> bool { true }\n",
        Lang::Rust,
    );
    assert_eq!(c.len(), 1);
    let Change::Reshaped { before, after } = &c[0] else { panic!("{c:?}") };
    assert_eq!(before.shape.as_ref().unwrap().required, 2);
    assert_eq!(after.shape.as_ref().unwrap().required, 3);
    assert_eq!(describe(after.shape.as_ref().unwrap()), "takes 3 arguments");
}

#[test]
fn a_body_edit_changes_nothing_callers_see() {
    let c = changes(
        "pub fn login(user: &str) -> bool { true }\n",
        "pub fn login(user: &str) -> bool {\n    user.len() > 2\n}\n",
        Lang::Rust,
    );
    assert!(c.is_empty(), "{c:?}");
}

#[test]
fn rename_with_the_same_body_is_named() {
    let c = changes("fn login(a: u8) -> u8 { a + 1 }\n", "fn sign_in(a: u8) -> u8 { a + 1 }\n", Lang::Rust);
    assert_eq!(c.len(), 1);
    let Change::Gone { def, renamed_to } = &c[0] else { panic!() };
    assert_eq!(def.name, "login");
    assert_eq!(renamed_to.as_deref(), Some("sign_in"));
}

#[test]
fn removal_and_narrowing_are_seen_in_rust() {
    let c = changes(
        "pub struct Session;\nimpl Session { pub fn open(&self) {} pub fn close(&self) {} }\n",
        "pub struct Session;\nimpl Session { fn open(&self) {} }\n",
        Lang::Rust,
    );
    let gone: Vec<_> = c.iter().filter(|c| matches!(c, Change::Gone { .. })).map(|c| c.def().name.clone()).collect();
    assert_eq!(gone, vec!["close".to_string()]);
    let narrowed: Vec<_> = c.iter().filter(|c| matches!(c, Change::Narrowed { .. })).collect();
    assert_eq!(narrowed.len(), 1);
    assert_eq!(narrowed[0].def().container.as_deref(), Some("Session"));
}

#[test]
fn tests_locals_and_trait_impls_are_left_alone() {
    let before = "#[test]\nfn t() {}\nfn outer() { fn inner(a: u8) {} }\nimpl std::fmt::Display for X { fn fmt(&self, f: &mut F) -> R { Ok(()) } }\n";
    let after = "fn outer() { fn inner(a: u8, b: u8) {} }\nimpl std::fmt::Display for X { fn fmt(&self, f: &mut F) -> R { Ok(()) } }\n";
    assert!(changes(before, after, Lang::Rust).is_empty());
    let a = read(before, Lang::Rust);
    let fmt = a.defs.iter().find(|d| d.name == "fmt").unwrap();
    assert_eq!(fmt.vis, Vis::Unknown);
}

#[test]
fn pub_crate_is_restricted() {
    let c = changes("pub fn f() {}\n", "pub(crate) fn f() {}\n", Lang::Rust);
    let Change::Narrowed { after, .. } = &c[0] else { panic!() };
    assert_eq!(after.vis, Vis::Restricted);
    assert_eq!(after.vis_text, "pub(crate)");
}

#[test]
fn rust_calls_are_counted_with_and_without_receivers() {
    let src = "fn a() { login(1, 2); s.login(1); Auth::login(&s, 1); m::login(1, 2, 3); x!(login(1)); }\n";
    let calls = read(src, Lang::Rust).calls;
    let summary: Vec<(usize, Form, bool)> =
        calls.iter().filter(|c| c.name == "login").map(|c| (c.args, c.form.clone(), c.in_macro)).collect();
    assert_eq!(
        summary,
        vec![
            (2, Form::Bare, false),
            (1, Form::Member(Some("s".into())), false),
            (2, Form::Path("Auth".into()), false),
            (3, Form::Path("m".into()), false),
            (1, Form::Bare, true),
        ]
    );
    let method = read("impl Auth { fn login(&self, x: u8) {} }\n", Lang::Rust).defs.remove(0);
    let shape = method.shape.clone().unwrap();
    assert!(shape.has_self && shape.required == 1);
    assert_eq!(fits(&shape, &calls[1], &method, Lang::Rust), Some(true));
    assert_eq!(fits(&shape, &calls[2], &method, Lang::Rust), Some(true));
}

#[test]
fn python_keywords_defaults_and_star_args() {
    let def = read("def login(user, password=None, *, otp, retries=3):\n    pass\n", Lang::Python).defs.remove(0);
    let shape = def.shape.clone().unwrap();
    assert_eq!((shape.required, shape.max), (1, Some(2)));
    assert_eq!(describe(&shape), "takes 1 to 2 arguments and needs `otp=`");
    let fit = |src: &str| fits(&shape, &call_in(src, Lang::Python, "login"), &def, Lang::Python);
    assert_eq!(fit("login('a', otp=1)\n"), Some(true));
    assert_eq!(fit("login(user='a', otp=1)\n"), Some(true));
    assert_eq!(fit("login('a')\n"), Some(false));
    assert_eq!(fit("login('a', 'b', 'c', otp=1)\n"), Some(false));
    assert_eq!(fit("login('a', user='b', otp=1)\n"), Some(false));
    assert_eq!(fit("login('a', otp=1, colour=2)\n"), Some(false));
    assert_eq!(fit("login(*xs)\n"), None);
}

#[test]
fn python_methods_skip_self_and_init_shapes_the_class() {
    let a = read(
        "class Auth:\n    def __init__(self, url):\n        pass\n    def login(self, user):\n        pass\n    @staticmethod\n    def make(x):\n        pass\n",
        Lang::Python,
    );
    let class = a.defs.iter().find(|d| d.name == "Auth").unwrap();
    assert_eq!(class.shape.as_ref().unwrap().required, 1);
    let login = a.defs.iter().find(|d| d.name == "login").unwrap();
    assert_eq!(login.kind, Kind::Method);
    assert!(login.shape.as_ref().unwrap().has_self);
    let make = a.defs.iter().find(|d| d.name == "make").unwrap();
    assert!(!make.shape.as_ref().unwrap().has_self);
    assert_eq!(make.shape.as_ref().unwrap().required, 1);
    let explicit = call_in("Auth.login(a, 'u')\n", Lang::Python, "login");
    assert_eq!(fits(login.shape.as_ref().unwrap(), &explicit, login, Lang::Python), Some(true));
}

#[test]
fn python_constructor_change_reshapes_the_class() {
    let c = changes(
        "class Auth:\n    def __init__(self, url):\n        pass\n",
        "class Auth:\n    def __init__(self, url, key):\n        pass\n",
        Lang::Python,
    );
    assert_eq!(c.len(), 1, "{c:?}");
    assert!(matches!(&c[0], Change::Reshaped { before, .. } if before.name == "Auth"));
}

#[test]
fn typescript_optional_rest_and_exports() {
    let a = read(
        "export function login(user: string, pass?: string, ...rest: string[]): void {}\nfunction local(a = 1) {}\nexport const go = (a: number) => a;\nconst x = (a, b) => a;\nexport { x };\n",
        Lang::TypeScript,
    );
    let login = a.defs.iter().find(|d| d.name == "login").unwrap();
    assert_eq!(login.shape.as_ref().unwrap(), &Shape { required: 1, max: None, ..Shape::default() });
    assert_eq!(login.vis, Vis::Public);
    let local = a.defs.iter().find(|d| d.name == "local").unwrap();
    assert_eq!((local.shape.as_ref().unwrap().required, local.vis), (0, Vis::Private));
    assert_eq!(a.defs.iter().find(|d| d.name == "go").unwrap().vis, Vis::Public);
    let x = a.defs.iter().find(|d| d.name == "x").unwrap();
    assert_eq!((x.vis, x.shape.as_ref().unwrap().required), (Vis::Public, 2));
}

#[test]
fn typescript_unexport_and_class_members() {
    let c = changes(
        "export function login(a: string) {}\nexport class Auth {\n  constructor(url: string) {}\n  check(a: number) {}\n  private hidden() {}\n}\n",
        "function login(a: string) {}\nexport class Auth {\n  constructor(url: string, key: string) {}\n  private check(a: number) {}\n}\n",
        Lang::TypeScript,
    );
    let kinds: Vec<(String, &str)> = c
        .iter()
        .map(|c| {
            let k = match c {
                Change::Gone { .. } => "gone",
                Change::Reshaped { .. } => "reshaped",
                Change::Narrowed { .. } => "narrowed",
            };
            (c.def().name.clone(), k)
        })
        .collect();
    assert!(kinds.contains(&("login".into(), "narrowed")), "{kinds:?}");
    assert!(kinds.contains(&("Auth".into(), "reshaped")), "{kinds:?}");
    assert!(kinds.contains(&("check".into(), "narrowed")), "{kinds:?}");
    assert!(kinds.contains(&("hidden".into(), "gone")), "{kinds:?}");
}

#[test]
fn script_tests_are_tests_and_calls_inside_them_belong_to_them() {
    let a = read(
        "import { login } from './auth';\ndescribe('auth', () => {\n  test('logs in', () => {\n    expect(login('a')).toBe(true);\n  });\n});\n",
        Lang::TypeScript,
    );
    let t = a.defs.iter().find(|d| d.test).expect("a test");
    assert_eq!(t.name, "logs in");
    assert_eq!(t.container.as_deref(), Some("auth"));
    let call = a.calls.iter().find(|c| c.name == "login").unwrap();
    assert_eq!(a.defs[call.caller.unwrap()].name, "logs in");
    assert!(a.imports.iter().any(|i| i.contains("./auth")));
}

#[test]
fn edited_names_the_definitions_whose_text_changed() {
    let before = read("fn a() -> u8 { 1 }\nfn b() {}\n#[test]\nfn t() { a(); }\n", Lang::Rust);
    let after = read("fn a() -> u8 { 2 }\nfn b() {}\nfn c() {}\n", Lang::Rust);
    let names: Vec<(String, bool)> = edited(&before, &after).into_iter().map(|e| (e.name, e.test)).collect();
    assert_eq!(names, vec![("a".into(), false), ("c".into(), false), ("t".into(), true)]);
}

#[test]
fn edited_prefers_the_method_over_its_type() {
    let before = read("class A:\n    def m(self):\n        return 1\n", Lang::Python);
    let after = read("class A:\n    def m(self):\n        return 2\n", Lang::Python);
    let e = edited(&before, &after);
    assert_eq!(e, vec![Edited { name: "m".into(), container: Some("A".into()), test: false }]);
}

#[test]
fn broken_syntax_is_reported_with_its_line() {
    let a = read("fn ok() {}\nfn broken( {\n", Lang::Rust);
    assert_eq!(a.error_line, Some(2));
    assert!(read("fn ok() {}\n", Lang::Rust).error_line.is_none());
}

#[test]
fn language_comes_from_the_extension() {
    assert_eq!(Lang::of("a/b.rs"), Some(Lang::Rust));
    assert_eq!(Lang::of("x.test.tsx"), Some(Lang::Tsx));
    assert_eq!(Lang::of("x.mjs"), Some(Lang::JavaScript));
    assert_eq!(Lang::of("x.py"), Some(Lang::Python));
    assert_eq!(Lang::of("Makefile"), None);
    assert_eq!(Lang::of("x.md"), None);
}

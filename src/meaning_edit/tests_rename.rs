//! Renaming across files: what changes, what is left, and when it refuses.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use super::rename::{self, RenamePlan};
use super::write::{self, FileWrite, Step};
use crate::parser::SemanticParser;

struct Repo {
    _dir: tempfile::TempDir,
    top: PathBuf,
}

fn repo(files: &[(&str, &str)]) -> Repo {
    let dir = tempfile::tempdir().unwrap();
    let top = dir.path().canonicalize().unwrap();
    for (rel, text) in files {
        let path = top.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
    }
    let git = |args: &[&str]| assert!(Command::new("git").args(args).current_dir(&top).output().unwrap().status.success());
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    Repo { _dir: dir, top }
}

fn plan(r: &Repo, file: &str, symbol: &str, new: &str) -> Result<RenamePlan, String> {
    rename::plan(&mut SemanticParser::new().unwrap(), &r.top, file, symbol, new, Duration::from_secs(20))
}

fn updated<'a>(p: &'a RenamePlan, rel: &str) -> &'a str {
    &p.writes.iter().find(|(r, _)| r == rel).unwrap_or_else(|| panic!("{rel} not written: {:?}", p.writes.iter().map(|w| &w.0).collect::<Vec<_>>())).1.updated
}

fn apply(p: &RenamePlan) {
    let writes: Vec<FileWrite> = p.writes.iter().map(|(_, w)| FileWrite { path: w.path.clone(), original: w.original.clone(), updated: w.updated.clone() }).collect();
    write::write_all_or_nothing(&writes, None).unwrap();
}

fn read(r: &Repo, rel: &str) -> String {
    std::fs::read_to_string(r.top.join(rel)).unwrap()
}

#[test]
fn rust_rename_changes_references_and_never_strings_or_comments() {
    let r = repo(&[
        ("src/auth.rs", "/// Call login first.\npub fn login(name: &str) -> bool {\n    !name.is_empty()\n}\n\npub fn check() -> bool {\n    login(\"x\") && login(\"y\")\n}\n"),
        ("src/main.rs", "mod auth;\nmod other;\nuse crate::auth::login;\n\nfn main() {\n    // login is the first step\n    let label = \"login\";\n    println!(\"{} {}\", label, login(\"me\"));\n    assert!(auth::login(\"a\"));\n    other::login();\n}\n"),
        ("src/other.rs", "pub fn login() {}\n"),
    ]);
    let p = plan(&r, "src/auth.rs", "login", "sign_in").unwrap();
    let auth = updated(&p, "src/auth.rs");
    assert!(auth.contains("pub fn sign_in(name: &str)") && auth.contains("sign_in(\"x\") && sign_in(\"y\")"), "{auth}");
    assert!(auth.starts_with("/// Call login first."), "doc comment text untouched: {auth}");
    let main = updated(&p, "src/main.rs");
    assert!(main.contains("use crate::auth::sign_in;"), "{main}");
    assert!(main.contains("label, sign_in(\"me\")"), "inside println!: {main}");
    assert!(main.contains("assert!(auth::sign_in(\"a\"));"), "{main}");
    assert!(main.contains("// login is the first step") && main.contains("\"login\""), "comment and string kept: {main}");
    assert!(main.contains("other::login();"), "the other module's login is not this one: {main}");
    assert!(p.writes.iter().all(|(r, _)| r != "src/other.rs"), "other.rs defines its own");
    assert!(p.skipped_files.iter().any(|(f, why)| f == "src/other.rs" && why.contains("defines its own")), "{:?}", p.skipped_files);
    assert!(p.left.iter().any(|o| o.rel == "src/main.rs" && o.what.contains("`other::login`")), "{:?}", p.left);
    assert_eq!(p.changes.len(), 6, "{:#?}", p.changes);
    apply(&p);
    assert!(read(&r, "src/main.rs").contains("use crate::auth::sign_in;"));
}

#[test]
fn a_local_of_the_same_name_shadows_inside_its_function_only() {
    let r = repo(&[(
        "lib.rs",
        "pub fn total() -> u32 { 1 }\n\npub fn a() -> u32 {\n    let total = 5;\n    total + 1\n}\n\npub fn b() -> u32 {\n    total() + 1\n}\n",
    )]);
    let p = plan(&r, "lib.rs", "total", "sum").unwrap();
    let out = updated(&p, "lib.rs");
    assert!(out.contains("pub fn sum() -> u32 { 1 }") && out.contains("    sum() + 1"), "{out}");
    assert!(out.contains("let total = 5;\n    total + 1"), "{out}");
    assert_eq!(p.left.len(), 2, "{:#?}", p.left);
}

#[test]
fn typescript_imports_shorthand_and_member_access() {
    let r = repo(&[
        ("src/auth.ts", "export function login(user: string): boolean {\n  return user.length > 0;\n}\n"),
        (
            "src/app.ts",
            "import { login, logout } from \"./auth\";\nimport * as auth from \"./auth\";\n\nconst handlers = { login };\nconst api = { login: () => true };\nexport function run(u: string) {\n  // login here\n  api.login();\n  auth.login(u);\n  return login(\"login\");\n}\n",
        ),
        ("src/vendor.ts", "import { login } from \"some-sdk\";\nlogin();\n"),
    ]);
    let p = plan(&r, "src/auth.ts", "login", "signIn").unwrap();
    let app = updated(&p, "src/app.ts");
    assert!(app.contains("import { signIn, logout } from \"./auth\";"), "{app}");
    assert!(app.contains("const handlers = { login: signIn };"), "shorthand keeps its key: {app}");
    assert!(app.contains("const api = { login: () => true };") && app.contains("api.login();"), "other members kept: {app}");
    assert!(app.contains("auth.signIn(u);"), "namespace import: {app}");
    assert!(app.contains("return signIn(\"login\");") && app.contains("// login here"), "{app}");
    assert!(p.skipped_files.iter().any(|(f, why)| f == "src/vendor.ts" && why.contains("some-sdk")), "{:?}", p.skipped_files);
}

#[test]
fn python_imports_keyword_arguments_and_parameters() {
    let r = repo(&[
        ("auth.py", "def login(user):\n    return bool(user)\n\n\ndef wrap(login):\n    return login\n"),
        ("app.py", "import auth\nfrom auth import login\n\n\ndef main():\n    send(login=True)\n    auth.login(\"a\")\n    return login(\"login\")\n"),
    ]);
    let p = plan(&r, "auth.py", "login", "sign_in").unwrap();
    let a = updated(&p, "auth.py");
    assert!(a.starts_with("def sign_in(user):") && a.contains("def wrap(login):\n    return login\n"), "{a}");
    let app = updated(&p, "app.py");
    assert!(app.contains("from auth import sign_in"), "{app}");
    assert!(app.contains("send(login=True)"), "keyword argument kept: {app}");
    assert!(app.contains("auth.sign_in(\"a\")") && app.contains("return sign_in(\"login\")"), "{app}");
}

#[test]
fn a_method_shared_by_several_types_changes_only_where_the_receiver_is_known() {
    let r = repo(&[
        (
            "session.py",
            "class Session:\n    def refresh(self):\n        return 1\n\n    def tick(self):\n        return self.refresh()\n\n\nclass Cache:\n    def refresh(self):\n        return 2\n\n\ndef use(s):\n    Session.refresh(s)\n    return s.refresh()\n",
        ),
    ]);
    let p = plan(&r, "session.py", "Session.refresh", "renew").unwrap();
    let out = updated(&p, "session.py");
    assert!(out.contains("class Session:\n    def renew(self):") && out.contains("return self.renew()"), "{out}");
    assert!(out.contains("class Cache:\n    def refresh(self):"), "{out}");
    assert!(out.contains("Session.renew(s)") && out.contains("return s.refresh()"), "{out}");
    assert!(p.left.iter().any(|o| o.what.contains("receiver whose type is not known")), "{:#?}", p.left);
}

#[test]
fn a_rust_method_with_a_unique_name_is_renamed_at_every_call() {
    let r = repo(&[
        ("src/auth.rs", "pub struct Auth;\n\nimpl Auth {\n    pub fn verify_user(&self) -> bool {\n        true\n    }\n\n    pub fn twice(&self) -> bool {\n        self.verify_user() && Self::verify_user(self)\n    }\n}\n"),
        ("src/main.rs", "mod auth;\nfn main() {\n    let a = auth::Auth;\n    let _ = a.verify_user();\n    let _ = auth::Auth::verify_user(&a);\n}\n"),
    ]);
    let p = plan(&r, "src/auth.rs", "Auth::verify_user", "check_user").unwrap();
    let auth = updated(&p, "src/auth.rs");
    assert!(auth.contains("pub fn check_user(&self)") && auth.contains("self.check_user() && Self::check_user(self)"), "{auth}");
    let main = updated(&p, "src/main.rs");
    assert!(main.contains("a.check_user()") && main.contains("auth::Auth::check_user(&a)"), "{main}");
}

#[test]
fn a_new_name_that_is_already_taken_is_refused() {
    let r = repo(&[("lib.rs", "pub fn login() {}\npub fn sign_in() {}\npub fn go() { login(); sign_in(); }\n")]);
    let err = plan(&r, "lib.rs", "login", "sign_in").err().unwrap();
    assert!(err.contains("already names something"), "{err}");
    let r = repo(&[("m.py", "class A:\n    def a(self):\n        pass\n\n    def b(self):\n        pass\n")]);
    let err = plan(&r, "m.py", "A.a", "b").err().unwrap();
    assert!(err.contains("already has a member called `b`"), "{err}");
}

#[test]
fn renames_it_cannot_do_safely_are_refused_with_the_reason() {
    let src = "pub struct T;\nimpl T { fn go(&self) {} }\nimpl std::fmt::Display for T {\n    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { Ok(()) }\n}\nfn outer() { fn inner() {} inner(); }\n";
    let r = repo(&[("lib.rs", src)]);
    assert!(plan(&r, "lib.rs", "impl T", "U").err().unwrap().contains("rename the type"));
    assert!(plan(&r, "lib.rs", "T::fmt", "show").err().unwrap().contains("comes from the trait"));
    assert!(plan(&r, "lib.rs", "inner", "x").err().unwrap().contains("local to a function"));
    assert!(plan(&r, "lib.rs", "outer", "fn").err().unwrap().contains("keyword"));
    assert!(plan(&r, "lib.rs", "outer", "2x").err().unwrap().contains("not a valid name"));
}

#[test]
fn a_rename_that_fails_on_one_file_leaves_every_file_as_it_was() {
    let r = repo(&[
        ("a.py", "def login():\n    pass\n"),
        ("b.py", "from a import login\nlogin()\n"),
        ("c.py", "from a import login\n\n\ndef f():\n    return login()\n"),
    ]);
    let p = plan(&r, "a.py", "login", "sign_in").unwrap();
    assert_eq!(p.writes.len(), 3);
    let before: Vec<String> = ["a.py", "b.py", "c.py"].iter().map(|f| read(&r, f)).collect();
    let writes: Vec<FileWrite> = p.writes.iter().map(|(_, w)| FileWrite { path: w.path.clone(), original: w.original.clone(), updated: w.updated.clone() }).collect();
    let last = writes.last().unwrap().path.clone();
    let fail = move |path: &Path, step: Step| step == Step::Replace && path == last;
    assert!(write::write_all_or_nothing(&writes, Some(&fail)).is_err());
    let after: Vec<String> = ["a.py", "b.py", "c.py"].iter().map(|f| read(&r, f)).collect();
    assert_eq!(before, after);
    apply(&p);
    assert!(read(&r, "c.py").contains("return sign_in()"));
}

#[test]
fn when_two_files_define_the_name_only_importers_of_the_target_change() {
    let r = repo(&[
        ("pkg/auth.py", "def login():\n    pass\n"),
        ("pkg/legacy.py", "def login():\n    pass\n"),
        ("pkg/new_app.py", "from pkg.auth import login\nlogin()\n"),
        ("pkg/old_app.py", "from pkg.legacy import login\nlogin()\n"),
        ("pkg/loose.py", "login()\n"),
    ]);
    let p = plan(&r, "pkg/auth.py", "login", "sign_in").unwrap();
    assert!(updated(&p, "pkg/new_app.py").contains("from pkg.auth import sign_in\nsign_in()"));
    let skipped: Vec<&str> = p.skipped_files.iter().map(|(f, _)| f.as_str()).collect();
    assert!(skipped.contains(&"pkg/old_app.py") && skipped.contains(&"pkg/loose.py") && skipped.contains(&"pkg/legacy.py"), "{:?}", p.skipped_files);
}

#[test]
fn a_syntax_error_elsewhere_in_a_file_does_not_block_the_rename() {
    // Each file has a syntax error in some other function.
    let r = repo(&[
        ("src/auth.rs", "pub fn login() -> bool {\n    true\n}\n\nfn parse(raw: &str) -> usize {\n    count(raw +)\n}\n"),
        ("src/main.rs", "mod auth;\nfn main() {\n    let _ = auth::login();\n}\n\nfn other(raw: &str) {\n    show(raw +);\n}\n"),
        ("src/near.rs", "fn uses(raw: &str) {\n    show(raw +);\n    crate::auth::login();\n}\n"),
    ]);
    let p = plan(&r, "src/auth.rs", "login", "sign_in").unwrap();
    assert!(updated(&p, "src/auth.rs").starts_with("pub fn sign_in() -> bool"));
    assert!(updated(&p, "src/main.rs").contains("auth::sign_in()"));
    assert!(p.skipped_files.iter().any(|(f, why)| f == "src/near.rs" && why.contains("can't read the code reliably")), "{:?}", p.skipped_files);

    // In the definition's own file, a use inside the misread stretch refuses.
    let r = repo(&[("lib.rs", "pub fn login() {}\n\nfn go(raw: &str) {\n    show(raw +);\n    login();\n}\n")]);
    assert!(plan(&r, "lib.rs", "login", "sign_in").err().unwrap().contains("syntax error"));
}

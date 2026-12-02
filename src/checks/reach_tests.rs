use super::*;
use std::process::Command;
use std::time::Duration;

fn repo(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    assert!(Command::new("git").args(["init", "-q"]).arg(dir.path()).status().unwrap().success());
    for (rel, text) in files {
        let path = dir.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    dir
}

fn run(dir: &tempfile::TempDir, rel: &str, before: &str) -> Report {
    let after = std::fs::read_to_string(dir.path().join(rel)).unwrap();
    let lang = Lang::of(rel).unwrap();
    check(dir.path(), rel, lang, before, &after, Instant::now() + Duration::from_secs(10), 500)
}

fn sites(r: &Report) -> Vec<String> {
    r.findings.iter().flat_map(|f| f.sites.iter().map(|s| format!("{}:{}", s.rel, s.line))).collect()
}

const CARGO: &str = "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";

#[test]
fn rust_arity_change_finds_callers_across_files_and_crates() {
    let dir = repo(&[
        ("Cargo.toml", CARGO),
        ("src/lib.rs", "pub mod auth;\npub mod api;\n"),
        ("src/auth.rs", "pub fn login(user: &str, pass: &str, otp: u32) -> bool { true }\n"),
        ("src/api.rs", "use crate::auth::login;\n\npub fn handle() -> bool {\n    login(\"a\", \"b\")\n}\n"),
        ("src/other.rs", "fn login(a: u8, b: u8) {}\nfn x() { login(1, 2); }\n"),
        ("tests/auth.rs", "use fixture::auth;\n\n#[test]\nfn ok() {\n    assert!(auth::login(\"a\", \"b\"));\n}\n"),
        ("tests/fine.rs", "use fixture::auth::login;\n#[test]\nfn ok() { assert!(login(\"a\", \"b\", 1)); }\n"),
    ]);
    let r = run(&dir, "src/auth.rs", "pub fn login(user: &str, pass: &str) -> bool { true }\n");
    assert_eq!(sites(&r), vec!["src/api.rs:4", "tests/auth.rs:5"]);
    let text = crate::checks::say::structural(&r, "src/auth.rs", Lang::Rust).unwrap();
    assert!(text.contains("2 callers still pass 2: src/api.rs:4, tests/auth.rs:5"), "{text}");
}

#[test]
fn a_harmless_edit_finds_nothing() {
    let dir = repo(&[
        ("Cargo.toml", CARGO),
        ("src/lib.rs", "pub mod auth;\n"),
        ("src/auth.rs", "pub fn login(user: &str) -> bool {\n    !user.is_empty()\n}\n"),
        ("src/api.rs", "use crate::auth::login;\nfn h() { login(\"a\"); }\n"),
    ]);
    let r = run(&dir, "src/auth.rs", "pub fn login(user: &str) -> bool { true }\n");
    assert!(r.findings.is_empty() && r.broken_at.is_none());
    assert!(crate::checks::say::structural(&r, "src/auth.rs", Lang::Rust).is_none());
}

#[test]
fn rust_methods_count_only_when_they_can_be_placed() {
    let dir = repo(&[
        ("Cargo.toml", CARGO),
        ("src/lib.rs", "pub mod auth;\npub mod api;\n"),
        ("src/auth.rs", "pub struct Auth;\nimpl Auth {\n    pub fn sign_on(&self, a: u8, b: u8) {}\n    pub fn new(a: u8, b: u8) -> Self { Auth }\n}\n"),
        ("src/api.rs", "use crate::auth::Auth;\nfn h(x: &Auth) {\n    x.sign_on(1);\n    let a = Auth::new(1);\n    let v = Vec::new();\n}\n"),
    ]);
    let before = "pub struct Auth;\nimpl Auth {\n    pub fn sign_on(&self, a: u8) {}\n    pub fn new(a: u8) -> Self { Auth }\n}\n";
    let r = run(&dir, "src/auth.rs", before);
    let mut got = sites(&r);
    got.sort();
    assert_eq!(got, vec!["src/api.rs:3", "src/api.rs:4"]);
}

#[test]
fn rust_removal_and_privacy_reach_imports_and_type_uses() {
    let dir = repo(&[
        ("Cargo.toml", CARGO),
        ("src/lib.rs", "pub mod auth;\npub mod api;\n"),
        ("src/auth.rs", "fn token() -> u8 { 1 }\npub mod inner { pub fn deep() { super::token(); } }\n"),
        ("src/auth/extra.rs", "fn e() { super::token(); }\n"),
        ("src/api.rs", "use crate::auth::{token, Session};\nfn h(s: Session) { token(); }\n"),
    ]);
    let before = "pub struct Session;\npub fn token() -> u8 { 1 }\npub mod inner { pub fn deep() { super::token(); } }\n";
    let r = run(&dir, "src/auth.rs", before);
    let gone = r.findings.iter().find(|f| f.change.def().name == "Session").expect("Session gone");
    let at: Vec<usize> = gone.sites.iter().map(|s| s.line).collect();
    assert_eq!(at, vec![1, 2]);
    let narrowed = r.findings.iter().find(|f| f.change.def().name == "token").expect("token narrowed");
    let at: Vec<String> = narrowed.sites.iter().map(|s| format!("{}:{}", s.rel, s.line)).collect();
    assert_eq!(at, vec!["src/api.rs:1", "src/api.rs:2"], "submodules still see a private item");
}

#[test]
fn rename_is_reported_with_the_new_name() {
    let dir = repo(&[
        ("auth.py", "def sign_in(user):\n    return user\n"),
        ("api.py", "from auth import login\n\nlogin('a')\n"),
    ]);
    let r = run(&dir, "auth.py", "def login(user):\n    return user\n");
    assert_eq!(sites(&r), vec!["api.py:1", "api.py:3"]);
    let text = crate::checks::say::structural(&r, "auth.py", Lang::Python).unwrap();
    assert!(text.contains("was renamed to `sign_in`"), "{text}");
}

#[test]
fn python_module_calls_keywords_and_unrelated_files() {
    let dir = repo(&[
        ("pkg/auth.py", "def login(user, *, otp):\n    return user\n"),
        ("pkg/api.py", "from pkg import auth\n\ndef h():\n    auth.login('a')\n    auth.login('a', otp=1)\n"),
        ("pkg/other.py", "def login(x):\n    pass\nlogin(1)\n"),
        ("pkg/elsewhere.py", "import json\nclient.login('a')\n"),
        ("tests/test_auth.py", "from pkg.auth import login\n\ndef test_ok():\n    assert login('a')\n"),
    ]);
    let r = run(&dir, "pkg/auth.py", "def login(user):\n    return user\n");
    assert_eq!(sites(&r), vec!["pkg/api.py:4", "tests/test_auth.py:4"]);
}

#[test]
fn python_constructor_change_reaches_instantiations() {
    let dir = repo(&[
        ("client.py", "class Client:\n    def __init__(self, url, key):\n        self.url = url\n"),
        ("main.py", "from client import Client\nc = Client('http://x')\nd = Client('u', 'k')\n"),
    ]);
    let r = run(&dir, "client.py", "class Client:\n    def __init__(self, url):\n        self.url = url\n");
    assert_eq!(sites(&r), vec!["main.py:2"]);
    let text = crate::checks::say::structural(&r, "client.py", Lang::Python).unwrap();
    assert!(text.contains("`Client`'s constructor in client.py now takes 2 arguments (it took 1 argument)"), "{text}");
}

#[test]
fn typescript_imports_namespaces_and_unexports() {
    let dir = repo(&[
        ("src/auth.ts", "function login(user: string, pass: string): boolean { return true; }\nexport function check(a: number, b: number) { return login('a', 'b'); }\n"),
        ("src/api.ts", "import { login, check } from './auth';\nlogin('a', 'b');\ncheck(1);\n"),
        ("src/ns.ts", "import * as auth from './auth';\nauth.check(1);\n"),
        ("src/unrelated.ts", "import { check } from './checker';\ncheck(1);\n"),
    ]);
    let before = "export function login(user: string, pass: string): boolean { return true; }\nexport function check(a: number) { return login('a', 'b'); }\n";
    let r = run(&dir, "src/auth.ts", before);
    let mut got = sites(&r);
    got.sort();
    assert_eq!(got, vec!["src/api.ts:1", "src/api.ts:2", "src/api.ts:3", "src/ns.ts:2"]);
    let text = crate::checks::say::structural(&r, "src/auth.ts", Lang::TypeScript).unwrap();
    assert!(text.contains("is no longer exported"), "{text}");
    assert!(text.contains("`check` in src/auth.ts now takes 2 arguments (it took 1 argument)"), "{text}");
}

#[test]
fn same_file_callers_are_read_from_the_new_text() {
    let dir = repo(&[("a.py", "def f(a, b):\n    pass\n\ndef g():\n    f(1)\n    f(1, 2)\n")]);
    let r = run(&dir, "a.py", "def f(a):\n    pass\n\ndef g():\n    f(1)\n    f(1, 2)\n");
    assert_eq!(sites(&r), vec!["a.py:5"]);
    let text = crate::checks::say::structural(&r, "a.py", Lang::Python).unwrap();
    assert!(text.contains("1 caller still passes 1: line 5"), "{text}");
}

#[test]
fn an_edit_that_breaks_the_syntax_says_where() {
    let dir = repo(&[("a.rs", "fn ok() {}\nfn broken( {\n")]);
    let r = run(&dir, "a.rs", "fn ok() {}\n");
    assert_eq!(r.broken_at, Some(2));
    assert!(r.findings.is_empty());
}

#[test]
fn spread_calls_are_not_judged() {
    let dir = repo(&[
        ("a.ts", "export function f(a: number, b: number) {}\n"),
        ("b.ts", "import { f } from './a';\nf(...xs);\nf(1);\n"),
    ]);
    let r = run(&dir, "a.ts", "export function f(a: number) {}\n");
    assert_eq!(sites(&r), vec!["b.ts:3"]);
}

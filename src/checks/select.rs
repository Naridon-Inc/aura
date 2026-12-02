//! Choosing the tests an edit could have broken.
//!
//! A test is picked when it calls a changed definition, or calls a function
//! that calls one (one step out, so a test of `api::handle` runs when
//! `auth::login` underneath it changes). Changed tests run themselves. Tests
//! are found the same way callers are: a word search, then a parse of each
//! file that mentions a name. Nothing is picked by guessing from file names.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::callers::{self, Scanned};
use super::syntax::{analyze, Analysis, Form, Lang};

/// One test, as its runner names it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TestId {
    /// File, from the repo root.
    pub rel: String,
    /// The test's own name: a function name, or a `test("...")` title.
    pub name: String,
    /// The class (Python) or `describe` block (TS/JS) it sits in.
    pub container: Option<String>,
}

impl TestId {
    pub fn lang(&self) -> Option<Lang> {
        Lang::of(&self.rel)
    }
}

/// A definition whose tests are wanted, by name.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Symbol {
    pub rel: String,
    pub name: String,
    pub container: Option<String>,
    /// A test itself: it runs, rather than being looked up.
    pub test: bool,
}

#[derive(Debug, Default)]
pub struct Selection {
    /// Each test, with the changed symbols it covers (by display name).
    pub tests: BTreeMap<TestId, BTreeSet<String>>,
    /// Changed symbols no test reaches.
    pub uncovered: BTreeSet<String>,
    /// The search stopped early, so some tests may be missing.
    pub truncated: bool,
}

/// Method names too common to follow: a call to `x.get()` doesn't say
/// which `get` it means.
const VAGUE: &[&str] = &["new", "get", "set", "run", "call", "from", "into", "default", "clone", "len", "map", "iter", "next", "init"];

pub fn display(s: &Symbol) -> String {
    match &s.container {
        Some(c) if Lang::of(&s.rel) == Some(Lang::Rust) => format!("{c}::{}", s.name),
        Some(c) => format!("{c}.{}", s.name),
        None => s.name.clone(),
    }
}

pub fn select(root: &Path, symbols: &[Symbol], deadline: Instant, max_files: usize) -> Selection {
    let mut sel = Selection::default();
    let mut wanted: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for s in symbols {
        if s.test {
            let id = TestId { rel: s.rel.clone(), name: s.name.clone(), container: s.container.clone() };
            sel.tests.entry(id).or_default().insert(format!("the test `{}`", s.name));
        } else {
            wanted.entry(s.name.clone()).or_default().insert(display(s));
        }
    }
    if wanted.is_empty() {
        return sel;
    }
    let all: BTreeSet<String> = wanted.values().flatten().cloned().collect();
    let names: HashSet<String> = wanted.keys().cloned().collect();
    let first = callers::scan(root, &names, &HashSet::new(), deadline, max_files, &|_, _| true);
    sel.truncated |= first.truncated;

    // One step out: functions (not tests) that call a changed name.
    let mut via: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for file in &first.files {
        for (caller, called) in callers_of(&file.analysis, &names) {
            let covered = wanted.get(&called).cloned().unwrap_or_default();
            if caller.test {
                let id = test_id(file, caller);
                sel.tests.entry(id).or_default().extend(covered);
            } else if !names.contains(&caller.name) && !VAGUE.contains(&caller.name.as_str()) {
                via.entry(caller.name.clone()).or_default().extend(covered);
            }
        }
    }
    if !via.is_empty() {
        let names2: HashSet<String> = via.keys().cloned().collect();
        let second = callers::scan(root, &names2, &HashSet::new(), deadline, max_files, &|_, _| true);
        sel.truncated |= second.truncated;
        for file in &second.files {
            for (caller, called) in callers_of(&file.analysis, &names2) {
                if caller.test {
                    let covered = via.get(&called).cloned().unwrap_or_default();
                    sel.tests.entry(test_id(file, caller)).or_default().extend(covered);
                }
            }
        }
    }
    let reached: BTreeSet<String> = sel.tests.values().flatten().cloned().collect();
    sel.uncovered = all.difference(&reached).cloned().collect();
    sel
}

fn test_id(file: &Scanned, def: &super::syntax::Def) -> TestId {
    TestId { rel: file.rel.clone(), name: def.name.clone(), container: def.container.clone() }
}

/// (definition a call or reference sits in, name it uses) for each use of
/// one of `names` inside a definition.
fn callers_of<'a>(a: &'a Analysis, names: &HashSet<String>) -> Vec<(&'a super::syntax::Def, String)> {
    let mut out = Vec::new();
    for c in &a.calls {
        let vague_member = matches!(c.form, Form::Member(_)) && VAGUE.contains(&c.name.as_str());
        if vague_member || !names.contains(&c.name) {
            continue;
        }
        if let Some(i) = c.caller {
            out.push((&a.defs[i], c.name.clone()));
        }
    }
    for r in &a.refs {
        if let (Some(i), true) = (r.caller, names.contains(&r.name)) {
            out.push((&a.defs[i], r.name.clone()));
        }
    }
    out
}

/// The symbols an edit touched, read from the file before and after it.
pub fn symbols_of_edit(rel: &str, lang: Lang, before: &str, after: &str) -> Vec<Symbol> {
    let (Some(b), Some(a)) = (analyze(before, lang, None), analyze(after, lang, None)) else { return Vec::new() };
    super::structural::edited(&b, &a)
        .into_iter()
        .map(|e| Symbol { rel: rel.to_string(), name: e.name, container: e.container, test: e.test })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::Duration;

    fn repo(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        assert!(Command::new("git").args(["init", "-q"]).arg(dir.path()).status().unwrap().success());
        for (rel, text) in files {
            let p = dir.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        dir
    }

    fn sym(rel: &str, name: &str) -> Symbol {
        Symbol { rel: rel.into(), name: name.into(), container: None, test: false }
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    #[test]
    fn direct_tests_and_tests_of_direct_callers_are_picked() {
        let dir = repo(&[
            ("src/auth.rs", "pub fn login(a: u8) -> bool { a > 0 }\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn logs_in() { assert!(super::login(1)); }\n}\n"),
            ("src/api.rs", "pub fn handle() -> bool { crate::auth::login(2) }\n"),
            ("tests/api.rs", "#[test]\nfn handles() { assert!(fixture::api::handle()); }\n#[test]\nfn unrelated() {}\n"),
            ("tests/other.rs", "#[test]\nfn other() { assert!(true); }\n"),
        ]);
        let sel = select(dir.path(), &[sym("src/auth.rs", "login")], soon(), 100);
        let picked: Vec<(String, String)> = sel.tests.keys().map(|t| (t.rel.clone(), t.name.clone())).collect();
        assert_eq!(picked, vec![("src/auth.rs".into(), "logs_in".into()), ("tests/api.rs".into(), "handles".into())]);
        assert!(sel.tests.values().all(|s| s.contains("login")));
        assert!(sel.uncovered.is_empty());
    }

    #[test]
    fn python_tests_in_classes_and_uncovered_symbols() {
        let dir = repo(&[
            ("app/auth.py", "def login(u):\n    return u\n\ndef logout(u):\n    return u\n"),
            ("tests/test_auth.py", "from app.auth import login\n\nclass TestAuth:\n    def test_login(self):\n        assert login('a')\n"),
        ]);
        let sel = select(dir.path(), &[sym("app/auth.py", "login"), sym("app/auth.py", "logout")], soon(), 100);
        let ids: Vec<&TestId> = sel.tests.keys().collect();
        assert_eq!(ids.len(), 1);
        assert_eq!((ids[0].name.as_str(), ids[0].container.as_deref()), ("test_login", Some("TestAuth")));
        assert_eq!(sel.uncovered.iter().collect::<Vec<_>>(), vec!["logout"]);
    }

    #[test]
    fn script_test_blocks_are_picked_by_title() {
        let dir = repo(&[
            ("src/auth.ts", "export function login(a: string) { return a.length > 0; }\n"),
            ("src/auth.test.ts", "import { login } from './auth';\nimport { test, expect } from 'bun:test';\ntest('logs in', () => { expect(login('a')).toBe(true); });\ntest('nothing', () => {});\n"),
        ]);
        let sel = select(dir.path(), &[sym("src/auth.ts", "login")], soon(), 100);
        let names: Vec<&str> = sel.tests.keys().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["logs in"]);
    }

    #[test]
    fn an_edited_test_runs_itself() {
        let dir = repo(&[("tests/a.rs", "#[test]\nfn t() {}\n")]);
        let s = Symbol { rel: "tests/a.rs".into(), name: "t".into(), container: None, test: true };
        let sel = select(dir.path(), &[s], soon(), 100);
        assert_eq!(sel.tests.len(), 1);
        assert!(sel.uncovered.is_empty());
    }

    #[test]
    fn symbols_of_an_edit_are_its_changed_definitions() {
        let s = symbols_of_edit("a.py", Lang::Python, "def f():\n    return 1\n\ndef g():\n    pass\n", "def f():\n    return 2\n\ndef g():\n    pass\n");
        assert_eq!(s, vec![sym("a.py", "f")]);
    }
}

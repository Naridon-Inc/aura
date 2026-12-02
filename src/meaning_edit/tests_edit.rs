//! Finding, reading and replacing one definition.

use std::path::Path;

use serde_json::json;

use super::bookkeeping::Recorder;
use super::edit::{self, Refusal};
use super::tools;
use super::write::{self, FileWrite, Step};
use crate::parser::SemanticParser;

fn p() -> SemanticParser {
    SemanticParser::new().unwrap()
}

fn plan(src: &str, ext: &str, symbol: &str, new: &str, hash: Option<&str>) -> Result<edit::EditPlan, Refusal> {
    edit::plan(&mut p(), src, ext, symbol, new, hash)
}

fn hash_of(src: &str, ext: &str, symbol: &str) -> String {
    match edit::locate(&mut p(), src, ext, symbol) {
        Ok((_, found)) => found.hash,
        Err(r) => panic!("{symbol} not found: {r:?}"),
    }
}

const AUTH_RS: &str = r#"use std::fmt;

pub struct Auth {
    users: Vec<String>,
}

impl Auth {
    /// Checks a user.
    #[inline]
    pub fn login(&self, name: &str) -> bool {
        self.users.iter().any(|u| u == name)
    }

    pub fn new() -> Self {
        Auth { users: Vec::new() }
    }
}

pub struct Token(String);

impl Token {
    pub fn new(s: &str) -> Self {
        Token(s.to_string())
    }
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

pub fn login(name: &str) -> bool {
    !name.is_empty()
}
"#;

#[test]
fn a_qualified_method_is_replaced_and_keeps_its_attributes_and_indentation() {
    let new = "pub fn login(&self, name: &str) -> bool {\n    let name = name.trim();\n    self.users.iter().any(|u| u == name)\n}";
    let out = plan(AUTH_RS, "rs", "Auth::login", new, None).unwrap();
    assert!(out.new_text.contains(
        "    /// Checks a user.\n    #[inline]\n    pub fn login(&self, name: &str) -> bool {\n        let name = name.trim();\n        self.users.iter().any(|u| u == name)\n    }\n"
    ), "{}", out.new_text);
    // The free function of the same name is untouched.
    assert!(out.new_text.contains("pub fn login(name: &str) -> bool {\n    !name.is_empty()\n}"));
    assert_eq!(out.qualified, "Auth::login");
    assert_eq!(out.old_lines, (8, 12));
    assert_eq!(out.new_lines, (8, 13));
    assert_ne!(out.old_hash, out.new_hash);
}

#[test]
fn a_bare_name_means_the_top_level_definition_when_one_is() {
    let out = plan(AUTH_RS, "rs", "login", "pub fn login(name: &str) -> bool {\n    name.len() > 1\n}", None).unwrap();
    assert!(out.new_text.ends_with("pub fn login(name: &str) -> bool {\n    name.len() > 1\n}\n"), "{}", out.new_text);
    assert!(out.new_text.contains("self.users.iter().any(|u| u == name)"), "the method stays");
}

#[test]
fn an_ambiguous_name_lists_every_candidate_and_writes_nothing() {
    match plan(AUTH_RS, "rs", "new", "fn new() -> Self { todo() }", None) {
        Err(Refusal::Ambiguous(list)) => {
            assert_eq!(list.len(), 2, "{list:?}");
            assert!(list.iter().any(|c| c.starts_with("fn Auth::new")), "{list:?}");
            assert!(list.iter().any(|c| c.starts_with("fn Token::new")), "{list:?}");
        }
        other => panic!("expected Ambiguous, got {other:?}"),
    }
    let text = tools::refusal_text(plan(AUTH_RS, "rs", "new", "fn x() {}", None).unwrap_err(), "new", "rs");
    assert!(text.contains("Auth::new") && text.contains("Token::new") && text.contains("say which"), "{text}");
    // Qualified, it resolves.
    assert!(plan(AUTH_RS, "rs", "Token::new", "pub fn new(s: &str) -> Self {\n    Token(s.into())\n}", None).is_ok());
}

#[test]
fn trait_impls_are_named_the_way_people_write_them() {
    let by_trait = edit::locate(&mut p(), AUTH_RS, "rs", "impl Display for Token").map(|(_, f)| f.def.kind);
    assert_eq!(by_trait.unwrap(), "impl_item");
    let method = edit::locate(&mut p(), AUTH_RS, "rs", "<Token as Display>::fmt").map(|(_, f)| f.def.label("rs"));
    assert_eq!(method.unwrap(), "fn <Token as Display>::fmt");
    // `impl Token` alone is the inherent impl, not the trait one.
    let inherent = edit::locate(&mut p(), AUTH_RS, "rs", "impl Token").map(|(_, f)| f.def.trait_name);
    assert!(matches!(inherent, Ok(None)), "{inherent:?}");
}

#[test]
fn text_that_drifted_around_the_definition_still_edits_it() {
    let hash = hash_of(AUTH_RS, "rs", "Auth::login");
    // A formatter ran and a teammate added code above it since it was read.
    let drifted = AUTH_RS
        .replace("use std::fmt;\n", "use std::fmt;\nuse std::collections::HashMap;\n\nfn helper(m: &HashMap<u8, u8>) -> usize {\n    m.len()\n}\n")
        .replace("Auth { users: Vec::new() }", "Auth {\n            users: Vec::new(),\n        }")
        // Comment changes are not drift either.
        .replace("/// Checks a user.", "/// Checks whether a user is known.");
    let out = plan(&drifted, "rs", "Auth::login", "pub fn login(&self, name: &str) -> bool {\n    false\n}", Some(&hash)).unwrap();
    assert!(out.new_text.contains("    #[inline]\n    pub fn login(&self, name: &str) -> bool {\n        false\n    }"), "{}", out.new_text);
    assert!(out.new_text.contains("fn helper(m: &HashMap<u8, u8>)"), "the drifted code is kept");
    assert!(out.new_text.contains("users: Vec::new(),\n        }"), "the reformat is kept");
}

#[test]
fn a_hash_mismatch_refuses_and_returns_the_current_body() {
    let hash = hash_of(AUTH_RS, "rs", "Auth::login");
    let changed = AUTH_RS.replace("self.users.iter().any(|u| u == name)", "self.users.contains(&name.to_string())");
    match plan(&changed, "rs", "Auth::login", "pub fn login(&self) -> bool { true }", Some(&hash)) {
        Err(Refusal::Drifted { current_hash, current_source, lines }) => {
            assert_ne!(current_hash, hash);
            assert!(current_source.contains("self.users.contains(&name.to_string())"), "{current_source}");
            assert!(current_source.starts_with("    /// Checks a user."), "{current_source}");
            assert_eq!(lines, (8, 12));
        }
        other => panic!("expected Drifted, got {other:?}"),
    }
}

#[test]
fn an_edit_that_breaks_the_parse_is_refused_and_the_file_is_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("auth.rs");
    std::fs::write(&file, AUTH_RS).unwrap();
    let reply = tools::edit_symbol(
        &json!({ "file": file.to_str().unwrap(), "symbol": "Auth::login", "why": "test", "new_source": "pub fn login(&self -> bool {\n    true\n" }),
        &Recorder::silent(),
    );
    assert_eq!(reply["isError"], true, "{reply}");
    let text = reply["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("would no longer parse") && text.contains("line "), "{text}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), AUTH_RS, "file untouched");
    let leftovers: Vec<_> = std::fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(leftovers.len(), 1, "no temp files left: {leftovers:?}");
}

#[test]
fn the_tool_writes_the_file_and_reports_what_it_did() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("auth.rs");
    std::fs::write(&file, AUTH_RS).unwrap();
    let path = file.to_str().unwrap();
    let read = tools::symbol_source(&json!({ "file": path, "symbol": "Auth::login" }));
    let text = read["content"][0]["text"].as_str().unwrap();
    let hash = text.lines().find_map(|l| l.strip_prefix("hash: ")).unwrap().to_string();
    assert!(text.contains("lines: 8-12") && text.contains("```rust\n    /// Checks a user."), "{text}");
    let reply = tools::edit_symbol(
        &json!({ "file": path, "symbol": "Auth::login", "why": "test", "expect_hash": hash,
                 "new_source": "pub fn login(&self, name: &str) -> bool {\n    let ok = self.users.iter().any(|u| u == name);\n    ok\n}" }),
        &Recorder::silent(),
    );
    let text = reply["content"][0]["text"].as_str().unwrap();
    assert!(reply.get("isError").is_none(), "{text}");
    assert!(text.starts_with("replaced `Auth::login` in auth.rs, 5 → 6 lines"), "{text}");
    assert!(text.contains(&format!("old_hash: {hash}")) && text.contains("new_hash: ast1_"), "{text}");
    assert!(std::fs::read_to_string(&file).unwrap().contains("        let ok = self.users.iter().any(|u| u == name);\n        ok\n"));
}

#[test]
fn crlf_files_stay_crlf() {
    let src = AUTH_RS.replace('\n', "\r\n");
    let out = plan(&src, "rs", "login", "pub fn login(name: &str) -> bool {\n    true\n}", None).unwrap();
    assert!(out.new_text.ends_with("pub fn login(name: &str) -> bool {\r\n    true\r\n}\r\n"), "{:?}", &out.new_text[out.new_text.len() - 60..]);
    assert_eq!(out.new_text.matches('\n').count(), out.new_text.matches("\r\n").count(), "no bare LF");
}

#[test]
fn new_source_with_its_own_doc_comment_replaces_the_old_one() {
    let out = plan(AUTH_RS, "rs", "Auth::login", "/// Always yes.\npub fn login(&self, _n: &str) -> bool {\n    true\n}", None).unwrap();
    assert!(out.new_text.contains("    /// Always yes.\n    pub fn login(&self, _n: &str) -> bool {"), "{}", out.new_text);
    assert!(!out.new_text.contains("Checks a user") && !out.new_text.contains("#[inline]"), "{}", out.new_text);
}

#[test]
fn a_definition_pasted_with_the_files_own_indentation_is_not_indented_twice() {
    let pasted = "pub fn login(&self, name: &str) -> bool {\n        name == \"root\"\n    }";
    let out = plan(AUTH_RS, "rs", "Auth::login", pasted, None).unwrap();
    assert!(out.new_text.contains("    pub fn login(&self, name: &str) -> bool {\n        name == \"root\"\n    }\n"), "{}", out.new_text);
}

#[test]
fn empty_or_definitionless_source_is_refused() {
    assert!(matches!(plan(AUTH_RS, "rs", "login", "  \n", None), Err(Refusal::BadSource(_))));
    assert!(matches!(plan(AUTH_RS, "rs", "login", "// gone", None), Err(Refusal::BadSource(_))));
}

#[test]
fn a_file_that_does_not_parse_says_so_instead_of_guessing() {
    let broken = "fn ok() {}\n\nfn login( {\n";
    match edit::locate(&mut p(), broken, "rs", "login") {
        Err(Refusal::Unparsable(why)) => assert!(why.contains("syntax error"), "{why}"),
        other => panic!("expected Unparsable, got {:?}", other.map(|(_, f)| f.def.name)),
    }
    let text = tools::refusal_text(edit::locate(&mut p(), broken, "rs", "login").err().unwrap(), "login", "rs");
    assert!(text.contains("Use a normal text edit"), "{text}");
}

#[test]
fn the_hash_is_the_graphs_own_content_hash() {
    let nodes = p().parse_file(AUTH_RS, "rs").unwrap();
    let graph = nodes.iter().find(|n| n.identifier.as_deref() == Some("login") && n.start_line == Some(33)).unwrap();
    assert_eq!(hash_of(AUTH_RS, "rs", "login"), graph.content_hash);
}

const SESSION_TS: &str = r#"import { api } from "./api";

export class Session {
  @logged
  refresh(force: boolean): Promise<void> {
    return api.refresh(force);
  }

  close() {}
}

export const handler = (req: Request) => {
  return new Response("ok");
};

export function login(user: string): boolean {
  return user.length > 0;
}
"#;

#[test]
fn typescript_methods_arrow_constants_and_exports() {
    let out = plan(SESSION_TS, "ts", "Session.refresh", "refresh(force: boolean): Promise<void> {\n  return api.refresh(!force);\n}", None).unwrap();
    assert!(out.new_text.contains("  @logged\n  refresh(force: boolean): Promise<void> {\n    return api.refresh(!force);\n  }\n"), "{}", out.new_text);

    let out = plan(SESSION_TS, "ts", "handler", "const handler = (req: Request) => new Response(req.url);", None).unwrap();
    assert!(out.new_text.contains("export const handler = (req: Request) => new Response(req.url);\n"), "{}", out.new_text);

    let out = plan(SESSION_TS, "ts", "login", "export function login(user: string): boolean {\n  return !!user;\n}", None).unwrap();
    assert!(out.new_text.contains("export function login(user: string): boolean {\n  return !!user;\n}\n"), "{}", out.new_text);
    assert!(!out.new_text.contains("export export"), "{}", out.new_text);
}

const AUTH_PY: &str = r#"import functools


class Session:
    """A login session."""

    @functools.cache
    def refresh(self, force=False):
        return self._token(force)

    def _token(self, force):
        return "t"


def login(user):
    return bool(user)
"#;

#[test]
fn python_decorated_methods_keep_their_decorators_and_depth() {
    let out = plan(AUTH_PY, "py", "Session.refresh", "def refresh(self, force=False):\n    if force:\n        return None\n    return self._token(force)", None).unwrap();
    assert!(out.new_text.contains(
        "    @functools.cache\n    def refresh(self, force=False):\n        if force:\n            return None\n        return self._token(force)\n"
    ), "{}", out.new_text);
    let out = plan(AUTH_PY, "py", "login", "def login(user):\n    return user is not None", None).unwrap();
    assert!(out.new_text.ends_with("def login(user):\n    return user is not None\n"), "{}", out.new_text);
}

#[test]
fn new_source_holding_more_than_the_definition_is_refused() {
    let err = plan(AUTH_PY, "py", "login", "def login(user):\n    return True\n\nprint(login)", None).unwrap_err();
    match err {
        Refusal::BadSource(why) => assert!(why.contains("more than the one definition") && why.contains("print(login)"), "{why}"),
        other => panic!("expected BadSource, got {other:?}"),
    }
    assert!(matches!(plan(AUTH_RS, "rs", "login", "fn login() {}\nfn extra() {}", None), Err(Refusal::BadSource(_))));
    // A trailing comment is fine.
    assert!(plan(AUTH_RS, "rs", "login", "pub fn login(_n: &str) -> bool {\n    true\n}\n// done", None).is_ok());
}

#[test]
fn removed_members_are_reported() {
    let out = plan(AUTH_PY, "py", "Session", "class Session:\n    def refresh(self, force=False):\n        return None", None).unwrap();
    assert_eq!(out.removed, vec!["function Session::_token".to_string()], "{:?}", out.removed);
}

fn three(dir: &Path) -> Vec<FileWrite> {
    ["a.rs", "b.rs", "c.rs"]
        .iter()
        .map(|n| {
            let path = dir.join(n);
            std::fs::write(&path, format!("// {n} before\n")).unwrap();
            FileWrite { path, original: format!("// {n} before\n"), updated: format!("// {n} after\n") }
        })
        .collect()
}

fn contents(files: &[FileWrite]) -> Vec<String> {
    files.iter().map(|f| std::fs::read_to_string(&f.path).unwrap()).collect()
}

#[test]
fn a_multi_file_write_that_fails_part_way_puts_every_file_back() {
    let dir = tempfile::tempdir().unwrap();
    let files = three(dir.path());
    let fail_third = |p: &Path, step: Step| step == Step::Replace && p.ends_with("c.rs");
    let err = write::write_all_or_nothing(&files, Some(&fail_third)).unwrap_err();
    assert!(err.contains("c.rs") && err.contains("put back"), "{err}");
    assert_eq!(contents(&files), vec!["// a.rs before\n", "// b.rs before\n", "// c.rs before\n"]);
    let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(names.len(), 3, "temp files cleaned up: {names:?}");

    write::write_all_or_nothing(&files, None).unwrap();
    assert_eq!(contents(&files), vec!["// a.rs after\n", "// b.rs after\n", "// c.rs after\n"]);
}

#[cfg(unix)]
#[test]
fn a_real_disk_failure_changes_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let locked = dir.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    let mut files = three(dir.path());
    let path = locked.join("d.rs");
    std::fs::write(&path, "// d before\n").unwrap();
    files.push(FileWrite { path, original: "// d before\n".into(), updated: "// d after\n".into() });
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    let result = write::write_all_or_nothing(&files, None);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    let err = result.unwrap_err();
    assert!(err.contains("d.rs") && err.contains("nothing was changed"), "{err}");
    assert_eq!(contents(&files), vec!["// a.rs before\n", "// b.rs before\n", "// c.rs before\n", "// d before\n"]);
}

#[test]
fn a_file_changed_after_planning_is_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let files = three(dir.path());
    std::fs::write(&files[1].path, "// someone else's edit\n").unwrap();
    let err = write::write_all_or_nothing(&files, None).unwrap_err();
    assert!(err.contains("changed while"), "{err}");
    assert_eq!(contents(&files), vec!["// a.rs before\n", "// someone else's edit\n", "// c.rs before\n"]);
}

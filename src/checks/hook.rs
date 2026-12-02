//! `aura checks hook`: Claude Code's PostToolUse hook.
//!
//! On an Edit, Write or MultiEdit it compares the file before and after the
//! edit and says which callers the edit left behind. On every tool call it
//! also hands over whatever the background checks found since the last one.
//! Both go back as `hookSpecificOutput.additionalContext`, the only hook
//! output Claude reads after a tool call. When nothing broke and nothing is
//! waiting it prints nothing at all.
//!
//! It never fails the tool call: any error is silence and exit 0.

use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::store::{self, Edit, Store};
use super::syntax::Lang;
use super::{reach, say, select};

const MAX_INPUT: u64 = 16 << 20;
/// Biggest file checked; a generated file past this is left alone.
const MAX_FILE: u64 = 2 << 20;
/// What the caller search may spend, counted from the hook's start.
const STRUCTURAL_TIME: Duration = Duration::from_millis(80);
const STRUCTURAL_FILES: usize = 400;
/// `AURA_CHECKS=0` turns every check off for this process.
const OFF_ENV: &str = "AURA_CHECKS";

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let started = Instant::now();
    let mut input = String::new();
    let _ = std::io::stdin().take(MAX_INPUT).read_to_string(&mut input);
    if let Some(text) = respond(&input, started) {
        let out = serde_json::json!({
            "hookSpecificOutput": { "hookEventName": "PostToolUse", "additionalContext": text }
        });
        println!("{out}");
    }
    Ok(())
}

/// What to tell the agent about this tool call, if anything.
pub fn respond(input: &str, started: Instant) -> Option<String> {
    if matches!(std::env::var(OFF_ENV).as_deref(), Ok("0") | Ok("off") | Ok("false") | Ok("no")) {
        return None;
    }
    let v: Value = serde_json::from_str(input).ok()?;
    // cursor-agent runs Claude's hooks with its own payload and doesn't read
    // this output; its calls carry a `generation_id`.
    if v.get("generation_id").is_some() {
        return None;
    }
    if v.get("hook_event_name").and_then(Value::as_str).is_some_and(|e| e != "PostToolUse") {
        return None;
    }
    let session = v.get("session_id").and_then(Value::as_str).unwrap_or("");
    let cwd = v.get("cwd").and_then(Value::as_str).map(PathBuf::from);
    let tool = v.get("tool_name").and_then(Value::as_str).unwrap_or("");
    let edited = matches!(tool, "Edit" | "Write" | "MultiEdit")
        .then(|| v.get("tool_input").and_then(|i| i.get("file_path")).and_then(Value::as_str))
        .flatten()
        .map(|f| match &cwd {
            Some(c) if Path::new(f).is_relative() => c.join(f),
            _ => PathBuf::from(f),
        });

    let mut roots: Vec<PathBuf> = Vec::new();
    for start in edited.iter().chain(cwd.iter()) {
        if let Some(root) = repo_root(start) {
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
    }
    let mut parts = Vec::new();
    if let (Some(path), Some(root)) = (&edited, roots.first()) {
        if let Some(text) = check_edit(root, path, tool, &v, session, started) {
            parts.push(text);
        }
    }
    if !session.is_empty() {
        for root in &roots {
            if let Some(store) = Store::for_repo(root) {
                parts.extend(store.collect(session).into_iter().map(|d| d.text));
            }
        }
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

fn check_edit(root: &Path, path: &Path, tool: &str, v: &Value, session: &str, started: Instant) -> Option<String> {
    let rel = relative(root, path)?;
    let lang = Lang::of(&rel)?;
    let settings = crate::repo_settings::load(root).checks;
    if !settings.structural && !settings.tests {
        return None;
    }
    if std::fs::metadata(path).ok()?.len() > MAX_FILE {
        return None;
    }
    let after = std::fs::read_to_string(path).ok()?;
    let before = before_text(tool, v, &after).or_else(|| committed(root, &rel))?;
    if before == after {
        return None;
    }
    let mut said = None;
    if settings.structural {
        let report = reach::check(root, &rel, lang, &before, &after, started + STRUCTURAL_TIME, STRUCTURAL_FILES);
        said = say::structural(&report, &rel, lang);
    }
    if settings.tests {
        let symbols = select::symbols_of_edit(&rel, lang, &before, &after);
        if !symbols.is_empty() {
            if let Some(store) = Store::for_repo(root) {
                let edit = Edit { rel: rel.clone(), symbols, session: session.to_string(), at_ms: store::now_ms() };
                if store.queue(edit, run_env()).is_ok() {
                    kick(root, &store);
                }
            }
        }
    }
    said
}

/// The file as it was before this tool call, from what Claude sent.
pub fn before_text(tool: &str, v: &Value, after: &str) -> Option<String> {
    let response = v.get("tool_response");
    let input = v.get("tool_input");
    if let Some(original) = response.and_then(|r| r.get("originalFile").or_else(|| r.get("originalFileContents"))).and_then(Value::as_str) {
        return Some(original.to_string());
    }
    if tool == "Write" {
        // A Write that made the file had nothing before it.
        return response.and_then(|r| r.get("type")).and_then(Value::as_str).filter(|t| *t == "create").map(|_| String::new());
    }
    // Undo the edit on the text it produced.
    let edits: Vec<&Value> = match tool {
        "Edit" => input.into_iter().collect(),
        "MultiEdit" => input.and_then(|i| i.get("edits")).and_then(Value::as_array).map(|a| a.iter().collect()).unwrap_or_default(),
        _ => Vec::new(),
    };
    if edits.is_empty() {
        return None;
    }
    let mut text = after.to_string();
    for e in edits.iter().rev() {
        let old = e.get("old_string").and_then(Value::as_str)?;
        let new = e.get("new_string").and_then(Value::as_str)?;
        if new.is_empty() || !text.contains(new) {
            return None;
        }
        let all = e.get("replace_all").and_then(Value::as_bool).unwrap_or(false);
        text = if all { text.replace(new, old) } else { text.replacen(new, old, 1) };
    }
    Some(text)
}

/// The file at the last commit, or nothing when it is new.
pub fn committed(root: &Path, rel: &str) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(root).args(["show", &format!("HEAD:{rel}")]).stderr(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The nearest directory above `path` holding `.git`.
pub fn repo_root(path: &Path) -> Option<PathBuf> {
    path.ancestors().find(|d| d.join(".git").exists()).map(Path::to_path_buf)
}

fn relative(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok().map(Path::to_path_buf).or_else(|| {
        let (r, p) = (root.canonicalize().ok()?, path.canonicalize().ok()?);
        p.strip_prefix(r).ok().map(Path::to_path_buf)
    })?;
    Some(rel.to_string_lossy().replace('\\', "/"))
}

/// The environment the run gets: [`store::ENV_KEPT`] and any `AURA_CHECKS_*`.
fn run_env() -> Vec<(String, String)> {
    let mut env = store::kept_env();
    env.extend(std::env::vars().filter(|(k, _)| k.starts_with("AURA_CHECKS_")));
    env
}

/// Make sure something is draining this repository's queue: the resident
/// when this runs inside it, else a process of its own that outlives the hook.
fn kick(root: &Path, store: &Store) {
    match store.try_drain_lock() {
        // A drainer is running and will see the edit just queued.
        Ok(None) => return,
        Ok(Some(lock)) => drop(lock),
        Err(_) => return,
    }
    if crate::resident::want_checks(root) {
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    let mut cmd = Command::new(exe);
    cmd.args(["checks", "drain", "--repo"]).arg(root);
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    cmd.process_group(0);
    let _ = cmd.spawn();
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_text_before_an_edit_comes_from_claude_or_from_undoing_it() {
        let after = "fn a() {}\nfn b(x: u8) {}\n";
        let with_original = json!({ "tool_response": { "originalFile": "fn a() {}\n" } });
        assert_eq!(before_text("Edit", &with_original, after).as_deref(), Some("fn a() {}\n"));

        let edit = json!({ "tool_input": { "old_string": "fn b() {}", "new_string": "fn b(x: u8) {}" } });
        assert_eq!(before_text("Edit", &edit, after).as_deref(), Some("fn a() {}\nfn b() {}\n"));

        let multi = json!({ "tool_input": { "edits": [
            { "old_string": "fn a() {}", "new_string": "fn a2() {}" },
            { "old_string": "fn a2() {}", "new_string": "fn a3() {}", "replace_all": true }
        ] } });
        assert_eq!(before_text("MultiEdit", &multi, "fn a3() {}\n").as_deref(), Some("fn a() {}\n"));

        let created = json!({ "tool_response": { "type": "create" } });
        assert_eq!(before_text("Write", &created, after).as_deref(), Some(""));
        assert_eq!(before_text("Write", &json!({ "tool_response": { "type": "update" } }), after), None);
        let deleting = json!({ "tool_input": { "old_string": "x", "new_string": "" } });
        assert_eq!(before_text("Edit", &deleting, after), None, "an empty replacement can't be found again");
    }

    #[test]
    fn other_agents_and_other_events_get_nothing() {
        let t = Instant::now();
        assert_eq!(respond(r#"{"generation_id":"g","tool_name":"Edit"}"#, t), None);
        assert_eq!(respond(r#"{"hook_event_name":"PreToolUse","tool_name":"Edit"}"#, t), None);
        assert_eq!(respond("not json", t), None);
    }

    #[test]
    fn an_edit_that_breaks_callers_is_reported_and_a_harmless_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(Command::new("git").args(["init", "-q"]).arg(root).status().unwrap().success());
        std::fs::write(root.join("auth.py"), "def login(user, password, otp):\n    return True\n").unwrap();
        std::fs::write(root.join("api.py"), "from auth import login\n\nlogin('a', 'b')\n").unwrap();
        let payload = |before: &str| {
            json!({
                "session_id": "s", "hook_event_name": "PostToolUse", "cwd": root, "tool_name": "Edit",
                "tool_input": { "file_path": root.join("auth.py") },
                "tool_response": { "originalFile": before }
            })
            .to_string()
        };
        let said = respond(&payload("def login(user, password):\n    return True\n"), Instant::now()).expect("something to say");
        assert!(said.contains("`login` in auth.py now takes 3 arguments (it took 2 arguments); 1 caller still passes 2: api.py:3"), "{said}");
        let harmless = respond(&payload("def login(user, password, otp):\n    return False\n"), Instant::now());
        assert_eq!(harmless, None);
    }
}

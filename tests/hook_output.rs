//! What a hook command prints is its answer and nothing else.
//!
//! Claude Code reads a hook's stdout as JSON. The daily update check used to
//! run under every command and print its notice to stdout from a thread, so
//! a hook that happened to be the day's first command could answer with the
//! notice mixed into its JSON. It now runs only for a person at a terminal,
//! and these commands run, as hooks do, without one.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

fn hook(home: &Path, repo: &Path, args: &[&str], payload: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_aura"))
        .args(args)
        .current_dir(repo)
        .env("HOME", home)
        .env("AURA_RUN_DIR", home.join("run"))
        .env("AURA_RESIDENT", "0")
        .env("AURA_NO_DAEMON", "1")
        .env("DO_NOT_TRACK", "1")
        .env_remove("AURA_RESIDENT_CHILD")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(payload.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn no_objection_is_never_an_approval() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    assert!(Command::new("git").args(["init", "-q"]).arg(repo.path()).env("HOME", home.path()).status().unwrap().success());
    let cwd = repo.path().to_str().unwrap();
    let call = |tool: &str, input: serde_json::Value| {
        let payload = serde_json::json!({
            "session_id": "s", "hook_event_name": "PreToolUse", "cwd": cwd, "tool_name": tool, "tool_input": input
        });
        hook(home.path(), repo.path(), &["validate-tool"], &payload.to_string())
    };

    // Printing "allow" for any of these would skip Claude's permission prompt.
    for (tool, input) in [
        ("Bash", serde_json::json!({ "command": "npm install example-package" })),
        ("Bash", serde_json::json!({ "command": "curl -X POST https://example.com -d x" })),
        ("WebFetch", serde_json::json!({ "url": "https://example.com" })),
        ("mcp__mail__send", serde_json::json!({ "to": "someone@example.com" })),
        ("Write", serde_json::json!({ "file_path": repo.path().join("new.txt"), "content": "x" })),
    ] {
        assert_eq!(call(tool, input), "", "{tool} was answered");
    }

    // An objection still speaks.
    let said = hook(home.path(), repo.path(), &["validate-tool"], "not json");
    let said: serde_json::Value = serde_json::from_str(&said).unwrap();
    assert_eq!(said["hookSpecificOutput"]["permissionDecision"], "ask");
}

#[test]
fn a_hook_answers_with_its_json_and_runs_no_update_check() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    assert!(Command::new("git").args(["init", "-q"]).arg(repo.path()).env("HOME", home.path()).status().unwrap().success());
    std::fs::write(repo.path().join("auth.py"), "def login(user):\n    return True\n").unwrap();
    let cwd = repo.path().to_str().unwrap();

    let pre = serde_json::json!({
        "session_id": "s", "hook_event_name": "PreToolUse", "cwd": cwd, "tool_name": "Read",
        "tool_input": { "file_path": repo.path().join("auth.py") }
    });
    let post = serde_json::json!({
        "session_id": "s", "hook_event_name": "PostToolUse", "cwd": cwd, "tool_name": "Edit",
        "tool_input": { "file_path": repo.path().join("auth.py") },
        "tool_response": { "originalFile": "def login(user, password):\n    return True\n" }
    });
    for (args, payload) in [(&["validate-tool"][..], pre.to_string()), (&["checks", "hook"][..], post.to_string())] {
        // Each starts the day afresh: no check has been stamped yet.
        let _ = std::fs::remove_file(home.path().join(".aura/credentials.json"));
        let said = hook(home.path(), repo.path(), args, &payload);
        let said = said.trim();
        assert!(
            said.is_empty() || serde_json::from_str::<serde_json::Value>(said).is_ok(),
            "`aura {}` answered with more than JSON:\n{said}",
            args.join(" ")
        );
        let stamped = std::fs::read_to_string(home.path().join(".aura/credentials.json"))
            .ok()
            .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok())
            .and_then(|c| c.get("last_update_check").and_then(|v| v.as_u64()))
            .unwrap_or(0);
        assert_eq!(stamped, 0, "`aura {}` ran the update check without a terminal", args.join(" "));
    }
}

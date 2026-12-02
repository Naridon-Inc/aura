//! What the PreToolUse script says to Claude for each answer the app can give.
//!
//! The script is the real one. Only the request to the app is replaced, by a
//! script that prints the reply under test.

use std::io::Write;
use std::process::{Command, Stdio};

fn says(reply: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    for (name, body) in aura_hooks::AURA_CLAUDE_SCRIPTS {
        std::fs::write(dir.path().join(name), body).unwrap();
    }
    let rpc = dir.path().join("aura-notify-rpc.sh");
    std::fs::write(&rpc, "#!/bin/sh\nprintf '%s' \"$TEST_REPLY\"\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&rpc, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut child = Command::new("bash")
        .arg(dir.path().join("on-pre-tool-use.sh"))
        .env("AURA_CLI_AGENT_PROTOCOL_VERSION", "1")
        .env("TEST_REPLY", reply)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"session_id":"s","tool_name":"Bash","tool_input":{"command":"npm install example-package"}}"#)
        .unwrap();
    String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap()
}

#[test]
fn no_answer_is_never_turned_into_an_approval() {
    for reply in ["", "{}", "payload too large", r#"{"permissionDecision":"yes"}"#] {
        assert_eq!(says(reply), "", "reply {reply:?}");
    }
}

#[test]
fn a_decision_is_passed_on_as_it_was_made() {
    for decision in ["deny", "ask", "allow"] {
        let reply = format!(r#"{{"permissionDecision":"{decision}","permissionDecisionReason":"why"}}"#);
        let said: serde_json::Value = serde_json::from_str(&says(&reply)).unwrap();
        assert_eq!(said["hookSpecificOutput"]["permissionDecision"], decision);
        assert_eq!(said["hookSpecificOutput"]["permissionDecisionReason"], "why");
    }
}

#[test]
fn context_alone_carries_no_decision() {
    let said: serde_json::Value = serde_json::from_str(&says(r#"{"additionalContext":"note"}"#)).unwrap();
    assert_eq!(said["hookSpecificOutput"]["additionalContext"], "note");
    assert!(said["hookSpecificOutput"].get("permissionDecision").is_none());
}

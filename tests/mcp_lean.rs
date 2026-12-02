//! `aura mcp` restarts itself once, as the same process, with the allocator's
//! space-efficient mode on (see `memory_relief`), and still answers the agent
//! on the pipes it was started with.
#![cfg(target_os = "macos")]

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

#[test]
fn the_restarted_server_answers_on_the_same_pipes_with_the_setting_on() {
    let base = tempfile::tempdir().unwrap();
    let home = base.path().join("home");
    let repo = base.path().join("repo");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    let git = Command::new("git").args(["init", "-q"]).current_dir(&repo).status().unwrap();
    assert!(git.success());

    let mut server = Command::new(env!("CARGO_BIN_EXE_aura"))
        .arg("mcp")
        .current_dir(&repo)
        .env("HOME", &home)
        .env_remove("MallocSpaceEfficient")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = server.id();
    let mut stdin = server.stdin.take().unwrap();
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2024-11-05","capabilities":{{}},"clientInfo":{{"name":"test","version":"0"}}}}}}"#
    )
    .unwrap();
    let mut line = String::new();
    BufReader::new(server.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["id"], 1, "{line}");
    assert!(reply.get("result").is_some(), "{line}");

    // The pid the agent started is the one now running with the setting.
    let ps = Command::new("ps").args(["-E", "-ww", "-o", "command=", "-p", &pid.to_string()]).output().unwrap();
    let seen = String::from_utf8_lossy(&ps.stdout);
    assert!(seen.contains("MallocSpaceEfficient=1"), "not restarted with the setting: {seen}");

    drop(stdin);
    let status = server.wait().unwrap();
    assert!(status.success(), "the server ends cleanly when its input closes: {status}");
}

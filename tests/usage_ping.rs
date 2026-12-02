//! A command a hook runs sends no usage ping.
//!
//! Every `aura` run used to start a thread that posted a usage ping — from
//! git's pre-commit, the agent's tool hooks and the resident alike — and
//! none of those posts ever landed (the endpoint is gone). The ping is now
//! for a person at a terminal only. These runs go through a local proxy that
//! counts connections, so a ping would be seen without leaving the machine:
//! before the fix, `capture-context` run like this connected every time.

use std::io::{ErrorKind, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Run `aura args` the way a hook does — no terminal anywhere — with
/// telemetry left on and every HTTP request sent through `proxy`.
fn run_as_a_hook(home: &Path, repo: &Path, proxy: u16, args: &[&str], payload: &str) {
    let proxy = format!("http://127.0.0.1:{proxy}");
    let mut child = Command::new(env!("CARGO_BIN_EXE_aura"))
        .args(args)
        .current_dir(repo)
        .env("HOME", home)
        .env("AURA_RUN_DIR", home.join("run"))
        .env("AURA_RESIDENT", "0")
        .env("AURA_NO_DAEMON", "1")
        .env("http_proxy", &proxy)
        .env("HTTP_PROXY", &proxy)
        .env("https_proxy", &proxy)
        .env("HTTPS_PROXY", &proxy)
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .env_remove("DO_NOT_TRACK")
        .env_remove("AURA_TELEMETRY_OPTOUT")
        .env_remove("AURA_RESIDENT_CHILD")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(payload.as_bytes()).unwrap();
    child.wait_with_output().unwrap();
}

/// Whether anything connected to `listener` within `wait`.
fn connected_within(listener: &TcpListener, wait: Duration) -> bool {
    listener.set_nonblocking(true).unwrap();
    let start = Instant::now();
    loop {
        match listener.accept() {
            Ok(_) => return true,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => panic!("{e}"),
        }
        if start.elapsed() >= wait {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_hook_style_run_makes_no_network_attempt() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        assert!(Command::new("git").args(args).current_dir(repo.path()).env("HOME", home.path()).status().unwrap().success());
    };
    git(&["init", "-q"]);
    std::fs::write(repo.path().join("auth.py"), "def login(user):\n    return True\n").unwrap();
    git(&["add", "auth.py"]);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    let edit = serde_json::json!({
        "session_id": "s", "hook_event_name": "PreToolUse", "cwd": repo.path(), "tool_name": "Edit",
        "tool_input": { "file_path": repo.path().join("auth.py") }
    })
    .to_string();
    let runs: &[(&[&str], &str)] = &[
        // git's pre-commit and post-commit
        (&["capture-context"], ""),
        (&["persist-checkpoint"], ""),
        // the agent's tool hooks
        (&["validate-tool"], &edit),
        (&["beat"], &edit),
        // a visible command, but nobody at a terminal
        (&["status"], ""),
    ];
    for (args, payload) in runs {
        run_as_a_hook(home.path(), repo.path(), port, args, payload);
        assert!(
            !connected_within(&listener, Duration::from_millis(500)),
            "`aura {}` run by a hook tried the network",
            args.join(" ")
        );
    }
}

//! The resident, end to end: a forwarded hook command answers with exactly
//! the bytes and exit code it would have produced in-process, a command whose
//! client dies is ended, and the resident leaves once idle.
//!
//! Every test runs in its own temporary HOME, run directory and repository.
#![cfg(unix)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Place {
    _base: tempfile::TempDir,
    home: PathBuf,
    run: PathBuf,
    repo: PathBuf,
}

fn place() -> Place {
    let base = tempfile::tempdir().unwrap();
    let home = base.path().join("home");
    let run = base.path().join("run").join("resident");
    let repo = base.path().join("repo");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(repo.join("src")).unwrap();
    let git = Command::new("git").args(["init", "-q"]).current_dir(&repo).status().unwrap();
    assert!(git.success());
    std::fs::write(
        repo.join("src").join("lib.rs"),
        "pub fn kept() -> u32 {\n    1\n}\n\npub fn removed() -> u32 {\n    2\n}\n",
    )
    .unwrap();
    Place { _base: base, home, run, repo }
}

fn aura(p: &Place) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_aura"));
    cmd.current_dir(&p.repo)
        .env("HOME", &p.home)
        .env("AURA_RUN_DIR", &p.run)
        .env("AURA_RESIDENT_IDLE_SECS", "3")
        .env_remove("AURA_RESIDENT")
        .env_remove("AURA_RESIDENT_CHILD");
    cmd
}

fn start_resident(p: &Place) -> Child {
    let child = aura(p)
        .arg("__resident")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("the resident's socket", Duration::from_secs(20), || socket_in(&p.run).is_some());
    child
}

fn socket_in(dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x == "sock"))
}

fn wait_for(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < limit, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Processes whose parent is `pid`.
fn children_of(pid: u32) -> usize {
    let out = Command::new("ps").args(["-A", "-o", "pid=", "-o", "ppid="]).output().unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| line.split_whitespace().nth(1).and_then(|p| p.parse::<u32>().ok()) == Some(pid))
        .count()
}

fn run(mut cmd: Command, stdin: &[u8]) -> Output {
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    child.wait_with_output().unwrap()
}

fn in_process(p: &Place, args: &[&str], stdin: &[u8]) -> Output {
    let mut cmd = aura(p);
    cmd.args(args).env("AURA_RESIDENT", "0");
    run(cmd, stdin)
}

fn forwarded(p: &Place, args: &[&str], stdin: &[u8]) -> Output {
    let mut cmd = aura(p);
    cmd.args(args);
    run(cmd, stdin)
}

fn assert_same(what: &str, a: &Output, b: &Output) {
    assert_eq!(a.status.code(), b.status.code(), "{what}: exit code");
    assert_eq!(String::from_utf8_lossy(&a.stdout), String::from_utf8_lossy(&b.stdout), "{what}: stdout");
    assert_eq!(String::from_utf8_lossy(&a.stderr), String::from_utf8_lossy(&b.stderr), "{what}: stderr");
}

fn payload(p: &Place, tool: &str, input: serde_json::Value) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "session_id": "resident-test",
        "cwd": p.repo,
        "hook_event_name": "PreToolUse",
        "tool_name": tool,
        "tool_input": input,
    }))
    .unwrap()
}

fn finish(mut resident: Child, p: &Place) {
    let started = Instant::now();
    let status = loop {
        if let Some(status) = resident.try_wait().unwrap() {
            break status;
        }
        assert!(started.elapsed() < Duration::from_secs(30), "the resident never left");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "the resident left cleanly");
    assert!(socket_in(&p.run).is_none(), "and took its socket with it");
}

#[test]
fn a_forwarded_command_answers_exactly_as_it_would_in_process() {
    let p = place();
    let resident = start_resident(&p);
    let file = p.repo.join("src").join("lib.rs");
    let read = payload(&p, "Read", serde_json::json!({ "file_path": file }));
    let edit = payload(
        &p,
        "Edit",
        serde_json::json!({
            "file_path": file,
            "old_string": "pub fn removed() -> u32 {\n    2\n}\n",
            "new_string": "",
        }),
    );
    let cases: [(&str, &[&str], &[u8]); 5] = [
        ("live check", &["live", "check"], b""),
        ("validate a read", &["validate-tool"], &read),
        ("validate an edit that deletes a function", &["validate-tool"], &edit),
        ("the same edit again, outlines now warm", &["validate-tool"], &edit),
        ("a payload that is not JSON", &["validate-tool"], b"not json"),
    ];
    for (what, args, stdin) in cases {
        let here = in_process(&p, args, stdin);
        let there = forwarded(&p, args, stdin);
        assert_same(what, &here, &there);
    }
    finish(resident, &p);
}

#[test]
fn the_command_runs_in_the_resident_and_its_output_reaches_the_client() {
    let p = place();
    let resident = start_resident(&p);
    // A payload validate-tool objects to: with no objection it prints nothing,
    // and nothing cannot show that output reached the client.
    let objected: &[u8] = b"not json";

    // The command waits for its stdin, so while it does it can be seen
    // running as the resident's child rather than the client's.
    let mut client = aura(&p)
        .arg("validate-tool")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for("the command to start in the resident", Duration::from_secs(10), || children_of(resident.id()) == 1);
    let mut stdin = client.stdin.take().unwrap();
    stdin.write_all(objected).unwrap();
    drop(stdin);
    let there = client.wait_with_output().unwrap();
    let here = in_process(&p, &["validate-tool"], objected);
    assert!(!here.stdout.is_empty(), "there is output to forward");
    assert_same("validate a payload it objects to", &here, &there);
    finish(resident, &p);
}

#[test]
fn a_command_whose_client_dies_is_ended() {
    let p = place();
    let resident = start_resident(&p);
    let mut client = aura(&p)
        .arg("validate-tool")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("the command to start in the resident", Duration::from_secs(10), || children_of(resident.id()) == 1);
    client.kill().unwrap();
    client.wait().unwrap();
    wait_for("the orphaned command to be ended", Duration::from_secs(10), || children_of(resident.id()) == 0);
    finish(resident, &p);
}

#[test]
fn the_first_client_starts_a_resident_and_still_answers_itself() {
    let p = place();
    let first = forwarded(&p, &["live", "check"], b"");
    let here = in_process(&p, &["live", "check"], b"");
    assert_same("live check with no resident yet", &here, &first);
    wait_for("a resident to be started", Duration::from_secs(20), || socket_in(&p.run).is_some());
    let second = forwarded(&p, &["live", "check"], b"");
    assert_same("live check through the started resident", &here, &second);
    // It leaves by itself once idle.
    wait_for("the started resident to leave", Duration::from_secs(30), || socket_in(&p.run).is_none());
}

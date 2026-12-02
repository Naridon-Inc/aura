//! Check as you go, end to end through the real binary: Claude's
//! PostToolUse payload on stdin, the hook's answer on stdout.
//!
//! Every test runs in its own temporary HOME, run directory and repository,
//! once in-process and once through a resident started for the test.
#![cfg(unix)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

struct Place {
    _base: tempfile::TempDir,
    home: PathBuf,
    run: PathBuf,
    repo: PathBuf,
}

const AUTH: &str = "def login(user, password):\n    return 200 if password == 'secret' else 403\n\n\ndef logout(user):\n    return True\n";
const API: &str = "from app.auth import login\n\n\ndef handle(user, password):\n    return login(user, password)\n";
const TESTS: &str = "from app.auth import login\n\n\ndef test_login_ok():\n    assert login('ana', 'secret') == 200\n\n\ndef test_login_bad():\n    assert login('ana', 'nope') == 403\n";

fn pytest_works() -> bool {
    Command::new("python3").args(["-c", "import pytest"]).output().map(|o| o.status.success()).unwrap_or(false)
}

fn git(repo: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(repo)
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(ok.success(), "git {args:?}");
}

fn place() -> Place {
    let base = tempfile::tempdir().unwrap();
    let home = base.path().join("home");
    let run = base.path().join("run").join("resident");
    let repo = base.path().join("repo");
    std::fs::create_dir_all(&home).unwrap();
    for (rel, text) in [("app/__init__.py", ""), ("app/auth.py", AUTH), ("app/api.py", API), ("tests/test_auth.py", TESTS)] {
        let p = repo.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "start"]);
    Place { _base: base, home, run, repo }
}

fn aura(p: &Place, resident: bool) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_aura"));
    cmd.current_dir(&p.repo)
        .env("HOME", &p.home)
        .env("AURA_RUN_DIR", &p.run)
        .env("AURA_RESIDENT_IDLE_SECS", "3")
        .env("DO_NOT_TRACK", "1")
        .env("AURA_CHECKS_DEBOUNCE_MS", "150")
        .env_remove("AURA_RESIDENT_CHILD")
        .env_remove("AURA_CHECKS");
    if resident {
        cmd.env_remove("AURA_RESIDENT");
    } else {
        cmd.env("AURA_RESIDENT", "0");
    }
    cmd
}

fn start_resident(p: &Place) -> Child {
    let child = aura(p, true).arg("__resident").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let started = Instant::now();
    while !socket_in(&p.run) {
        assert!(started.elapsed() < Duration::from_secs(20), "the resident never listened");
        std::thread::sleep(Duration::from_millis(25));
    }
    child
}

fn socket_in(dir: &Path) -> bool {
    std::fs::read_dir(dir).map(|d| d.flatten().any(|e| e.path().extension().is_some_and(|x| x == "sock"))).unwrap_or(false)
}

fn stop_resident(mut resident: Child) {
    let started = Instant::now();
    loop {
        if resident.try_wait().unwrap().is_some() {
            return;
        }
        if started.elapsed() > Duration::from_secs(60) {
            let _ = resident.kill();
            let _ = resident.wait();
            panic!("the resident never left");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Run the hook with `payload`; its answer, and how long it took.
fn hook(p: &Place, resident: bool, payload: &Value) -> (Option<String>, Duration, Output) {
    let started = Instant::now();
    let mut child = aura(p, resident)
        .args(["checks", "hook"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(payload.to_string().as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    let took = started.elapsed();
    assert!(out.status.success(), "the hook never fails: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let said = (!stdout.trim().is_empty()).then(|| {
        let v: Value = serde_json::from_str(stdout.trim()).expect("the only output is one JSON object");
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PostToolUse");
        v["hookSpecificOutput"]["additionalContext"].as_str().unwrap().to_string()
    });
    (said, took, out)
}

/// Write `after` over `rel` and the Edit payload Claude would send for it.
fn edit(p: &Place, rel: &str, after: &str, session: &str) -> Value {
    let path = p.repo.join(rel);
    let before = std::fs::read_to_string(&path).unwrap_or_default();
    std::fs::write(&path, after).unwrap();
    json!({
        "session_id": session,
        "hook_event_name": "PostToolUse",
        "cwd": p.repo,
        "tool_name": "Edit",
        "tool_input": { "file_path": path, "old_string": "", "new_string": "" },
        "tool_response": { "filePath": path, "originalFile": before },
    })
}

fn read(p: &Place, session: &str) -> Value {
    json!({
        "session_id": session,
        "hook_event_name": "PostToolUse",
        "cwd": p.repo,
        "tool_name": "Read",
        "tool_input": { "file_path": p.repo.join("app/api.py") },
        "tool_response": {},
    })
}

/// Call the hook on unrelated tool calls until it hands over a result.
fn next_result(p: &Place, resident: bool, session: &str, limit: Duration) -> String {
    let started = Instant::now();
    loop {
        if let (Some(said), ..) = hook(p, resident, &read(p, session)) {
            return said;
        }
        assert!(started.elapsed() < limit, "no result reached the session");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn status(p: &Place) -> Value {
    let out = aura(p, false).args(["checks", "status", "--json"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

fn wait_idle(p: &Place) {
    let started = Instant::now();
    loop {
        let s = status(p);
        if s["queued_edits"] == 0 && s["running"].is_null() {
            return;
        }
        assert!(started.elapsed() < Duration::from_secs(60), "the checks never finished: {s}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn enable_tests(p: &Place) {
    let out = aura(p, false).args(["checks", "enable", "tests"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("Tests after each edit: on"));
}

fn callers_are_named_and_harmless_edits_are_silent(resident: bool) {
    let p = place();
    let server = resident.then(|| start_resident(&p));
    let three = AUTH.replace("def login(user, password):", "def login(user, password, otp):");
    let (said, took, _) = hook(&p, resident, &edit(&p, "app/auth.py", &three, "s1"));
    let said = said.expect("the arity change is reported");
    assert!(
        said.contains("`login` in app/auth.py now takes 3 arguments") && said.contains("app/api.py:5") && said.contains("tests/test_auth.py:5"),
        "{said}"
    );
    eprintln!("arity warning in {took:?} (resident: {resident})");

    let harmless = three.replace("return True", "return False");
    let (said, took, _) = hook(&p, resident, &edit(&p, "app/auth.py", &harmless, "s1"));
    assert_eq!(said, None, "a body-only edit says nothing");
    eprintln!("harmless edit in {took:?} (resident: {resident})");
    assert!(status(&p)["queued_edits"] == 0, "tests are off, so nothing was queued");
    if let Some(server) = server {
        stop_resident(server);
    }
}

#[test]
fn callers_an_edit_broke_are_named_in_process() {
    callers_are_named_and_harmless_edits_are_silent(false);
}

#[test]
fn callers_an_edit_broke_are_named_through_the_resident() {
    callers_are_named_and_harmless_edits_are_silent(true);
}

fn test_results_arrive_on_the_next_call(resident: bool) {
    if !pytest_works() {
        return;
    }
    let p = place();
    enable_tests(&p);
    let server = resident.then(|| start_resident(&p));
    let broken = AUTH.replace("else 403", "else 401");
    let (said, took, _) = hook(&p, resident, &edit(&p, "app/auth.py", &broken, "s2"));
    assert_eq!(said, None, "a body change breaks no caller, and the tests haven't run yet");
    assert!(took < Duration::from_secs(5), "the hook doesn't wait for the tests: {took:?}");
    let said = next_result(&p, resident, "s2", Duration::from_secs(60));
    assert!(said.contains("1 of 2 checks for `login` failed: test_login_bad (AssertionError: assert 401 == 403)"), "{said}");
    assert!(said.contains("No checks cover `logout`") || !said.contains("logout"), "{said}");
    let (again, ..) = hook(&p, resident, &read(&p, "s2"));
    assert_eq!(again, None, "a result is handed over once");
    let (other, ..) = hook(&p, resident, &read(&p, "someone-else"));
    assert_eq!(other, None, "and only to the session that made the edit");

    let (_, ..) = hook(&p, resident, &edit(&p, "app/auth.py", AUTH, "s2"));
    let said = next_result(&p, resident, "s2", Duration::from_secs(60));
    assert!(said.contains("2 checks for `login` passed") && said.contains("evidence, not proof"), "{said}");
    wait_idle(&p);
    let last = &status(&p)["last"];
    assert_eq!((last["passed"].as_u64(), last["failed"].as_u64()), (Some(2), Some(0)), "{last}");
    assert!(last["peak_mb"].as_u64().unwrap() > 0, "{last}");
    if let Some(server) = server {
        stop_resident(server);
    }
}

#[test]
fn test_results_arrive_on_the_next_call_in_process() {
    test_results_arrive_on_the_next_call(false);
}

#[test]
fn test_results_arrive_on_the_next_call_through_the_resident() {
    test_results_arrive_on_the_next_call(true);
}

#[test]
fn a_newer_edit_replaces_a_queued_run_and_ends_a_running_one() {
    if !pytest_works() {
        return;
    }
    let p = place();
    enable_tests(&p);
    // Edits that arrive before the run starts join it.
    let first = AUTH.replace("else 403", "else 401");
    hook(&p, false, &edit(&p, "app/auth.py", &first, "s3"));
    hook(&p, false, &edit(&p, "app/auth.py", AUTH, "s3"));
    let said = next_result(&p, false, "s3", Duration::from_secs(60));
    assert!(said.contains("2 checks for `login` passed"), "only the newest code was checked: {said}");
    wait_idle(&p);
    assert_eq!(status(&p)["last"]["edits"], 2, "both edits went into one run");
    let (none, ..) = hook(&p, false, &read(&p, "s3"));
    assert_eq!(none, None, "one run, one result");

    // An edit to the file a running run tests ends that run and starts again.
    let slow = TESTS.replace("def test_login_ok():\n", "def test_login_ok():\n    import time; time.sleep(4)\n");
    std::fs::write(p.repo.join("tests/test_auth.py"), slow).unwrap();
    hook(&p, false, &edit(&p, "app/auth.py", &first, "s3"));
    let started = Instant::now();
    while status(&p)["running"].is_null() {
        assert!(started.elapsed() < Duration::from_secs(30), "the run never started");
        std::thread::sleep(Duration::from_millis(50));
    }
    hook(&p, false, &edit(&p, "app/auth.py", AUTH, "s3"));
    let said = next_result(&p, false, "s3", Duration::from_secs(60));
    assert!(said.contains("2 checks for `login` passed"), "the result is for the newest code: {said}");
    wait_idle(&p);
    let last = &status(&p)["last"];
    assert_eq!(last["superseded"], 1, "{last}");
    let (none, ..) = hook(&p, false, &read(&p, "s3"));
    assert_eq!(none, None, "the run that was ended reported nothing");
}

#[test]
fn checks_switched_off_say_nothing() {
    let p = place();
    let out = aura(&p, false).args(["checks", "disable", "all"]).output().unwrap();
    assert!(out.status.success());
    let three = AUTH.replace("def login(user, password):", "def login(user, password, otp):");
    let (said, ..) = hook(&p, false, &edit(&p, "app/auth.py", &three, "s4"));
    assert_eq!(said, None);
    let settings = std::fs::read_to_string(p.repo.join(".aura/settings.toml")).unwrap();
    assert!(settings.contains("[checks]") && settings.contains("structural = false"), "{settings}");
}

#[test]
fn run_by_hand_checks_the_changed_files() {
    if !pytest_works() {
        return;
    }
    let p = place();
    std::fs::write(p.repo.join("app/auth.py"), AUTH.replace("def login(user, password):", "def login(user, password, otp):")).unwrap();
    let out = aura(&p, false).args(["checks", "run"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("now takes 3 arguments"), "{text}");
    assert!(text.contains("2 checks for `login` failed"), "the tests run even though automatic tests are off: {text}");
}

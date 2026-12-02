use super::*;
use std::process::Command;

fn pytest_works() -> bool {
    Command::new("python3").args(["-c", "import pytest"]).output().map(|o| o.status.success()).unwrap_or(false)
}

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

fn budget() -> Budget {
    Budget { timeout: Duration::from_secs(60), max_mb: 2048 }
}

const PY: &[(&str, &str)] = &[
    ("app/__init__.py", ""),
    ("app/auth.py", "def login(user, password):\n    return 200 if password == 'secret' else 403\n\ndef logout(user):\n    return True\n"),
    ("tests/test_auth.py", "from app.auth import login\n\ndef test_login_ok():\n    assert login('ana', 'secret') == 200\n\ndef test_login_bad():\n    assert login('ana', 'nope') == 401\n"),
    ("tests/test_other.py", "def test_unrelated():\n    assert True\n"),
];

#[test]
fn the_tests_covering_an_edit_run_and_say_what_they_found() {
    if !pytest_works() {
        return;
    }
    let dir = repo(PY);
    let files: BTreeSet<String> = ["app/auth.py".to_string()].into();
    let found = check_symbols(
        dir.path(),
        &[sym("app/auth.py", "login"), sym("app/auth.py", "logout")],
        &files,
        &store::kept_env(),
        budget(),
        None,
        &|| false,
    )
    .expect("not cancelled");
    assert_eq!(found.tests, 2, "the unrelated test isn't picked");
    assert_eq!((found.told.passed, found.told.failed), (1, 1), "{}", found.told.text);
    assert!(found.told.text.contains("1 of 2 checks for `login` failed: test_login_bad (AssertionError: assert 403 == 401)"), "{}", found.told.text);
    assert!(found.told.text.contains("No checks cover `logout`."), "{}", found.told.text);
    assert!(found.peak_mb > 0);
}

#[test]
fn a_cancelled_run_reports_nothing() {
    if !pytest_works() {
        return;
    }
    let dir = repo(PY);
    let files: BTreeSet<String> = ["app/auth.py".to_string()].into();
    let slow = "import time\nfrom app.auth import login\n\ndef test_login_slow():\n    time.sleep(20)\n    assert login('a', 'secret') == 200\n";
    std::fs::write(dir.path().join("tests/test_auth.py"), slow).unwrap();
    let started = Instant::now();
    let found = check_symbols(dir.path(), &[sym("app/auth.py", "login")], &files, &store::kept_env(), budget(), None, &|| {
        started.elapsed() > Duration::from_millis(500)
    });
    assert!(found.is_none());
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn the_quiet_period_can_be_set_per_run() {
    assert_eq!(debounce(&[(DEBOUNCE_ENV.into(), "50".into())]), Duration::from_millis(50));
    assert_eq!(debounce(&[(DEBOUNCE_ENV.into(), "soon".into())]), DEBOUNCE);
}

/// Stands in for a test run a dead drainer left: a `sleep` leading a process
/// group of its own, ended when the test is done whatever happened.
struct Left(std::process::Child);

impl Left {
    fn start() -> Left {
        use std::os::unix::process::CommandExt;
        let mut cmd = Command::new("sleep");
        cmd.arg("30").stdin(std::process::Stdio::null()).process_group(0);
        Left(cmd.spawn().unwrap())
    }

    fn id(&self) -> ident::Proc {
        ident::of(self.0.id() as i32).unwrap()
    }

    /// Whether something SIGKILLed it, waiting a moment for the signal to land.
    fn was_killed(&mut self) -> bool {
        use std::os::unix::process::ExitStatusExt;
        let until = Instant::now() + Duration::from_secs(3);
        while Instant::now() < until {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status.signal() == Some(libc::SIGKILL);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    /// Still running a moment after: a signal sent would have landed by now.
    fn untouched(&mut self) -> bool {
        std::thread::sleep(Duration::from_millis(200));
        self.0.try_wait().unwrap().is_none()
    }
}

impl Drop for Left {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A drainer that has died: its process ended and was reaped.
fn dead() -> ident::Proc {
    let mut gone = Left::start();
    let id = gone.id();
    let _ = gone.0.kill();
    let _ = gone.0.wait();
    id
}

fn record(store: &Store, drainer: Option<ident::Proc>, leader: ident::Proc, age: Duration) {
    let running = Running {
        drainer,
        leader: Some(leader),
        started_ms: store::now_ms() - age.as_millis() as u64,
        timeout_ms: 60_000,
        runner: "pytest".into(),
        ..Default::default()
    };
    store.set_running(Some(&running));
}

#[test]
fn a_run_its_dead_drainer_left_is_ended_when_its_leader_is_the_one_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path().to_path_buf());
    let mut left = Left::start();
    record(&store, Some(dead()), left.id(), Duration::ZERO);
    end_orphan(&store);
    assert!(left.was_killed());
    assert!(store.running().is_none());

    // A drainer pid now held by another process counts as dead too.
    let other = Left::start();
    let mut left = Left::start();
    record(&store, Some(ident::Proc { started: other.id().started + 1, ..other.id() }), left.id(), Duration::ZERO);
    end_orphan(&store);
    assert!(left.was_killed());
}

#[test]
fn a_record_naming_a_reused_pid_signals_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path().to_path_buf());
    // The pid the record names now leads a group that isn't the run's: the
    // start time it wrote down doesn't match the process holding the pid.
    let mut someone_else = Left::start();
    let id = someone_else.id();
    record(&store, Some(dead()), ident::Proc { started: id.started + 1, ..id }, Duration::ZERO);
    end_orphan(&store);
    assert!(someone_else.untouched(), "a process that only shares the pid is left alone");
    assert!(store.running().is_none(), "the record that couldn't be checked is cleared");

    // Nor another owner's process under the same pid and start time.
    record(&store, Some(dead()), ident::Proc { uid: id.uid + 1, ..id }, Duration::ZERO);
    end_orphan(&store);
    assert!(someone_else.untouched());
}

#[test]
fn a_record_that_cannot_be_trusted_is_cleared_without_signalling() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path().to_path_buf());
    let mut left = Left::start();

    // Older than its run could have lasted.
    record(&store, Some(dead()), left.id(), Duration::from_secs(60) + ORPHAN_MARGIN + Duration::from_secs(5));
    end_orphan(&store);
    assert!(left.untouched());
    assert!(store.running().is_none());

    // No drainer to check.
    record(&store, None, left.id(), Duration::ZERO);
    end_orphan(&store);
    assert!(left.untouched());
    assert!(store.running().is_none());

    // Written by an older build, with a bare pid and group.
    let old = format!(r#"{{"drainer":{},"group":{},"started_ms":{},"runner":"pytest","covers":[],"tests":1}}"#, dead().pid, left.id().pid, store::now_ms());
    std::fs::write(dir.path().join("running.json"), old).unwrap();
    end_orphan(&store);
    assert!(left.untouched());
    assert!(!dir.path().join("running.json").exists());
}

#[test]
fn a_run_whose_drainer_is_alive_is_left_to_it() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path().to_path_buf());
    let drainer = Left::start();
    let mut left = Left::start();
    record(&store, Some(drainer.id()), left.id(), Duration::ZERO);
    end_orphan(&store);
    assert!(left.untouched());
    assert!(store.running().is_some(), "the live drainer's record stays");
}

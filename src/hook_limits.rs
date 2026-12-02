//! A time limit and a memory ceiling on every command a hook launches.
//!
//! Git's hooks and the agent's tool hooks start `aura` on every commit and
//! after every edit, usually in the background, and nothing waits to see how
//! it went. So nothing noticed when one ran long or grew: a recorder left on
//! for a working day saw a hook-launched `aura` at 2.6 GB and another at
//! 5.5 GB while the machine was deep in swap, an `aura log-intent` alive for
//! 205 minutes, and only two of these commands had a time limit at all. The
//! causes are fixed where they live; this is the bound for the next one.
//!
//! [`arm`] looks at the command line, and for a command hooks run it starts
//! one watcher thread. The watcher ends the process when the command runs
//! past its time limit or holds more memory than the ceiling. What that
//! means to whoever is waiting depends on what the command is for:
//!
//! * best-effort work (a checkpoint, an intent row, a notice) exits 0, so
//!   running out of room costs that one thing and never the commit behind it;
//! * `verify-intent` is a gate. With an approved intent on record it exits 1
//!   and holds the commit; with none there was nothing to check;
//! * `validate-tool` is a gate too, and answers "ask" if it had not answered;
//! * `snapshot-file` exits 2, as when a backup fails: none taken is no success.
//!
//! Stopping is abrupt, so only the forms hooks really launch are listed.
//! `live sync pull` writes the person's source files and must never be here;
//! nor may any other command that can't afford to end between two writes.
//!
//! The limit applies whether the command runs in-process or in a child of
//! the resident: both reach [`arm`] through `run_cli`.
//!
//! The time limit is skipped when a person is at a terminal (they can see
//! the command and stop it, and may be sitting on one of its prompts), except
//! for `log-intent`, whose limit has always applied everywhere. The memory
//! ceiling applies everywhere: a process deep in swap slows the whole machine
//! whether anyone is watching it or not.

use std::ffi::OsString;
use std::time::{Duration, Instant};

/// How much memory a hook-launched command may hold before it is stopped.
///
/// Measured on a scratch clone of this repository (3,351 parsed files, 113k
/// nodes), as maximum resident size of this process: the first capture after
/// a 120 MB whole-graph note peaks near 220 MB, after a 217 MB one near 65
/// MB, and a steady capture under 60 MB; validate-tool, checks hook,
/// snapshot-file, beat, log-intent and persist-checkpoint stay under 35 MB. A
/// gigabyte is several times the worst of those, and still far short of the
/// multi-gigabyte runs that pushed the machine into swap.
///
/// The ceiling counts this process only, not what it starts. When that 120 MB
/// note is packed as a delta, git rebuilds it in a child of its own that
/// peaks near 370 MB for a few seconds, outside this ceiling.
const MEMORY_CEILING_MB: u64 = 1024;

/// Overrides [`MEMORY_CEILING_MB`]; `0` turns the ceiling off.
const MEMORY_ENV: &str = "AURA_HOOK_MEMORY_MB";

/// How long `aura log-intent` may run, at a terminal or not.
///
/// The post-tool hook starts it in the background after every edit and never
/// waits for it. A healthy capture on this repo takes well under a second,
/// and its one network call (sending the row to the team) gives up after
/// four seconds and leaves the row in the outbox. Thirty seconds is that
/// worst case several times over on a machine too loaded to schedule it
/// promptly, and still ends any capture long before it could pile up behind
/// the next edit's.
const LOG_INTENT: Duration = Duration::from_secs(30);

/// How often the watcher looks.
const POLL: Duration = Duration::from_millis(100);

/// What one command may spend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// The command as a person would type it, for the message.
    pub command: &'static str,
    /// How long it may run.
    pub deadline: Option<Duration>,
    /// Whether the time limit also applies with a person at a terminal.
    pub deadline_at_terminal: bool,
    /// How many bytes it may hold.
    pub memory: Option<u64>,
}

/// The limits for the command `args` runs, when it is one hooks launch.
pub fn plan_for(args: &[OsString]) -> Option<Plan> {
    let word = |i: usize| args.get(i).and_then(|a| a.to_str());
    let secs = Duration::from_secs;
    let (command, deadline, deadline_at_terminal) = match word(1)? {
        // The pre-commit gate keeps the budget it has always had, and the
        // variable that tunes it.
        "capture-context" => ("capture-context", crate::hook_guard::capture_budget(), false),
        "persist-checkpoint" => ("persist-checkpoint", Some(secs(60)), false),
        // Long, because running out holds the commit (see `stop`).
        "verify-intent" => ("verify-intent", Some(secs(120)), false),
        "inject-trailer" => ("inject-trailer", Some(secs(10)), false),
        "log-intent" => ("log-intent", Some(LOG_INTENT), true),
        // Exactly what hooks launch, and nothing beside it: the rest of
        // `live` and `meta` is run by people and agents who wait for it, and
        // `live sync pull` rewrites source files.
        "live" if word(2) == Some("check") => ("live check", Some(secs(15)), false),
        // The post-merge and pre-push hooks, word for word.
        "meta" if word(2) == Some("pull") && args.len() == 3 => ("meta pull", Some(secs(120)), false),
        "meta" if word(2) == Some("push") && word(3) == Some("--no-push") && args.len() == 4 => {
            ("meta push", Some(secs(120)), false)
        }
        "beat" => ("beat", Some(secs(10)), false),
        // One call backs up every file of a dispatch, not just one.
        "snapshot-file" => ("snapshot-file", Some(secs(120)), false),
        "validate-tool" => ("validate-tool", Some(secs(10)), false),
        "checks" if word(2) == Some("hook") => ("checks hook", Some(secs(20)), false),
        _ => return None,
    };
    Some(Plan { command, deadline, deadline_at_terminal, memory: memory_ceiling() })
}

/// The memory ceiling in bytes, from [`MEMORY_ENV`] or the default. An
/// unreadable value keeps the default rather than turning the ceiling off.
fn memory_ceiling() -> Option<u64> {
    let mb = std::env::var(MEMORY_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(MEMORY_CEILING_MB);
    (mb > 0).then(|| mb.saturating_mul(1024 * 1024))
}

/// Start the watcher for the command `args` runs, if hooks launch it.
/// Returns whether one was started.
pub fn arm(args: &[OsString]) -> bool {
    let Some(plan) = plan_for(args) else { return false };
    let deadline = plan.deadline.filter(|_| plan.deadline_at_terminal || !crate::hook_guard::interactive());
    watch(plan.command, deadline, plan.memory)
}

/// Watch this process: [`stop`] it once `deadline` has passed or its memory
/// is over `memory` bytes.
pub fn watch(command: &'static str, deadline: Option<Duration>, memory: Option<u64>) -> bool {
    if deadline.is_none() && memory.is_none() {
        return false;
    }
    let started = Instant::now();
    std::thread::Builder::new()
        .name("aura-limits".into())
        .spawn(move || loop {
            std::thread::sleep(POLL);
            if let Some(limit) = deadline.filter(|limit| started.elapsed() >= *limit) {
                let knob = (command == "capture-context").then_some("AURA_CAPTURE_TIMEOUT_SECS");
                stop(command, &format!("ran past its {}s limit", limit.as_secs()), knob);
            }
            if let (Some(ceiling), Some(held)) = (memory, footprint()) {
                if held > ceiling {
                    let why = format!("held {} MB, over its {} MB ceiling", held >> 20, ceiling >> 20);
                    stop(command, &why, Some(MEMORY_ENV));
                }
            }
        })
        .is_ok()
}

fn stop(command: &str, why: &str, knob: Option<&str>) -> ! {
    let end = ending(command, || crate::verify_intent::approval_on_record(std::path::Path::new(".")));
    let tune = knob.map(|k| format!(" Set {k} to change the limit (0 turns it off).")).unwrap_or_default();
    eprintln!("[Aura] `aura {command}` {why}, so it stopped here. {}{tune}", end.says);
    if command == "validate-tool" {
        crate::validate_tool::answer_stopped(why);
    }
    std::process::exit(end.code);
}

/// How a stopped command ends.
struct Ending {
    code: i32,
    says: &'static str,
}

/// PURE but for `approved`, which is asked only of the intent gate.
fn ending(command: &str, approved: impl FnOnce() -> bool) -> Ending {
    let (code, says) = match command {
        "verify-intent" if approved() => (
            1,
            "The commit is held: an approved intent is on record and the change was not checked against it. \
             Run `aura verify-intent --staged` in a terminal, where it has no time limit, or commit with AURA_SKIP=1.",
        ),
        "verify-intent" => (0, "No approved intent is on record, so there was nothing to check."),
        "validate-tool" => (0, "If it had not answered yet, it asks for confirmation."),
        "snapshot-file" => (2, "Not every file was backed up."),
        "capture-context" => (0, "No checkpoint was recorded for this commit, and the commit carries on."),
        "log-intent" => (0, "The intent row may not have been written."),
        _ => (0, "Whatever was waiting on it carries on."),
    };
    Ending { code, says }
}

/// The memory this process holds right now, in bytes: the physical
/// footprint on macOS (what Activity Monitor shows as Memory), the resident
/// set on Linux. `None` where it cannot be read.
pub fn footprint() -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        let mut info = std::mem::MaybeUninit::<libc::rusage_info_v2>::zeroed();
        // SAFETY: `proc_pid_rusage` fills a `rusage_info_v2` for the flavor
        // asked for, and the buffer is exactly that type.
        let rc = unsafe {
            libc::proc_pid_rusage(
                libc::getpid(),
                libc::RUSAGE_INFO_V2,
                info.as_mut_ptr() as *mut libc::rusage_info_t,
            )
        };
        if rc != 0 {
            return None;
        }
        // SAFETY: a zero return means the struct was filled.
        Some(unsafe { info.assume_init() }.ri_phys_footprint)
    }
    #[cfg(target_os = "linux")]
    {
        let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
        let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        // SAFETY: sysconf has no preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        Some(pages.saturating_mul(u64::try_from(page).ok()?))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn args(words: &[&str]) -> Vec<OsString> {
        std::iter::once("aura").chain(words.iter().copied()).map(OsString::from).collect()
    }

    /// Every command a git hook or an agent hook launches has a time limit
    /// and a memory ceiling, and the long-running and person-facing commands
    /// are left alone. One test, because the ceiling's variable is process
    /// wide and test fns run on parallel threads.
    ///
    /// `capture-context`'s time limit is its own variable's, checked where
    /// that variable is (`hook_guard`).
    #[test]
    fn every_hook_command_has_a_time_limit_and_a_memory_ceiling() {
        unsafe { std::env::remove_var(MEMORY_ENV) };
        let hooked: &[&[&str]] = &[
            &["persist-checkpoint"],
            &["verify-intent", "--staged"],
            &["inject-trailer", ".git/COMMIT_EDITMSG"],
            &["log-intent", "why"],
            &["live", "check"],
            &["meta", "pull"],
            &["meta", "push", "--no-push"],
            &["beat", "--session", "s"],
            &["snapshot-file", "a.rs"],
            &["validate-tool"],
            &["checks", "hook"],
        ];
        for words in hooked {
            let plan = plan_for(&args(words)).unwrap_or_else(|| panic!("{words:?} has no limits"));
            assert!(plan.deadline.is_some(), "{words:?} has no time limit");
            assert_eq!(plan.memory, Some(MEMORY_CEILING_MB << 20), "{words:?} has no memory ceiling");
        }
        let capture = plan_for(&args(&["capture-context"])).expect("capture-context has limits");
        assert_eq!(capture.memory, Some(MEMORY_CEILING_MB << 20));
        assert!(plan_for(&args(&["log-intent", "x"])).unwrap().deadline_at_terminal);
        assert!(!plan_for(&args(&["beat"])).unwrap().deadline_at_terminal);

        for words in [&["live", "start"][..], &["mcp"], &["status"], &["checks", "run"], &[]] {
            assert_eq!(plan_for(&args(words)), None, "{words:?} is not a hook command");
        }
        // Run by people and agents, who wait for them and read the exit code.
        for words in [
            &["live", "sync", "pull"][..],
            &["live", "sync", "push"],
            &["live", "impacts", "--json"],
            &["live", "resolve", "--all"],
            &["live", "stop"],
            &["live"],
            &["meta", "status"],
            &["meta", "push"],
            &["meta", "pull", "--remote", "upstream"],
        ] {
            assert_eq!(plan_for(&args(words)), None, "{words:?} must run to its end");
        }

        // The ceiling's variable: 0 turns it off, junk keeps the default.
        unsafe { std::env::set_var(MEMORY_ENV, "0") };
        assert_eq!(memory_ceiling(), None);
        assert_eq!(plan_for(&args(&["beat"])).unwrap().memory, None);
        unsafe { std::env::set_var(MEMORY_ENV, "64") };
        assert_eq!(memory_ceiling(), Some(64 << 20));
        unsafe { std::env::set_var(MEMORY_ENV, "lots") };
        assert_eq!(memory_ceiling(), Some(MEMORY_CEILING_MB << 20));
        unsafe { std::env::remove_var(MEMORY_ENV) };
    }

    #[test]
    fn this_process_can_read_its_own_footprint() {
        let held = footprint().expect("footprint is readable here");
        assert!(held > 1 << 20, "a running test binary holds more than a megabyte");
    }

    #[test]
    fn a_stopped_gate_does_not_say_yes() {
        assert_eq!(ending("verify-intent", || true).code, 1, "an approval on record holds the commit");
        assert_eq!(ending("verify-intent", || false).code, 0, "a repo nobody armed is left alone");
        assert_eq!(ending("snapshot-file", || unreachable!()).code, 2, "no backup is no success");
        for best_effort in ["beat", "capture-context", "log-intent", "live check", "meta pull"] {
            assert_eq!(ending(best_effort, || unreachable!()).code, 0, "{best_effort}");
        }
    }

    #[test]
    fn a_stopped_tool_check_asks_exactly_once() {
        let exe = std::env::current_exe().expect("test binary");
        let out = Command::new(exe)
            .args(["--exact", "hook_limits::tests::helper_tool_check_that_never_answers", "--nocapture", "--include-ignored"])
            .env("AURA_LIMITS_HELPER", "1")
            .output()
            .expect("run helper");
        assert_eq!(out.status.code(), Some(0), "the hook reads the verdict, not the code");
        let said = String::from_utf8_lossy(&out.stdout);
        assert_eq!(said.matches("\"permissionDecision\":\"ask\"").count(), 1, "{said}");
    }

    #[test]
    #[ignore = "run only as the child of the test above"]
    fn helper_tool_check_that_never_answers() {
        if std::env::var("AURA_LIMITS_HELPER").is_err() {
            return;
        }
        assert!(watch("validate-tool", Some(Duration::from_secs(1)), None));
        std::thread::sleep(Duration::from_secs(120));
        std::process::exit(9);
    }

    /// Run one of the helpers below as a child of the test binary.
    fn run_helper(which: &str) -> (Option<i32>, String, Duration) {
        let exe = std::env::current_exe().expect("test binary");
        let started = Instant::now();
        let out = Command::new(exe)
            .args(["--exact", &format!("hook_limits::tests::{which}"), "--nocapture", "--include-ignored"])
            .env("AURA_LIMITS_HELPER", "1")
            .output()
            .expect("run helper");
        (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned(), started.elapsed())
    }

    /// A command that keeps allocating is stopped at the ceiling, with exit
    /// 0 and a sentence saying why — on the in-process path, with no
    /// resident anywhere.
    #[test]
    fn a_command_over_its_memory_ceiling_exits_zero_and_says_why() {
        let (code, stderr, took) = run_helper("helper_that_grows_without_end");
        assert_eq!(code, Some(0), "stopped with exit 0; stderr: {stderr}");
        assert!(stderr.contains("over its 64 MB ceiling"), "says why: {stderr}");
        assert!(took < Duration::from_secs(30));
    }

    #[test]
    fn a_command_past_its_time_limit_exits_zero_and_says_why() {
        let (code, stderr, took) = run_helper("helper_that_never_finishes");
        assert_eq!(code, Some(0), "stopped with exit 0; stderr: {stderr}");
        assert!(stderr.contains("ran past its 1s limit"), "says why: {stderr}");
        assert!(took < Duration::from_secs(30));
    }

    #[test]
    #[ignore = "run only as the child of the test above"]
    fn helper_that_grows_without_end() {
        if std::env::var("AURA_LIMITS_HELPER").is_err() {
            return;
        }
        assert!(watch("beat", None, Some(64 << 20)));
        let mut held: Vec<Vec<u8>> = Vec::new();
        for _ in 0..200 {
            // Written to, so the pages are really held.
            held.push(vec![7u8; 8 << 20]);
            std::thread::sleep(Duration::from_millis(20));
        }
        // Reaching here means 1.6 GB was allocated and never stopped.
        std::process::exit(9);
    }

    #[test]
    #[ignore = "run only as the child of the test above"]
    fn helper_that_never_finishes() {
        if std::env::var("AURA_LIMITS_HELPER").is_err() {
            return;
        }
        assert!(watch("beat", Some(Duration::from_secs(1)), None));
        std::thread::sleep(Duration::from_secs(120));
        std::process::exit(9);
    }
}

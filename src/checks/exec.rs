//! Running one test command under a time and memory limit.
//!
//! The same limits the desktop app puts on its background helpers
//! (`aura-shell/src-tauri/src/helper_budget.rs`): a time limit, memory read
//! twice a second and a stop the moment it passes the cap, and the whole
//! process tree ended together. Here the memory is the tree's, not only the
//! first process's: `cargo test` is small and the `rustc` under it isn't.
//!
//! A run can also be called off from outside (`cancel`), which is how an
//! edit to the files a run tests ends that run instead of waiting for it.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::commands::Spec;

/// How often memory is read while a command runs, once it has run a while.
/// The first readings come sooner, so a short run is still measured.
const MEMORY_EVERY: Duration = Duration::from_millis(500);
const MEMORY_FIRST: Duration = Duration::from_millis(40);
/// How often the caller is asked whether to call the run off.
const CANCEL_EVERY: Duration = Duration::from_millis(250);
/// The longest pause between checks on a running command.
const POLL_MAX: Duration = Duration::from_millis(100);
/// Output kept per stream; a runner that prints more is cut, not stored.
const MAX_OUTPUT: usize = 8 << 20;

#[derive(Clone, Copy, Debug)]
pub struct Budget {
    pub timeout: Duration,
    pub max_mb: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stop {
    TookTooLong(Duration),
    TooMuchMemory(u64),
    Spawn(String),
}

impl Stop {
    /// In the words the desktop app uses for its own helpers.
    pub fn plain(&self) -> String {
        match self {
            Stop::TookTooLong(d) => {
                format!("Aura stopped them after {} seconds so they wouldn't slow your computer down", d.as_secs())
            }
            Stop::TooMuchMemory(mb) => {
                format!("Aura stopped them when they passed {mb} MB of memory so they wouldn't slow your computer down")
            }
            Stop::Spawn(e) => format!("the runner couldn't start ({e})"),
        }
    }
}

#[derive(Debug)]
pub enum Ended {
    /// It ran to the end; stdout then stderr.
    Finished { output: String, code: Option<i32> },
    Stopped(Stop),
    /// `cancel` said so.
    Cancelled,
}

#[derive(Debug)]
pub struct Ran {
    pub ended: Ended,
    pub peak_mb: u64,
    pub took: Duration,
}

/// Run `spec` with exactly `env` (plus the spec's own variables).
/// `started` hears the process group once it exists.
pub fn run(spec: &Spec, env: &[(String, String)], budget: Budget, started: &mut dyn FnMut(i32), cancel: &mut dyn FnMut() -> bool) -> Ran {
    let began = Instant::now();
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args).current_dir(&spec.cwd).env_clear();
    cmd.envs(env.iter().map(|(k, v)| (k, v)));
    cmd.envs(spec.env.iter().map(|(k, v)| (k, v)));
    if spec.runner.heavy() && !env.iter().any(|(k, _)| k == "CARGO_BUILD_JOBS") {
        // The repo's own setting wins; without one a check build stays small.
        cmd.env("CARGO_BUILD_JOBS", "2");
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.process_group(0);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Ran { ended: Ended::Stopped(Stop::Spawn(e.to_string())), peak_mb: 0, took: began.elapsed() },
    };
    let pid = child.id();
    started(pid as i32);
    let out = drain(child.stdout.take());
    let err = drain(child.stderr.take());

    let mut sys = sysinfo::System::new();
    let mut peak_mb = 0;
    let mut memory_every = MEMORY_FIRST;
    let mut next_memory = Instant::now() + memory_every;
    let mut next_cancel = Instant::now() + CANCEL_EVERY;
    let mut pause = Duration::from_millis(5);
    let stop = loop {
        if ended(pid as i32) {
            break Ok(());
        }
        if began.elapsed() >= budget.timeout {
            break Err(Ended::Stopped(Stop::TookTooLong(budget.timeout)));
        }
        if Instant::now() >= next_memory {
            memory_every = (memory_every * 2).min(MEMORY_EVERY);
            next_memory = Instant::now() + memory_every;
            let mb = tree_mb(&mut sys, pid);
            peak_mb = peak_mb.max(mb);
            if mb > budget.max_mb {
                break Err(Ended::Stopped(Stop::TooMuchMemory(budget.max_mb)));
            }
        }
        if Instant::now() >= next_cancel {
            next_cancel = Instant::now() + CANCEL_EVERY;
            if cancel() {
                break Err(Ended::Cancelled);
            }
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(POLL_MAX);
    };
    // Anything the command started goes with it, whether it ended or was
    // ended. The leader isn't reaped yet, so its pid, and with it the group's
    // id, can't have gone to another process; it is reaped right after.
    end_group(pid as i32);
    let (code, max_mb) = reap(pid as i32);
    peak_mb = peak_mb.max(max_mb);
    if let Err(ended) = stop {
        return Ran { ended, peak_mb, took: began.elapsed() };
    }
    let mut output = String::from_utf8_lossy(&out.join().unwrap_or_default()).into_owned();
    output.push('\n');
    output.push_str(&String::from_utf8_lossy(&err.join().unwrap_or_default()));
    Ran { ended: Ended::Finished { output, code }, peak_mb, took: began.elapsed() }
}

/// Whether `pid` has ended, leaving it unreaped: until it is reaped its pid
/// can't be given to another process.
fn ended(pid: i32) -> bool {
    // SAFETY: a zeroed siginfo_t is a valid out-parameter.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: valid out-pointer; `pid` is our own child.
        let r = unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) };
        if r == 0 {
            // SAFETY: waitid filled `info` (si_pid stays 0 while it runs).
            return unsafe { info.si_pid() } == pid;
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            // Not our child any more: nothing left to wait for.
            return true;
        }
    }
}

/// Wait for `pid` and reap it: its exit code and the most memory it or
/// anything it waited for held, in MB. Read here rather than through
/// `Child`, which drops the usage.
fn reap(pid: i32) -> (Option<i32>, u64) {
    let mut status: libc::c_int = 0;
    // SAFETY: zeroed rusage is a valid out-parameter.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: valid out-pointers; `pid` is our own child.
        let r = unsafe { libc::wait4(pid, &mut status, 0, &mut usage) };
        if r == pid {
            let code = libc::WIFEXITED(status).then(|| libc::WEXITSTATUS(status));
            return (code, max_rss_mb(usage.ru_maxrss));
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return (None, 0);
        }
    }
}

/// `ru_maxrss` is bytes on macOS and kilobytes elsewhere.
fn max_rss_mb(v: libc::c_long) -> u64 {
    let v = v.max(0) as u64;
    if cfg!(target_os = "macos") { v / 1024 / 1024 } else { v / 1024 }
}

/// End a process group, if anything is left in it.
pub fn end_group(group: i32) {
    if group > 1 {
        // SAFETY: signalling a process group this module created.
        unsafe {
            libc::kill(-group, libc::SIGKILL);
        }
    }
}

/// Whether a process group still has members.
#[cfg(test)]
pub fn group_alive(group: i32) -> bool {
    // SAFETY: signal 0 only checks for existence.
    group > 1 && unsafe { libc::kill(-group, 0) } == 0
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = pipe {
            let mut chunk = [0u8; 64 * 1024];
            loop {
                match p.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let room = MAX_OUTPUT.saturating_sub(buf.len());
                        buf.extend_from_slice(&chunk[..n.min(room)]);
                    }
                }
            }
        }
        buf
    })
}

/// Resident memory of `pid` and everything under it, in MB.
fn tree_mb(sys: &mut sysinfo::System, pid: u32) -> u64 {
    sys.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::All,
        true,
        sysinfo::ProcessRefreshKind::nothing().with_memory(),
    );
    let tree = descendants(sys, pid);
    let bytes: u64 = tree.iter().filter_map(|p| sys.process(sysinfo::Pid::from_u32(*p))).map(|p| p.memory()).sum();
    bytes / 1024 / 1024
}

/// `pid` and every process below it.
pub fn descendants(sys: &sysinfo::System, pid: u32) -> HashSet<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (p, proc_) in sys.processes() {
        if let Some(parent) = proc_.parent() {
            children.entry(parent.as_u32()).or_default().push(p.as_u32());
        }
    }
    let mut seen = HashSet::new();
    let mut stack = vec![pid];
    while let Some(p) = stack.pop() {
        if seen.insert(p) {
            stack.extend(children.get(&p).into_iter().flatten().copied());
        }
    }
    seen
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checks::commands::Runner;

    fn sh(script: &str) -> Spec {
        Spec {
            runner: Runner::Bun,
            cwd: std::env::temp_dir(),
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            env: vec![("FROM_SPEC".into(), "yes".into())],
            tests: Vec::new(),
        }
    }

    fn path() -> Vec<(String, String)> {
        vec![("PATH".to_string(), "/usr/bin:/bin".to_string())]
    }

    fn budget(secs: u64) -> Budget {
        Budget { timeout: Duration::from_secs(secs), max_mb: 4096 }
    }

    #[test]
    fn output_and_only_the_given_environment_reach_the_command() {
        let env = vec![("PATH".to_string(), "/usr/bin:/bin".to_string())];
        let ran = run(&sh("echo out $FROM_SPEC ${SECRET_TOKEN:-none}; echo err >&2; exit 3"), &env, budget(10), &mut |_| {}, &mut || false);
        let Ended::Finished { output, code } = ran.ended else { panic!("{:?}", ran.ended) };
        assert_eq!(code, Some(3));
        assert!(output.contains("out yes none") && output.contains("err"), "{output}");
    }

    #[test]
    fn a_run_past_its_time_is_stopped_with_everything_it_started() {
        let marker = tempfile::tempdir().unwrap();
        let flag = marker.path().join("survived");
        let script = format!("(sleep 3; touch {}) & sleep 30", flag.display());
        let mut group = 0;
        let ran = run(&sh(&script), &path(), Budget { timeout: Duration::from_millis(600), max_mb: 4096 }, &mut |g| group = g, &mut || false);
        assert!(matches!(ran.ended, Ended::Stopped(Stop::TookTooLong(_))), "{:?}", ran.ended);
        assert!(ran.took < Duration::from_secs(5));
        let gone = Instant::now() + Duration::from_secs(2);
        while group_alive(group) && Instant::now() < gone {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!group_alive(group), "the background child went with it");
        std::thread::sleep(Duration::from_millis(3200));
        assert!(!flag.exists(), "and never finished its work");
    }

    #[test]
    fn a_cancelled_run_ends_at_once() {
        let started = Instant::now();
        let mut asks = 0;
        let ran = run(&sh("sleep 30"), &path(), budget(60), &mut |_| {}, &mut || {
            asks += 1;
            asks >= 2
        });
        assert!(matches!(ran.ended, Ended::Cancelled));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn memory_over_the_cap_stops_the_run() {
        // A process that holds ~64 MB; capped at 16 MB.
        let spec = Spec {
            program: "/usr/bin/perl".into(),
            args: vec!["-e".into(), "my $x = 'a' x (64*1024*1024); sleep 20;".into()],
            ..sh("")
        };
        if !std::path::Path::new("/usr/bin/perl").exists() {
            return;
        }
        let ran = run(&spec, &path(), Budget { timeout: Duration::from_secs(15), max_mb: 16 }, &mut |_| {}, &mut || false);
        assert_eq!(ran.ended_stop(), Some(Stop::TooMuchMemory(16)));
        assert!(ran.peak_mb > 16);
    }

    impl Ran {
        fn ended_stop(&self) -> Option<Stop> {
            match &self.ended {
                Ended::Stopped(s) => Some(s.clone()),
                _ => None,
            }
        }
    }
}

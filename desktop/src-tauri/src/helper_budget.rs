//! Limits for the background helpers Aura starts.
//!
//! On 2026-11-21 one `aura change-note` ran for six minutes on a 13-file
//! commit. It held a full core, grew past 2 GB and pushed the Mac to the
//! bottom of its swap. Nothing was ever going to stop it. The bridge that
//! started it called `.output()`, which waits forever, so its comment about a
//! "generous timeout" described code that wasn't there. The Changes and Time
//! Machine views also ask for one change note per commit, all in the same
//! moment, so opening a long history started that many whole-repo analyses
//! side by side.
//!
//! Every helper that does whole-repo work now goes through [`output`] and
//! gets a [`Budget`]:
//!
//! * **A time limit.** Past it the helper and everything it started are
//!   stopped (see [`crate::child_reaper::terminate_tree`]). The limit holds
//!   too when the helper has exited and something it started keeps its
//!   output open.
//! * **A memory limit.** Its footprint is read twice a second and it is
//!   stopped the moment it passes the cap.
//! * **A turn.** Heavy helpers run [`HEAVY_LANES`] at a time. The rest wait,
//!   and a wait that outlasts the helper's own time limit gives up.
//! * **A job name.** Asking for the same job again replaces the earlier run,
//!   and [`cancel`] stops it, running or waiting. Screens use that to stop
//!   what they asked for when you leave them.
//!
//! Everything in flight is listed by [`running`] so the footer can show what
//! Aura is busy with and offer Stop. Helpers are also handed to
//! `child_reaper::track`, so quitting the app still sweeps them.

use std::collections::BTreeMap;
use std::io::Read;
use std::process::{Command, Output, Stdio};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::Serialize;

/// How many whole-repo helpers may run at the same time.
pub const HEAVY_LANES: usize = 1;

/// How often memory is read while a helper runs.
const MEMORY_EVERY: Duration = Duration::from_millis(500);

/// The longest pause between checks on a running helper. Checks start fast
/// so a helper that finishes in a few milliseconds isn't held up by the poll.
const POLL_MAX: Duration = Duration::from_millis(100);

/// What a helper may spend.
#[derive(Debug, Clone)]
pub struct Budget {
    /// What the footer calls it, in plain words: "Change note".
    pub what: &'static str,
    /// The folder it runs in, by name, so the footer can say where.
    pub place: String,
    /// Which job this is. A newer run of the same job replaces this one.
    pub job: String,
    pub timeout: Duration,
    pub max_mb: u64,
    /// Whole-repo work: waits for one of the [`HEAVY_LANES`].
    pub heavy: bool,
}

impl Budget {
    /// Whole-repo analysis: 90 s and 1.5 GB, one at a time.
    pub fn heavy(what: &'static str, job: impl Into<String>, cwd: &std::path::Path) -> Self {
        Self {
            what,
            place: place_of(cwd),
            job: job.into(),
            timeout: Duration::from_secs(90),
            max_mb: 1536,
            heavy: true,
        }
    }

    /// A lookup that should answer in moments: 20 s and 768 MB, no queue.
    pub fn light(what: &'static str, job: impl Into<String>, cwd: &std::path::Path) -> Self {
        Self {
            what,
            place: place_of(cwd),
            job: job.into(),
            timeout: Duration::from_secs(20),
            max_mb: 768,
            heavy: false,
        }
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn max_mb(mut self, max_mb: u64) -> Self {
        self.max_mb = max_mb;
        self
    }
}

fn place_of(cwd: &std::path::Path) -> String {
    cwd.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Why a helper didn't give an answer.
#[derive(Debug)]
pub enum Stopped {
    /// It never started.
    Spawn(std::io::Error),
    /// It waited its whole time limit for a turn.
    Busy(Duration),
    TookTooLong(Duration),
    TooMuchMemory(u64),
    /// The same job was asked for again, and the newer run took over.
    Replaced,
    /// Someone pressed Stop, or the screen that asked for it closed.
    Cancelled,
}

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Stopped::Spawn(e) => write!(f, "Aura couldn't start its helper: {e}"),
            Stopped::Busy(waited) => write!(
                f,
                "Aura was busy with other work for {} seconds, so it skipped this. Try again in a moment.",
                waited.as_secs()
            ),
            Stopped::TookTooLong(limit) => write!(
                f,
                "Aura stopped this after {} seconds so it wouldn't slow your computer down.",
                limit.as_secs()
            ),
            Stopped::TooMuchMemory(mb) => write!(
                f,
                "Aura stopped this when it passed {mb} MB of memory so it wouldn't slow your computer down."
            ),
            Stopped::Replaced => write!(f, "A newer request took this one's place."),
            Stopped::Cancelled => write!(f, "Stopped."),
        }
    }
}

impl std::error::Error for Stopped {}

/// One helper in flight, as the footer shows it.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Running {
    pub id: u64,
    pub what: String,
    pub place: String,
    pub seconds: u64,
    pub memory_mb: u64,
    /// Still waiting for its turn.
    pub waiting: bool,
}

struct Entry {
    what: &'static str,
    place: String,
    job: String,
    started: Instant,
    pid: Option<u32>,
    memory_mb: u64,
    waiting: bool,
    holds_lane: bool,
}

struct Book {
    next_id: u64,
    entries: BTreeMap<u64, Entry>,
    /// The newest generation of each job. An entry whose generation is older
    /// has been replaced or cancelled.
    generations: BTreeMap<String, u64>,
    /// Bumped by [`cancel`], so a stopped job isn't reported as replaced.
    cancelled: BTreeMap<String, u64>,
    heavy_running: usize,
}

static BOOK: Mutex<Book> = Mutex::new(Book {
    next_id: 1,
    entries: BTreeMap::new(),
    generations: BTreeMap::new(),
    cancelled: BTreeMap::new(),
    heavy_running: 0,
});

/// Wakes helpers waiting for a turn when one finishes or a job is cancelled.
static TURN: Condvar = Condvar::new();

fn book() -> MutexGuard<'static, Book> {
    // A panic elsewhere while holding the lock leaves the book as it was;
    // every update here is a single insert or remove, so it is still whole.
    BOOK.lock().unwrap_or_else(|e| e.into_inner())
}

impl Book {
    /// Why this entry should stop, if it has been superseded.
    fn verdict(&self, job: &str, generation: u64) -> Option<Stopped> {
        if self.generations.get(job).copied().unwrap_or(generation) == generation {
            return None;
        }
        if self.cancelled.get(job).copied() == self.generations.get(job).copied() {
            Some(Stopped::Cancelled)
        } else {
            Some(Stopped::Replaced)
        }
    }
}

/// Removes the entry when the run ends, however it ends, and hands its turn on.
struct Ticket {
    id: u64,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut b = book();
        let Some(entry) = b.entries.remove(&self.id) else { return };
        if entry.holds_lane {
            b.heavy_running = b.heavy_running.saturating_sub(1);
        }
        // Forget the job once nothing of it is left, so the book doesn't
        // grow by one key per commit ever looked at.
        // With no run of it left, nothing can be told apart by generation.
        let still_used = b.entries.values().any(|e| e.job == entry.job);
        if !still_used {
            b.generations.remove(&entry.job);
            b.cancelled.remove(&entry.job);
        }
        drop(b);
        TURN.notify_all();
    }
}

fn enter(budget: &Budget) -> (Ticket, u64) {
    let mut b = book();
    let generation = b.generations.get(&budget.job).copied().unwrap_or(0) + 1;
    b.generations.insert(budget.job.clone(), generation);
    let id = b.next_id;
    b.next_id += 1;
    b.entries.insert(
        id,
        Entry {
            what: budget.what,
            place: budget.place.clone(),
            job: budget.job.clone(),
            started: Instant::now(),
            pid: None,
            memory_mb: 0,
            waiting: budget.heavy,
            holds_lane: false,
        },
    );
    drop(b);
    // An older run of the same job may be waiting for its turn; wake it so it
    // notices it was replaced instead of holding a place in the queue.
    TURN.notify_all();
    (Ticket { id }, generation)
}

fn wait_for_turn(ticket: &Ticket, budget: &Budget, generation: u64) -> Result<(), Stopped> {
    let deadline = Instant::now() + budget.timeout;
    let mut b = book();
    loop {
        if let Some(stop) = b.verdict(&budget.job, generation) {
            return Err(stop);
        }
        if b.heavy_running < HEAVY_LANES {
            b.heavy_running += 1;
            if let Some(e) = b.entries.get_mut(&ticket.id) {
                e.waiting = false;
                e.holds_lane = true;
                e.started = Instant::now();
            }
            return Ok(());
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(Stopped::Busy(budget.timeout));
        }
        let pause = (deadline - now).min(Duration::from_millis(250));
        b = TURN.wait_timeout(b, pause).unwrap_or_else(|e| e.into_inner()).0;
    }
}

/// Run `cmd` inside `budget` and collect its output, like
/// [`Command::output`] but with limits.
///
/// Blocking: call it from `crate::blocking::run` or another blocking thread,
/// never straight from an async command.
pub fn output(mut cmd: Command, budget: Budget) -> Result<Output, Stopped> {
    let (ticket, generation) = enter(&budget);
    if budget.heavy {
        wait_for_turn(&ticket, &budget, generation)?;
    }

    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    crate::child_reaper::own_process_group_std(&mut cmd);
    let mut child = cmd.spawn().map_err(Stopped::Spawn)?;
    let pid = child.id();
    crate::child_reaper::track(Some(pid), budget.what);
    if let Some(e) = book().entries.get_mut(&ticket.id) {
        e.pid = Some(pid);
    }

    let out = drain(child.stdout.take());
    let err = drain(child.stderr.take());

    let started = Instant::now();
    let mut sys = sysinfo::System::new();
    let spid = sysinfo::Pid::from_u32(pid);
    let mut next_memory = started;
    let mut pause = Duration::from_millis(5);

    let stop = loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => break None,
            Ok(None) => {}
        }
        if started.elapsed() >= budget.timeout {
            break Some(Stopped::TookTooLong(budget.timeout));
        }
        if let Some(stop) = book().verdict(&budget.job, generation) {
            break Some(stop);
        }
        if Instant::now() >= next_memory {
            next_memory = Instant::now() + MEMORY_EVERY;
            let mb = footprint_mb(&mut sys, spid);
            if let Some(e) = book().entries.get_mut(&ticket.id) {
                e.memory_mb = mb;
            }
            if mb > budget.max_mb {
                break Some(Stopped::TooMuchMemory(budget.max_mb));
            }
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(POLL_MAX);
    };

    if let Some(stop) = stop {
        let outcome = crate::child_reaper::terminate_tree(pid);
        if outcome.may_forget() {
            // Reap it so the pid isn't left as a zombie. Only after it is
            // gone: waiting on a survivor would block this thread.
            let _ = child.wait();
            crate::child_reaper::forget(Some(pid));
        }
        tracing::warn!(
            pid,
            what = budget.what,
            place = %budget.place,
            reason = %stop,
            outcome = ?outcome,
            "stopped a background helper"
        );
        // The readers end on their own once the pipes close; nothing waits
        // on them, in case something outside the group still holds a pipe.
        return Err(stop);
    }

    let status = child.wait().map_err(Stopped::Spawn)?;
    crate::child_reaper::forget(Some(pid));
    // It has exited, but something it started can still hold its output.
    while !(out.is_finished() && err.is_finished()) {
        let stop = if started.elapsed() >= budget.timeout {
            Some(Stopped::TookTooLong(budget.timeout))
        } else {
            book().verdict(&budget.job, generation)
        };
        if let Some(stop) = stop {
            // Elsewhere we only stop waiting: what holds the pipe lives on.
            #[cfg(unix)]
            crate::child_reaper::end_group(pid);
            return Err(stop);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(Output {
        status,
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    })
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    })
}

fn footprint_mb(sys: &mut sysinfo::System, pid: sysinfo::Pid) -> u64 {
    sys.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::Some(&[pid]),
        true,
        sysinfo::ProcessRefreshKind::new().with_memory(),
    );
    sys.process(pid).map(|p| p.memory() / 1024 / 1024).unwrap_or(0)
}

/// Everything in flight, oldest first.
pub fn running() -> Vec<Running> {
    let b = book();
    b.entries
        .iter()
        .map(|(id, e)| Running {
            id: *id,
            what: e.what.to_string(),
            place: e.place.clone(),
            seconds: e.started.elapsed().as_secs(),
            memory_mb: e.memory_mb,
            waiting: e.waiting,
        })
        .collect()
}

/// Stop a job, running or waiting. Returns whether anything was there.
pub fn cancel(job: &str) -> bool {
    let mut b = book();
    if !b.entries.values().any(|e| e.job == job) {
        return false;
    }
    let next = b.generations.get(job).copied().unwrap_or(0) + 1;
    b.generations.insert(job.to_string(), next);
    b.cancelled.insert(job.to_string(), next);
    drop(b);
    TURN.notify_all();
    true
}

/// Stop the helper the footer lists as `id`.
pub fn stop(id: u64) -> bool {
    let job = book().entries.get(&id).map(|e| e.job.clone());
    job.map(|j| cancel(&j)).unwrap_or(false)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut c = Command::new("sh");
        c.args(["-c", script]);
        c
    }

    /// The heavy tests share the one lane, so they must not overlap.
    static LANE: Mutex<()> = Mutex::new(());

    fn budget(job: &str) -> Budget {
        Budget::light("Test helper", job, std::path::Path::new("/tmp/proj"))
    }

    #[test]
    fn a_quick_helper_answers_like_output_would() {
        let out = output(sh("printf hello; printf oops >&2; exit 3"), budget("t-quick")).unwrap();
        assert_eq!(out.stdout, b"hello");
        assert_eq!(out.stderr, b"oops");
        assert_eq!(out.status.code(), Some(3));
        assert!(!book().entries.values().any(|e| e.job == "t-quick"), "a finished run left its entry");
        assert!(!book().generations.contains_key("t-quick"));
    }

    #[test]
    fn a_helper_past_its_time_is_stopped_with_its_children() {
        let marker = std::env::temp_dir().join(format!("aura-budget-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        // The grandchild would write the marker after 3 s if the group survived.
        let script = format!("(sleep 3; touch {}) & sleep 30", marker.display());
        let t = Instant::now();
        let err = output(sh(&script), budget("t-slow").timeout(Duration::from_millis(400))).unwrap_err();
        assert!(matches!(err, Stopped::TookTooLong(_)), "{err:?}");
        assert!(t.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(3500));
        assert!(!marker.exists(), "a child of the stopped helper kept running");
    }

    #[test]
    fn a_child_holding_the_output_does_not_outlast_the_limit() {
        let t = Instant::now();
        let err = output(sh("echo hi; sleep 20 & exit 0"), budget("t-held").timeout(Duration::from_millis(800)))
            .unwrap_err();
        assert!(matches!(err, Stopped::TookTooLong(_)), "{err:?}");
        assert!(t.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn asking_for_the_same_job_again_replaces_the_first_run() {
        let first = std::thread::spawn(|| output(sh("sleep 20"), budget("t-same")));
        std::thread::sleep(Duration::from_millis(300));
        let second = output(sh("printf second"), budget("t-same")).unwrap();
        assert_eq!(second.stdout, b"second");
        assert!(matches!(first.join().unwrap(), Err(Stopped::Replaced)));
    }

    #[test]
    fn cancel_stops_a_running_job_and_says_so() {
        let run = std::thread::spawn(|| output(sh("sleep 20"), budget("t-cancel")));
        std::thread::sleep(Duration::from_millis(300));
        assert!(running().iter().any(|r| r.what == "Test helper"));
        assert!(cancel("t-cancel"));
        assert!(matches!(run.join().unwrap(), Err(Stopped::Cancelled)));
        assert!(!cancel("t-cancel"), "nothing is left to cancel");
    }

    #[test]
    fn heavy_helpers_take_turns_and_a_waiting_one_can_be_cancelled() {
        let _lane = LANE.lock().unwrap_or_else(|e| e.into_inner());
        let heavy = |job: &str| Budget::heavy("Heavy test", job, std::path::Path::new("/tmp/h"));
        let a = std::thread::spawn(move || output(sh("sleep 1; printf a"), heavy("t-heavy-a")));
        std::thread::sleep(Duration::from_millis(200));
        let b = std::thread::spawn(move || output(sh("printf b"), heavy("t-heavy-b")));
        std::thread::sleep(Duration::from_millis(200));
        let waiting: Vec<_> = running().into_iter().filter(|r| r.what == "Heavy test").collect();
        assert_eq!(waiting.iter().filter(|r| r.waiting).count(), 1, "{waiting:?}");
        assert!(cancel("t-heavy-b"));
        assert!(matches!(b.join().unwrap(), Err(Stopped::Cancelled)));
        assert_eq!(a.join().unwrap().unwrap().stdout, b"a");
    }

    #[test]
    fn a_wait_longer_than_the_helper_s_own_limit_gives_up() {
        let _lane = LANE.lock().unwrap_or_else(|e| e.into_inner());
        let heavy = |job: &str, t: u64| {
            Budget::heavy("Busy test", job, std::path::Path::new("/tmp/b")).timeout(Duration::from_millis(t))
        };
        let a = std::thread::spawn(move || output(sh("sleep 2"), heavy("t-busy-a", 5000)));
        std::thread::sleep(Duration::from_millis(200));
        let err = output(sh("printf never"), heavy("t-busy-b", 300)).unwrap_err();
        assert!(matches!(err, Stopped::Busy(_)), "{err:?}");
        a.join().unwrap().unwrap();
    }

    #[test]
    fn a_helper_past_its_memory_limit_is_stopped() {
        // perl holds a 300 MB string; the cap is 100 MB.
        let mut c = Command::new("perl");
        c.args(["-e", "my $x = 'a' x (300 * 1024 * 1024); sleep 20"]);
        let t = Instant::now();
        let err = output(c, budget("t-memory").max_mb(100)).unwrap_err();
        assert!(matches!(err, Stopped::TooMuchMemory(100)), "{err:?}");
        assert!(t.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn the_reasons_are_said_in_plain_words() {
        assert_eq!(
            Stopped::TookTooLong(Duration::from_secs(90)).to_string(),
            "Aura stopped this after 90 seconds so it wouldn't slow your computer down."
        );
        assert!(Stopped::TooMuchMemory(1536).to_string().contains("1536 MB"));
        assert_eq!(Stopped::Cancelled.to_string(), "Stopped.");
    }
}

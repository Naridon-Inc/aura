//! The resident process: accept, fork, report, keep warm, and leave when idle.
//!
//! One loop, one thread. It waits (`poll`) on the listening socket, a pipe
//! the SIGCHLD handler writes to, every running command's client connection
//! (to notice a client that went away) and every child's report pipe. It
//! never blocks on anything but that wait and the few milliseconds a client
//! takes to hand over a request.
//!
//! Commands are taken in two lanes:
//!
//! - **Now** (`validate-tool`, `live check`, `snapshot-file`, `beat`): started
//!   at once, up to [`MAX_NOW`] at a time. Past that the client is told
//!   "busy" and runs the command itself, so a burst never waits in line.
//! - **Capture** (`log-intent`): nobody waits on it, and several captures of
//!   one repository at once only fight over the same files. One runs per
//!   repository, [`MAX_CAPTURES`] in all, and up to [`MAX_WAITING`] more wait
//!   their turn; past that, the client runs its capture itself.
//!
//! The resident leaves after [`DEFAULT_IDLE`] without a request
//! (`AURA_RESIDENT_IDLE_SECS` changes it), or as soon as it is idle once its
//! socket has been removed or replaced, or its executable has changed.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use super::child::{self, Assignment};
use super::client::{peer_uid, set_cloexec};
use super::report::{LineReader, Report};
use super::{lane_for, outlines, place, wire, zones, Lane};

const IDLE_ENV: &str = "AURA_RESIDENT_IDLE_SECS";
/// How long the resident stays with nothing to do.
const DEFAULT_IDLE: Duration = Duration::from_secs(300);
/// Now-lane commands running at once.
const MAX_NOW: usize = 8;
/// Captures running at once, across repositories.
const MAX_CAPTURES: usize = 2;
/// Captures waiting for their repository's turn.
const MAX_WAITING: usize = 32;
/// How long a client may take to hand over its request and say go.
const HANDSHAKE_WAIT: Duration = Duration::from_secs(1);
/// A background zone fetch still running after this long is ended.
const REFRESH_LIMIT: Duration = Duration::from_secs(30);
/// A check run past this is ended; its own limits should end it far sooner.
const CHECKS_LIMIT: Duration = Duration::from_secs(20 * 60);
/// The loop wakes at least this often to refresh, prune and check for idleness.
const TICK: Duration = Duration::from_secs(1);

/// Run the resident until it is idle. Never returns.
pub(crate) fn run() -> ! {
    let code = match serve() {
        Ok(()) => 0,
        Err(_) => 1,
    };
    std::process::exit(code)
}

fn serve() -> io::Result<()> {
    fill_standard_fds();
    let dir = place::run_dir().ok_or_else(|| other("no run directory"))?;
    let build = place::build_id().ok_or_else(|| other("no build id"))?;
    place::ensure_private_dir(&dir)?;
    // Everything below is named relative to the run directory: a socket path
    // has to fit in about a hundred bytes, and a home directory may not.
    std::env::set_current_dir(&dir)?;
    let lock = take_lock(&place::lock_name(&build))?;
    let _ = std::fs::remove_file(place::starting_name(&build));
    sweep_other_builds(&build);
    let socket = place::socket_name(&build);
    let listener = listen(&socket)?;
    let bound = std::fs::symlink_metadata(&socket)?.ino();
    let signals = SignalPipe::install()?;
    zones::init();
    outlines::init();

    let mut server = Server {
        build,
        listener: Some(listener),
        signals,
        jobs: Vec::new(),
        waiting: VecDeque::new(),
        idle_limit: idle_limit(),
        last_request: Instant::now(),
        retiring: false,
    };
    server.serve(&socket, bound);

    // Stop taking connections before the socket goes, so nobody is admitted
    // into a resident that is leaving.
    server.listener = None;
    if std::fs::symlink_metadata(&socket).map(|m| m.ino()).ok() == Some(bound) {
        let _ = std::fs::remove_file(&socket);
    }
    drop(lock);
    Ok(())
}

enum Work {
    Command { lane: Lane, repo: PathBuf },
    Refresh { key: String, learned: bool },
    /// Running a repository's queued checks; `again` when more were asked
    /// for while it ran, so it starts once more when it ends.
    Checks { repo: PathBuf, again: bool },
}

struct Job {
    pid: libc::pid_t,
    work: Work,
    /// The client's connection, until it has its status or has gone.
    client: Option<OwnedFd>,
    report: Option<OwnedFd>,
    reader: LineReader,
    started: Instant,
}

/// A capture admitted and waiting for its repository's turn.
struct Waiting {
    request: wire::Request,
    fds: Vec<OwnedFd>,
    client: OwnedFd,
    repo: PathBuf,
}

struct Server {
    build: String,
    listener: Option<OwnedFd>,
    signals: SignalPipe,
    jobs: Vec<Job>,
    waiting: VecDeque<Waiting>,
    idle_limit: Duration,
    last_request: Instant,
    /// Set once this resident should not outlive its current work.
    retiring: bool,
}

#[derive(Clone, Copy)]
enum Slot {
    Listener,
    Signals,
    Report(usize),
    Client(usize),
    Waiting(usize),
}

impl Server {
    fn serve(&mut self, socket: &str, bound: u64) {
        let mut last_tick = Instant::now();
        loop {
            let (mut fds, slots) = self.poll_set();
            // SAFETY: `fds` is a valid array of pollfd of the length passed.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, TICK.as_millis() as i32) };
            if ready > 0 {
                let mut gone = Vec::new();
                for (pfd, slot) in fds.iter().zip(&slots) {
                    if pfd.revents == 0 {
                        continue;
                    }
                    match *slot {
                        Slot::Report(i) => self.read_reports(i),
                        Slot::Client(i) => self.check_client(i),
                        Slot::Waiting(i) => {
                            if client_gone(self.waiting[i].client.as_raw_fd()) {
                                gone.push(i);
                            }
                        }
                        Slot::Signals => self.signals.drain(),
                        Slot::Listener => {}
                    }
                }
                for i in gone.into_iter().rev() {
                    self.waiting.remove(i);
                }
                let listener_ready = fds.iter().zip(&slots).any(|(p, s)| matches!(s, Slot::Listener) && p.revents != 0);
                if listener_ready {
                    self.accept_all();
                }
            }
            self.reap();
            self.start_waiting();
            if last_tick.elapsed() >= TICK {
                last_tick = Instant::now();
                self.tick(socket, bound);
            }
            if self.should_leave() {
                return;
            }
        }
    }

    fn poll_set(&self) -> (Vec<libc::pollfd>, Vec<Slot>) {
        let mut fds = Vec::new();
        let mut slots = Vec::new();
        let mut add = |fd: RawFd, slot: Slot| {
            fds.push(libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
            slots.push(slot);
        };
        if let Some(listener) = &self.listener {
            if !self.retiring {
                add(listener.as_raw_fd(), Slot::Listener);
            }
        }
        add(self.signals.read.as_raw_fd(), Slot::Signals);
        for (i, job) in self.jobs.iter().enumerate() {
            if let Some(report) = &job.report {
                add(report.as_raw_fd(), Slot::Report(i));
            }
            if let Some(client) = &job.client {
                add(client.as_raw_fd(), Slot::Client(i));
            }
        }
        for (i, w) in self.waiting.iter().enumerate() {
            add(w.client.as_raw_fd(), Slot::Waiting(i));
        }
        (fds, slots)
    }

    fn accept_all(&mut self) {
        loop {
            let Some(listener) = &self.listener else { return };
            // SAFETY: accepting on our listening socket; no address wanted.
            let raw = unsafe { libc::accept(listener.as_raw_fd(), std::ptr::null_mut(), std::ptr::null_mut()) };
            if raw < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return;
            }
            // SAFETY: a descriptor accept() just returned is ours alone.
            let conn = unsafe { OwnedFd::from_raw_fd(raw) };
            self.last_request = Instant::now();
            self.take(conn);
        }
    }

    /// One client's request: refuse it, or admit it and start or queue it.
    fn take(&mut self, conn: OwnedFd) {
        let fd = conn.as_raw_fd();
        set_cloexec(fd);
        set_blocking(fd);
        wire::quiet_on_hangup(fd);
        if wire::set_read_timeout(fd, Some(HANDSHAKE_WAIT)).is_err() {
            return;
        }
        if peer_uid(fd) != Some(place::effective_uid()) {
            return;
        }
        let Ok((request, fds)) = wire::recv_request(fd) else { return };
        if request.build != self.build {
            let _ = wire::send_byte(fd, wire::OTHER_BUILD);
            return;
        }
        let args: Vec<OsString> = request.argv.iter().map(OsString::from).collect();
        let Some(lane) = lane_for(&args) else {
            let _ = wire::send_byte(fd, wire::BUSY);
            return;
        };
        if !fork_is_safe() {
            let _ = wire::send_byte(fd, wire::BUSY);
            return;
        }
        let repo = repo_of(&request.cwd);
        let start_now = match lane {
            Lane::Now if self.running(|w| matches!(w, Work::Command { lane: Lane::Now, .. })) < MAX_NOW => true,
            Lane::Capture if self.capture_may_start(&repo) => true,
            Lane::Capture if self.waiting.len() < MAX_WAITING => false,
            _ => {
                let _ = wire::send_byte(fd, wire::BUSY);
                return;
            }
        };
        if wire::send_byte(fd, wire::ADMIT).is_err() {
            return;
        }
        if !matches!(wire::read_byte(fd), Ok(Some(wire::GO))) {
            return;
        }
        let _ = wire::set_read_timeout(fd, None);
        if start_now {
            self.start_command(request, fds, conn, lane, repo);
        } else {
            self.waiting.push_back(Waiting { request, fds, client: conn, repo });
        }
    }

    fn start_command(&mut self, request: wire::Request, fds: Vec<OwnedFd>, client: OwnedFd, lane: Lane, repo: PathBuf) {
        let Ok((read, write)) = report_pipe() else {
            let _ = wire::send_status(client.as_raw_fd(), wire::NOT_RUN, 0);
            return;
        };
        // SAFETY: this process is single-threaded (checked before admitting),
        // so the child is a complete copy with no lock held by anyone else.
        match unsafe { libc::fork() } {
            -1 => {
                let _ = wire::send_status(client.as_raw_fd(), wire::NOT_RUN, 0);
            }
            0 => child::run(Assignment { request, fds, report_fd: write.as_raw_fd() }),
            pid => {
                // SAFETY: putting the new child in its own group, as it does
                // itself; whichever runs first wins and both mean the same.
                unsafe {
                    libc::setpgid(pid, pid);
                }
                drop(write);
                drop(fds);
                self.jobs.push(Job {
                    pid,
                    work: Work::Command { lane, repo },
                    client: Some(client),
                    report: Some(read),
                    reader: LineReader::default(),
                    started: Instant::now(),
                });
            }
        }
    }

    fn start_refresh(&mut self, key: String, request: zones::ZoneRequest) {
        let Ok((read, write)) = report_pipe() else {
            zones::with_store(|s| s.refresh_failed(&key));
            return;
        };
        // SAFETY: as in `start_command`.
        match unsafe { libc::fork() } {
            -1 => {
                zones::with_store(|s| s.refresh_failed(&key));
            }
            0 => child::refresh(request, write.as_raw_fd()),
            pid => {
                // SAFETY: as in `start_command`.
                unsafe {
                    libc::setpgid(pid, pid);
                }
                drop(write);
                self.jobs.push(Job {
                    pid,
                    work: Work::Refresh { key, learned: false },
                    client: None,
                    report: Some(read),
                    reader: LineReader::default(),
                    started: Instant::now(),
                });
            }
        }
    }

    /// Run `repo`'s queued checks, unless that is already happening.
    fn want_checks(&mut self, repo: PathBuf) {
        for job in &mut self.jobs {
            if let Work::Checks { repo: running, again } = &mut job.work {
                if *running == repo {
                    *again = true;
                    return;
                }
            }
        }
        if fork_is_safe() {
            self.start_checks(repo);
        }
    }

    fn start_checks(&mut self, repo: PathBuf) {
        // SAFETY: as in `start_command`.
        match unsafe { libc::fork() } {
            -1 => {}
            0 => child::checks(repo),
            pid => {
                // SAFETY: as in `start_command`.
                unsafe {
                    libc::setpgid(pid, pid);
                }
                self.jobs.push(Job {
                    pid,
                    work: Work::Checks { repo, again: false },
                    client: None,
                    report: None,
                    reader: LineReader::default(),
                    started: Instant::now(),
                });
            }
        }
    }

    fn start_waiting(&mut self) {
        while let Some(pos) = self.waiting.iter().position(|w| self.capture_may_start(&w.repo)) {
            let Some(w) = self.waiting.remove(pos) else { break };
            self.start_command(w.request, w.fds, w.client, Lane::Capture, w.repo);
        }
    }

    fn capture_may_start(&self, repo: &Path) -> bool {
        let captures = || {
            self.jobs.iter().filter_map(|j| match &j.work {
                Work::Command { lane: Lane::Capture, repo: running } => Some(running),
                _ => None,
            })
        };
        captures().count() < MAX_CAPTURES && !captures().any(|running| running == repo)
    }

    fn running(&self, pick: impl Fn(&Work) -> bool) -> usize {
        self.jobs.iter().filter(|j| pick(&j.work)).count()
    }

    fn read_reports(&mut self, i: usize) {
        let Some(fd) = self.jobs[i].report.as_ref().map(|r| r.as_raw_fd()) else { return };
        let mut buf = vec![0u8; 64 * 1024];
        // SAFETY: reading into a buffer of the length passed.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n == 0 {
            self.jobs[i].report = None;
            return;
        }
        if n < 0 {
            let kind = io::Error::last_os_error().kind();
            if kind != io::ErrorKind::WouldBlock && kind != io::ErrorKind::Interrupted {
                self.jobs[i].report = None;
            }
            return;
        }
        let reports = self.jobs[i].reader.feed(&buf[..n as usize]);
        for report in reports {
            self.apply(i, report);
        }
    }

    /// Read whatever an exited child left in its pipe.
    fn drain_reports(&mut self, i: usize) {
        for _ in 0..1024 {
            if self.jobs[i].report.is_none() {
                return;
            }
            let fd = self.jobs[i].report.as_ref().map(|r| r.as_raw_fd()).unwrap_or(-1);
            let mut probe = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            // SAFETY: one valid pollfd; zero timeout.
            if unsafe { libc::poll(&mut probe, 1, 0) } <= 0 {
                return;
            }
            self.read_reports(i);
        }
    }

    fn apply(&mut self, i: usize, report: Report) {
        let now = zones::now_ms();
        let is_command = matches!(self.jobs[i].work, Work::Command { .. });
        match report {
            Report::Done { code } if is_command => self.answer_client(i, wire::EXITED, code),
            Report::NotRun if is_command => self.answer_client(i, wire::NOT_RUN, 0),
            Report::ZoneAsked { key } => {
                zones::with_store(|s| s.asked(&key, now));
            }
            Report::ZoneLearned { request, answer } => {
                zones::with_store(|s| s.learned(request, answer, is_command, now));
                if let Work::Refresh { learned, .. } = &mut self.jobs[i].work {
                    *learned = true;
                }
            }
            Report::OutlineUsed { key } => {
                outlines::with_cache(|c| c.used(&key));
            }
            Report::Outlined { key, symbols } if is_command => {
                outlines::with_cache(|c| c.insert(key, symbols));
            }
            Report::ChecksWanted { repo } if is_command => self.want_checks(repo),
            _ => {}
        }
    }

    fn answer_client(&mut self, i: usize, tag: u8, value: i32) {
        if let Some(client) = self.jobs[i].client.take() {
            let _ = wire::send_status(client.as_raw_fd(), tag, value);
        }
    }

    /// The client of a running command went away before its answer: end the
    /// command, as a client killed mid-run would have ended it.
    fn check_client(&mut self, i: usize) {
        let Some(fd) = self.jobs[i].client.as_ref().map(|c| c.as_raw_fd()) else { return };
        if client_gone(fd) {
            self.jobs[i].client = None;
            // SAFETY: signalling the child's own process group.
            unsafe {
                libc::kill(-self.jobs[i].pid, libc::SIGTERM);
            }
        }
    }

    fn reap(&mut self) {
        loop {
            let mut status: libc::c_int = 0;
            // SAFETY: a valid out-pointer for the status.
            let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            if pid <= 0 {
                return;
            }
            let Some(i) = self.jobs.iter().position(|j| j.pid == pid) else { continue };
            self.drain_reports(i);
            if libc::WIFEXITED(status) {
                self.answer_client(i, wire::EXITED, libc::WEXITSTATUS(status));
            } else if libc::WIFSIGNALED(status) {
                self.answer_client(i, wire::SIGNALLED, libc::WTERMSIG(status));
            } else {
                self.answer_client(i, wire::EXITED, 1);
            }
            let job = self.jobs.remove(i);
            if let Work::Refresh { key, learned: false } = &job.work {
                zones::with_store(|s| s.refresh_failed(key));
            }
            if let Work::Checks { repo, again } = job.work {
                if libc::WIFSIGNALED(status) {
                    // Killed mid-run: end the tests it had started.
                    crate::checks::runner::end_left_behind(&repo);
                }
                if again && fork_is_safe() {
                    self.start_checks(repo);
                }
            }
        }
    }

    fn tick(&mut self, socket: &str, bound: u64) {
        let now = zones::now_ms();
        zones::with_store(|s| s.prune(now));
        for job in &self.jobs {
            let limit = match job.work {
                Work::Refresh { .. } => Some(REFRESH_LIMIT),
                Work::Checks { .. } => Some(CHECKS_LIMIT),
                Work::Command { .. } => None,
            };
            if limit.is_some_and(|l| job.started.elapsed() > l) {
                // SAFETY: signalling the refresher's own process group.
                unsafe {
                    libc::kill(-job.pid, libc::SIGKILL);
                }
            }
        }
        let quiet = self.last_request.elapsed() >= self.idle_limit;
        if !quiet && !self.retiring {
            let busy = self.running(|w| matches!(w, Work::Refresh { .. }));
            let room = zones::MAX_REFRESHERS.saturating_sub(busy);
            if room > 0 && fork_is_safe() {
                for (key, request) in zones::with_store(|s| s.due(now, room)).unwrap_or_default() {
                    self.start_refresh(key, request);
                }
            }
        }
        let still_ours = std::fs::symlink_metadata(socket).map(|m| m.ino()).ok() == Some(bound);
        let same_build = place::build_id().as_deref() == Some(self.build.as_str());
        if !still_ours || !same_build {
            self.retiring = true;
        }
    }

    fn should_leave(&self) -> bool {
        let idle = self.retiring || self.last_request.elapsed() >= self.idle_limit;
        idle && self.jobs.is_empty() && self.waiting.is_empty()
    }
}

/// The repository a command runs in: the nearest directory holding `.git`,
/// or the working directory itself when there is none.
fn repo_of(cwd: &str) -> PathBuf {
    let start = Path::new(cwd);
    start
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(start)
        .to_path_buf()
}

fn idle_limit() -> Duration {
    std::env::var(IDLE_ENV)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|s| *s > 0)
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_IDLE)
}

/// Forking is only safe while this process has never had a second thread.
/// It never should; this makes sure, rather than trusting every dependency.
#[cfg(target_os = "macos")]
fn fork_is_safe() -> bool {
    unsafe extern "C" {
        fn pthread_is_threaded_np() -> libc::c_int;
    }
    // SAFETY: a query with no arguments and no side effects.
    unsafe { pthread_is_threaded_np() == 0 }
}

#[cfg(not(target_os = "macos"))]
fn fork_is_safe() -> bool {
    std::fs::read_dir("/proc/self/task").map(|d| d.count() == 1).unwrap_or(false)
}

/// True when the peer of a connection that polled readable has closed it.
fn client_gone(fd: RawFd) -> bool {
    let mut byte = [0u8; 1];
    // SAFETY: a one-byte buffer; MSG_DONTWAIT keeps this from blocking.
    let n = unsafe { libc::recv(fd, byte.as_mut_ptr() as *mut libc::c_void, 1, libc::MSG_DONTWAIT) };
    if n == 0 {
        return true;
    }
    n < 0 && !matches!(io::Error::last_os_error().kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted)
}

/// A pipe for a child's reports. The read end does not block the loop; both
/// ends close on exec, so nothing a command runs can hold the pipe open.
fn report_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut ends = [0 as RawFd; 2];
    // SAFETY: a valid array of two descriptors.
    if unsafe { libc::pipe(ends.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: descriptors pipe() just returned are ours alone.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])) };
    set_cloexec(read.as_raw_fd());
    set_cloexec(write.as_raw_fd());
    set_nonblocking(read.as_raw_fd());
    Ok((read, write))
}

fn take_lock(name: &str) -> io::Result<OwnedFd> {
    let path = place::c_path(Path::new(name)).ok_or_else(|| other("bad lock name"))?;
    // SAFETY: a valid path; the result is owned at once.
    let raw = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC, 0o600) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a descriptor open() just returned is ours alone.
    let lock = unsafe { OwnedFd::from_raw_fd(raw) };
    // SAFETY: locking our own descriptor.
    if unsafe { libc::flock(raw, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(lock)
}

/// Remove the sockets of other builds whose resident is gone.
fn sweep_other_builds(build: &str) {
    let Ok(dir) = std::fs::read_dir(".") else { return };
    let own = place::socket_name(build);
    for entry in dir.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(other_build) = name.strip_suffix(".sock") else { continue };
        if name == own {
            continue;
        }
        let lock = place::lock_name(other_build);
        if let Ok(held) = take_lock(&lock) {
            let _ = std::fs::remove_file(name);
            let _ = std::fs::remove_file(place::starting_name(other_build));
            let _ = std::fs::remove_file(&lock);
            drop(held);
        }
    }
}

fn listen(name: &str) -> io::Result<OwnedFd> {
    // The lock is ours, so whatever socket is here is a dead resident's.
    let _ = std::fs::remove_file(name);
    let addr = super::client::unix_address(Path::new(name)).ok_or_else(|| other("socket name too long"))?;
    // SAFETY: socket() has no preconditions; the result is owned at once.
    let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a descriptor socket() just returned is ours alone.
    let sock = unsafe { OwnedFd::from_raw_fd(raw) };
    set_cloexec(raw);
    // SAFETY: addr is a fully initialised sockaddr_un of the size passed.
    let rc = unsafe {
        libc::bind(
            raw,
            &addr as *const libc::sockaddr_un as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(name, std::fs::Permissions::from_mode(0o600))?;
    // SAFETY: listening on our bound socket.
    if unsafe { libc::listen(raw, 64) } != 0 {
        return Err(io::Error::last_os_error());
    }
    set_nonblocking(raw);
    Ok(sock)
}

/// Make sure 0, 1 and 2 are open, so no descriptor the resident opens later
/// can land on one of them and be mistaken for a standard stream by a child.
fn fill_standard_fds() {
    for fd in 0..3 {
        // SAFETY: querying a descriptor number; opening /dev/null takes the
        // lowest free number, which is `fd` when it was closed.
        unsafe {
            if libc::fcntl(fd, libc::F_GETFD) == -1 {
                libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
            }
        }
    }
}

fn set_nonblocking(fd: RawFd) {
    // SAFETY: fcntl on a descriptor we own.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

/// An accepted socket can inherit the listener's non-blocking flag; the
/// handshake wants plain reads with a timeout.
fn set_blocking(fd: RawFd) {
    // SAFETY: fcntl on a descriptor we own.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK);
        }
    }
}

fn other(what: &str) -> io::Error {
    io::Error::other(what.to_string())
}

/// The write end the SIGCHLD handler wakes the loop through.
static SIGNAL_WRITE: AtomicI32 = AtomicI32::new(-1);

struct SignalPipe {
    read: OwnedFd,
    _write: OwnedFd,
}

impl SignalPipe {
    fn install() -> io::Result<Self> {
        let (read, write) = report_pipe()?;
        set_nonblocking(write.as_raw_fd());
        SIGNAL_WRITE.store(write.as_raw_fd(), Ordering::SeqCst);
        // SAFETY: installing a handler that only calls write(2), which is
        // async-signal-safe, and restores errno.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_child_exit as *const () as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART | libc::SA_NOCLDSTOP;
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(libc::SIGCHLD, &action, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(SignalPipe { read, _write: write })
    }

    fn drain(&self) {
        let mut buf = [0u8; 256];
        // SAFETY: reading into a buffer of the length passed; non-blocking.
        while unsafe { libc::read(self.read.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len()) } > 0 {}
    }
}

extern "C" fn on_child_exit(_signal: libc::c_int) {
    let saved = errno();
    let fd = SIGNAL_WRITE.load(Ordering::SeqCst);
    if fd >= 0 {
        let byte = 1u8;
        // SAFETY: write(2) of one byte from a valid buffer.
        unsafe {
            libc::write(fd, &byte as *const u8 as *const libc::c_void, 1);
        }
    }
    set_errno(saved);
}

#[cfg(target_os = "macos")]
fn errno_slot() -> *mut libc::c_int {
    // SAFETY: returns this thread's errno location.
    unsafe { libc::__error() }
}

#[cfg(not(target_os = "macos"))]
fn errno_slot() -> *mut libc::c_int {
    // SAFETY: returns this thread's errno location.
    unsafe { libc::__errno_location() }
}

fn errno() -> libc::c_int {
    // SAFETY: errno_slot points at this thread's errno.
    unsafe { *errno_slot() }
}

fn set_errno(value: libc::c_int) {
    // SAFETY: as above.
    unsafe { *errno_slot() = value }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_belongs_to_the_nearest_repository_above_it() {
        let base = tempfile::tempdir().unwrap();
        let repo = base.path().join("repo");
        let deep = repo.join("src").join("deep");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::create_dir(repo.join(".git")).unwrap();
        assert_eq!(repo_of(deep.to_str().unwrap()), repo);
        let worktree = base.path().join("wt");
        std::fs::create_dir(&worktree).unwrap();
        std::fs::write(worktree.join(".git"), "gitdir: elsewhere\n").unwrap();
        assert_eq!(repo_of(worktree.to_str().unwrap()), worktree, "a worktree's .git file counts");
        let lone = base.path().join("lone");
        std::fs::create_dir(&lone).unwrap();
        let found = repo_of(lone.to_str().unwrap());
        assert!(found == lone || found.join(".git").exists());
    }

    #[test]
    fn a_lock_is_held_by_one_resident_at_a_time() {
        let base = tempfile::tempdir().unwrap();
        let path = base.path().join("b.lock");
        let name = path.to_str().unwrap();
        let first = take_lock(name).unwrap();
        assert!(take_lock(name).is_err());
        drop(first);
        assert!(take_lock(name).is_ok());
    }

    #[test]
    fn a_closed_peer_reads_as_gone_and_a_quiet_one_does_not() {
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        assert!(!client_gone(a.as_raw_fd()));
        drop(b);
        assert!(client_gone(a.as_raw_fd()));
    }
}

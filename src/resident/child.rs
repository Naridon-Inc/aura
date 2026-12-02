//! A forked child of the resident becoming the client's command.
//!
//! The child starts as a copy of the resident and turns itself into what the
//! client would have been: the client's stdin, stdout and stderr, its working
//! directory, environment and umask. Then it runs the same `run_cli` the
//! client would have run, ends the way `main` would have ended, and only then
//! tells the resident what it learned on the way.

use std::ffi::OsString;
use std::io::Write;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};

use super::report::{self, Report};
use super::zones::{self, ZoneRequest};
use super::{wire, CHILD_ENV};

/// What the resident hands a child for one command.
pub(super) struct Assignment {
    pub request: wire::Request,
    /// stdin, stdout, stderr and the working directory, as the client sent them.
    pub fds: Vec<OwnedFd>,
    /// The write end of this child's report pipe.
    pub report_fd: RawFd,
}

/// Set once the child has released its client and sent what it learned, so
/// the exit hook does not do it again.
static FINISHED: AtomicBool = AtomicBool::new(false);

/// Become the command and run it. Never returns.
pub(super) fn run(assignment: Assignment) -> ! {
    let Assignment { request, fds, report_fd } = assignment;
    // SAFETY: this process is a fresh single-threaded fork; nothing else can
    // observe the descriptors, signal state or environment changed here.
    unsafe {
        libc::setpgid(0, 0);
        libc::signal(libc::SIGCHLD, libc::SIG_DFL);
    }
    let raw: Vec<RawFd> = fds.iter().map(|fd| fd.as_raw_fd()).collect();
    let took_stdio = (0..3).all(|i| {
        // SAFETY: duplicating descriptors this process holds onto 0, 1 and 2.
        unsafe { libc::dup2(raw[i], i as RawFd) >= 0 }
    });
    // SAFETY: an open directory descriptor the client sent.
    let moved = took_stdio && unsafe { libc::fchdir(raw[3]) } == 0;
    report::open(report_fd);
    if !moved {
        let _ = report::send_now(&Report::NotRun);
        std::process::exit(0);
    }
    drop(fds);
    // SAFETY: as above, nothing else is running in this process.
    unsafe {
        libc::umask(request.umask as libc::mode_t);
    }
    take_environment(&request.env);
    close_everything_but(&[0, 1, 2, report_fd]);
    // SAFETY: registering a plain extern "C" function.
    unsafe {
        libc::atexit(on_exit);
    }

    let args: Vec<OsString> = request.argv.into_iter().map(OsString::from).collect();
    let code = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| crate::run_cli(args))) {
        Ok(Ok(())) => 0,
        // What `main` returning this error prints, and the code it ends with.
        Ok(Err(e)) => {
            eprintln!("Error: {e:?}");
            1
        }
        // The panic message has already been printed by the panic hook; 101 is
        // what a panicking `main` exits with.
        Err(_) => 101,
    };
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    FINISHED.store(true, Ordering::SeqCst);
    release_stdio();
    let _ = report::send_now(&Report::Done { code });
    report::flush_and_close();
    std::process::exit(code)
}

/// Fetch one zone answer in the background and report it. Never returns.
///
/// Nobody waits on this child: its standard streams are the resident's own
/// /dev/null and its answer goes only to the resident.
pub(super) fn refresh(request: ZoneRequest, report_fd: RawFd) -> ! {
    // SAFETY: as in `run`.
    unsafe {
        libc::setpgid(0, 0);
        libc::signal(libc::SIGCHLD, libc::SIG_DFL);
    }
    close_everything_but(&[0, 1, 2, report_fd]);
    report::open(report_fd);
    let answer = zones::fetch(&request);
    let _ = report::send_now(&Report::ZoneLearned { request, answer });
    report::flush_and_close();
    std::process::exit(0)
}

/// Run a repository's queued checks in the background. Never returns.
///
/// Like a refresh, nobody waits on this child. It runs in its own process
/// group, and the tests it starts run in groups of their own under limits
/// it enforces (see `crate::checks::exec`).
pub(super) fn checks(repo: std::path::PathBuf) -> ! {
    // SAFETY: as in `run`.
    unsafe {
        libc::setpgid(0, 0);
        libc::signal(libc::SIGCHLD, libc::SIG_DFL);
    }
    close_everything_but(&[0, 1, 2]);
    // SAFETY: single-threaded until the drain starts its own threads.
    unsafe { std::env::set_var(CHILD_ENV, "1") };
    let _ = std::panic::catch_unwind(|| crate::checks::runner::drain(&repo));
    std::process::exit(0)
}

/// A command that ends with `std::process::exit` of its own (the edit gate's
/// "block" does) never comes back to [`run`]. Its output has been flushed by
/// the time this runs; let go of the client's descriptors so nobody waits on
/// them, and still send what was learned. The resident reports the exit code
/// it reaps.
extern "C" fn on_exit() {
    if FINISHED.swap(true, Ordering::SeqCst) {
        return;
    }
    release_stdio();
    report::flush_and_close();
}

/// Point 0, 1 and 2 at /dev/null, so the client's pipes see their end as soon
/// as the client itself exits.
fn release_stdio() {
    // SAFETY: a constant path; the descriptor is closed right after use.
    unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if null >= 0 {
            for fd in 0..3 {
                libc::dup2(null, fd);
            }
            if null > 2 {
                libc::close(null);
            }
        }
    }
}

/// Replace this process's environment with the client's, plus the marker that
/// keeps an `aura` started from inside this command from coming back here.
fn take_environment(env: &[(String, String)]) {
    let current: Vec<OsString> = std::env::vars_os().map(|(k, _)| k).collect();
    for key in current {
        // SAFETY: single-threaded; nothing reads the environment concurrently.
        unsafe { std::env::remove_var(key) };
    }
    for (key, value) in env {
        if key.is_empty() || key.contains('=') || key.contains('\0') || value.contains('\0') {
            continue;
        }
        // SAFETY: as above.
        unsafe { std::env::set_var(key, value) };
    }
    // SAFETY: as above.
    unsafe { std::env::set_var(CHILD_ENV, "1") };
}

/// Close every descriptor the resident held — its socket, other clients'
/// connections and pipes — except `keep`.
fn close_everything_but(keep: &[RawFd]) {
    let open: Vec<RawFd> = match std::fs::read_dir("/dev/fd") {
        Ok(dir) => dir
            .flatten()
            .filter_map(|e| e.file_name().to_str().and_then(|n| n.parse().ok()))
            .collect(),
        Err(_) => (0..1024).collect(),
    };
    for fd in open {
        if !keep.contains(&fd) {
            // SAFETY: closing a descriptor number; a stale one fails harmlessly.
            unsafe {
                libc::close(fd);
            }
        }
    }
}

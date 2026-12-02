//! `<bin> --version`, with an end to it.
//!
//! `Command::output()` waits for as long as the CLI runs, and for as long as
//! anything that CLI started holds its output open. A `--version` that hung
//! was therefore never ended: on 2026-11-21 twelve `cursor-agent` probes,
//! each beside a git, lived for over three hours.
//!
//! A probe runs in a process group of its own, so ending it also ends what
//! it started.

use std::ffi::OsStr;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

/// How long a CLI may take to print its version. Inside
/// [`crate::version_cache::PROBE_DEADLINE`], so the list that asked still
/// hears the answer.
pub const TIME_LIMIT: Duration = Duration::from_secs(16);

/// How long output may stay open after the CLI itself has exited.
const AFTER_EXIT: Duration = Duration::from_secs(2);

/// The first line of `<bin> --version`, stdout preferred, stderr as fallback.
/// `None` when it can't start, says nothing, or doesn't finish in time.
///
/// Blocking: call it off any async worker.
pub fn first_line(bin: impl AsRef<OsStr>) -> Option<String> {
    first_line_within(bin.as_ref(), TIME_LIMIT)
}

fn first_line_within(bin: &OsStr, limit: Duration) -> Option<String> {
    let mut cmd = Command::new(bin);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);

    let mut child = cmd.spawn().ok()?;
    let stdout = read_aside(child.stdout.take());
    let stderr = read_aside(child.stderr.take());

    let deadline = Instant::now() + limit;
    let mut pause = Duration::from_millis(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) => {}
        }
        if Instant::now() >= deadline {
            end_group(&mut child);
            // Waiting keeps this probe "in flight" until the process is
            // really gone, so nothing starts another beside it.
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(100));
    }

    let until = Instant::now() + AFTER_EXIT;
    let left = || until.saturating_duration_since(Instant::now());
    let mut out = stdout.recv_timeout(left()).ok();
    let mut err = stderr.recv_timeout(left()).ok();
    if out.is_none() || err.is_none() {
        // Something it started still holds the pipe. Ending the group closes
        // it, and what the CLI printed can then be read.
        end_group(&mut child);
        let grace = Duration::from_millis(500);
        out = out.or_else(|| stdout.recv_timeout(grace).ok());
        err = err.or_else(|| stderr.recv_timeout(grace).ok());
    }

    pick_line(&out.unwrap_or_default(), &err.unwrap_or_default())
}

fn pick_line(stdout: &[u8], stderr: &[u8]) -> Option<String> {
    let stdout = String::from_utf8_lossy(stdout);
    let stderr = String::from_utf8_lossy(stderr);
    let text = if stdout.trim().is_empty() { stderr } else { stdout };
    let line = text.trim().lines().next()?.trim();
    (!line.is_empty()).then(|| line.to_string())
}

fn read_aside<R: Read + Send + 'static>(pipe: Option<R>) -> Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        let _ = tx.send(buf);
    });
    rx
}

fn end_group(child: &mut Child) {
    #[cfg(unix)]
    if let Ok(pid) = i32::try_from(child.id()) {
        if pid > 1 {
            // SAFETY: kill(2) only sends a signal. The child was started as
            // the leader of its own group, so the negative pid names that
            // group and never the caller's.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    // Windows, and a child that left the group. No signal once it is reaped.
    let _ = child.kill();
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn fake(name: &str, body: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("aura-probe-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("agent");
        std::fs::write(&bin, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    #[test]
    fn it_reads_the_first_line_of_either_stream() {
        let out = fake("stdout", "echo 'agent 1.2.3'; echo more");
        assert_eq!(first_line(&out).as_deref(), Some("agent 1.2.3"));
        let err = fake("stderr", "echo 'agent 4.5' 1>&2");
        assert_eq!(first_line(&err).as_deref(), Some("agent 4.5"));
    }

    #[test]
    fn a_probe_past_its_limit_is_ended() {
        let bin = fake("hung", "sleep 30");
        let started = Instant::now();
        assert_eq!(first_line_within(bin.as_os_str(), Duration::from_millis(400)), None);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_child_left_holding_the_pipe_does_not_hold_the_answer() {
        let bin = fake("holder", "echo 'agent 9.9'\nsleep 30 &\nexit 0");
        let started = Instant::now();
        assert_eq!(first_line(&bin).as_deref(), Some("agent 9.9"));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_missing_binary_has_no_version() {
        assert_eq!(first_line("/nonexistent/aura-test-agent"), None);
    }
}

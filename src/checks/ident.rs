//! Which process a pid written down earlier is, before anything signals it.
//!
//! Once a process is gone and reaped its pid goes back in the pool, so a pid
//! read back from a file may by then belong to someone else's process: a
//! terminal's shell, say, which also leads a process group of its own. A
//! process's start time never changes, and two processes that hold one pid
//! one after the other can't share a start time, so pid + start time + owner
//! names a single process for good. Anything in `checks` that signals a
//! process it recorded earlier first checks that it is still that one, and
//! leaves it alone when that can't be shown.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proc {
    pub pid: i32,
    /// When it started, as the system counts it: microseconds since the
    /// epoch on macOS, clock ticks since boot on Linux.
    pub started: u64,
    pub uid: u32,
}

/// What the system says about a pid right now.
struct Seen {
    id: Proc,
    group: i32,
    /// Ended, but not yet reaped by its parent.
    zombie: bool,
}

/// The process holding `pid` now, if there is one.
pub fn of(pid: i32) -> Option<Proc> {
    look(pid).map(|s| s.id)
}

/// This process.
pub fn me() -> Option<Proc> {
    of(std::process::id() as i32)
}

/// `id` is still running: the same process, not one that took its pid.
pub fn alive(id: &Proc) -> bool {
    look(id.pid).is_some_and(|s| s.id == *id && !s.zombie)
}

/// `id` is still the same process and still leads its own process group,
/// so signalling the group `-id.pid` reaches only what it started. True for
/// a leader that has ended but isn't reaped yet: until it is, its pid, and so
/// the group's id, can't go to anyone else.
pub fn leads_group(id: &Proc) -> bool {
    look(id.pid).is_some_and(|s| s.id == *id && s.group == id.pid)
}

#[cfg(target_os = "macos")]
fn look(pid: i32) -> Option<Seen> {
    if pid <= 0 {
        return None;
    }
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: a zeroed proc_bsdinfo is a valid buffer of `size` bytes.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    // SAFETY: the buffer and its size match; the call only writes into it.
    let n = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&mut info as *mut libc::proc_bsdinfo).cast(), size) };
    if n != size || info.pbi_pid != pid as u32 {
        return None;
    }
    Some(Seen {
        id: Proc { pid, started: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec, uid: info.pbi_uid },
        group: info.pbi_pgid as i32,
        zombie: info.pbi_status == libc::SZOMB,
    })
}

#[cfg(target_os = "linux")]
fn look(pid: i32) -> Option<Seen> {
    use std::os::unix::fs::MetadataExt;
    if pid <= 0 {
        return None;
    }
    let dir = std::path::PathBuf::from(format!("/proc/{pid}"));
    let stat = std::fs::read_to_string(dir.join("stat")).ok()?;
    let uid = std::fs::metadata(&dir).ok()?.uid();
    // The name in brackets may hold spaces and brackets; fields follow the last `)`.
    let rest = &stat[stat.rfind(')')? + 1..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    // f[0] is field 3 (state), f[2] field 5 (pgrp), f[19] field 22 (starttime).
    Some(Seen {
        id: Proc { pid, started: f.get(19)?.parse().ok()?, uid },
        group: f.get(2)?.parse().ok()?,
        zombie: f.first() == Some(&"Z"),
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn look(_pid: i32) -> Option<Seen> {
    // Nothing to tell processes apart by: nothing recorded is ever signalled.
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    fn sleeper(own_group: bool) -> std::process::Child {
        let mut cmd = Command::new("sleep");
        cmd.arg("30").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        if own_group {
            cmd.process_group(0);
        }
        cmd.spawn().unwrap()
    }

    #[test]
    fn a_process_is_known_by_its_pid_and_start_time_together() {
        let me = me().expect("this process can be looked up");
        assert_eq!(me.pid, std::process::id() as i32);
        assert!(me.started > 0);
        // SAFETY: getuid has no preconditions.
        assert_eq!(me.uid, unsafe { libc::getuid() });
        assert!(alive(&me));
        assert!(!alive(&Proc { started: me.started + 1, ..me }), "another start time is another process");
        assert!(!alive(&Proc { uid: me.uid + 1, ..me }), "and so is another owner");
    }

    #[test]
    fn a_killed_process_stops_being_alive_and_a_reaped_one_names_nothing() {
        let mut child = sleeper(true);
        let id = of(child.id() as i32).unwrap();
        assert!(alive(&id) && leads_group(&id));
        assert!(!leads_group(&Proc { started: id.started + 1, ..id }));

        // SAFETY: signalling our own child.
        unsafe { libc::kill(id.pid, libc::SIGKILL) };
        // Ended but not reaped yet: no longer alive.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while alive(&id) && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!alive(&id));
        child.wait().unwrap();
        assert!(!alive(&id) && !leads_group(&id), "a reaped pid names nothing");
    }

    #[test]
    fn a_process_in_someone_elses_group_does_not_lead_one() {
        let mut child = sleeper(false);
        let id = of(child.id() as i32).unwrap();
        assert!(alive(&id));
        assert!(!leads_group(&id), "it joined this test's group rather than starting its own");
        let _ = child.kill();
        let _ = child.wait();
    }
}

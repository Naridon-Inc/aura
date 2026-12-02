//! The libproc and sysctl calls the governor makes, wrapped so nothing else in
//! the module handles a raw pointer.
//!
//! What `PRIO_DARWIN_BG` does was measured on this macOS (27.2, M4 Max) before
//! any of this was written, with test programs rather than taken from headers:
//!
//! - Processor: a background process ran 0% of its user time on performance
//!   cores (a normal one ran 88% there), its threads sat at priority 4
//!   (`MAXPRI_THROTTLE`), and it did 2.8× less work in the same 3 s.
//! - Disk: its I/O policy reads `IOPOL_UTILITY` (throttle tier 2), so its reads
//!   and writes queue behind the foreground's.
//! - Network: its sockets, the ones it already had and any it opens, are
//!   marked `SO_TRAFFIC_MGT_BACKGROUND`, and lose the mark when it is cleared.
//! - Inheritance: a child forked or exec'd while the flag is set starts with
//!   it. Setting it on a parent does NOT reach children that already exist,
//!   and clearing it on a parent does not clear them — so the governor sets
//!   and clears every process in a tree itself, and records each one.
//! - Readback: `getpriority(PRIO_DARWIN_PROCESS, pid)` returns 0 whether or
//!   not the flag is set. The thread priorities are the only honest readback
//!   ([`max_thread_priority`]); the governor keeps its own record instead.
//! - Nothing is stopped: the process keeps running, only slower, and a
//!   process this user does not own answers `EPERM`.

use std::collections::HashSet;
use std::ffi::{c_int, c_void};
use std::io;

/// A process as the kernel knows it: a pid and the moment it started. A pid
/// alone is not an identity — the kernel hands a freed one to the next
/// process — so everything the governor records carries both, and nothing is
/// set back on a pid whose start time no longer matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProcId {
    pub pid: i32,
    pub started_us: u64,
}

/// Who a process is, and whether this user owns it. `None` once it is gone.
pub fn identity(pid: i32) -> Option<(ProcId, bool)> {
    if pid <= 1 {
        return None;
    }
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as c_int;
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut _ as *mut c_void,
            size,
        )
    };
    if n != size {
        return None;
    }
    let id = ProcId {
        pid,
        started_us: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
    };
    let ours = info.pbi_uid == unsafe { libc::getuid() };
    Some((id, ours))
}

/// Whether `id` is still the same process it was when it was recorded.
pub fn still(id: ProcId) -> bool {
    identity(id.pid).is_some_and(|(now, _)| now == id)
}

/// Put a process in the background, or bring it back. Clearing only removes
/// the flag the governor set; a process that put itself in the background
/// stays there.
pub fn set_background(pid: i32, on: bool) -> io::Result<()> {
    let prio = if on { libc::PRIO_DARWIN_BG } else { 0 };
    let rc = unsafe { libc::setpriority(libc::PRIO_DARWIN_PROCESS, pid as libc::id_t, prio) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The direct children of `pid`.
pub fn children(pid: i32) -> Vec<i32> {
    let mut cap = 64usize;
    loop {
        let mut buf = vec![0i32; cap];
        let bytes = (cap * std::mem::size_of::<i32>()) as c_int;
        // Returns a count of pids, not bytes.
        let n = unsafe { libc::proc_listchildpids(pid, buf.as_mut_ptr() as *mut c_void, bytes) };
        if n <= 0 {
            return Vec::new();
        }
        let n = n as usize;
        if n < cap || cap >= 16_384 {
            buf.truncate(n.min(cap));
            buf.retain(|p| *p > 1);
            return buf;
        }
        cap *= 4;
    }
}

/// `root` and every process below it, parents before children. Bounded, and
/// safe against a pid that turns up twice in a table that changes as it is
/// read.
pub fn tree(root: i32) -> Vec<i32> {
    let mut out = vec![root];
    let mut seen: HashSet<i32> = HashSet::from([root]);
    let mut i = 0;
    while i < out.len() && out.len() < 4096 {
        for child in children(out[i]) {
            if seen.insert(child) {
                out.push(child);
            }
        }
        i += 1;
    }
    out
}

/// The kernel's short name for a process (its executable's file name, cut to
/// 16 bytes). Empty once it is gone.
pub fn name(pid: i32) -> String {
    let mut buf = [0u8; 64];
    let n = unsafe { libc::proc_name(pid, buf.as_mut_ptr() as *mut c_void, buf.len() as u32) };
    if n <= 0 {
        return String::new();
    }
    String::from_utf8_lossy(&buf[..n as usize]).into_owned()
}

/// The full path of a process's executable. Empty once it is gone, or when it
/// belongs to someone this user may not ask about.
pub fn path(pid: i32) -> String {
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr() as *mut c_void, buf.len() as u32) };
    if n <= 0 {
        return String::new();
    }
    String::from_utf8_lossy(&buf[..n as usize]).into_owned()
}

/// A process's arguments as it was started: `argv[0]`, `argv[1]`, … Read for
/// interpreters only (`node cli.js`), where the executable's name says
/// nothing about which program is running. Empty when it cannot be read.
pub fn argv(pid: i32) -> Vec<String> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: libc::size_t = 256 * 1024;
    let mut buf = vec![0u8; size];
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            buf.as_mut_ptr() as *mut c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size < 4 {
        return Vec::new();
    }
    buf.truncate(size);
    parse_procargs(&buf)
}

/// Unpack a `KERN_PROCARGS2` buffer: an `argc`, the executable path, padding,
/// then `argc` NUL-terminated arguments.
pub fn parse_procargs(buf: &[u8]) -> Vec<String> {
    if buf.len() < 4 {
        return Vec::new();
    }
    let argc = i32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]).max(0) as usize;
    let mut rest = &buf[4..];
    // The executable path, then the NULs that pad it.
    let Some(end) = rest.iter().position(|b| *b == 0) else {
        return Vec::new();
    };
    rest = &rest[end..];
    let start = rest.iter().position(|b| *b != 0).unwrap_or(rest.len());
    rest = &rest[start..];
    rest.split(|b| *b == 0)
        .take(argc.min(64))
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

/// Every pid on the machine.
pub fn all_pids() -> Vec<i32> {
    let mut cap = 2048usize;
    loop {
        let mut buf = vec![0i32; cap];
        let bytes = (cap * std::mem::size_of::<i32>()) as c_int;
        let n = unsafe { libc::proc_listallpids(buf.as_mut_ptr() as *mut c_void, bytes) };
        if n <= 0 {
            return Vec::new();
        }
        let n = n as usize;
        if n < cap || cap >= 65_536 {
            buf.truncate(n.min(cap));
            buf.retain(|p| *p > 0);
            return buf;
        }
        cap *= 2;
    }
}

/// What a process is charged for memory and how much processor time it has
/// had. `None` for a process this user may not ask about.
pub struct Usage {
    /// `phys_footprint`: the figure Activity Monitor's Memory column and the
    /// kernel's out-of-memory killer both use. It counts compressed and
    /// swapped pages the process owns, which resident size leaves out — and
    /// on a Mac deep in swap, that is most of it.
    pub footprint_bytes: u64,
    /// User plus system time, in nanoseconds.
    pub cpu_ns: u64,
}

pub fn usage(pid: i32) -> Option<Usage> {
    let mut info: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::proc_pid_rusage(
            pid,
            libc::RUSAGE_INFO_V4,
            &mut info as *mut _ as *mut libc::rusage_info_t,
        )
    };
    if rc != 0 {
        return None;
    }
    // On Apple silicon these times are in Mach ticks, not nanoseconds.
    let ticks = info.ri_user_time + info.ri_system_time;
    Some(Usage {
        footprint_bytes: info.ri_phys_footprint,
        cpu_ns: ticks_to_ns(ticks),
    })
}

/// `mach_timebase_info_data_t`, declared here: `libc`'s copy is deprecated.
#[repr(C)]
struct Timebase {
    numer: u32,
    denom: u32,
}

extern "C" {
    fn mach_timebase_info(info: *mut Timebase) -> libc::c_int;
}

fn ticks_to_ns(ticks: u64) -> u64 {
    static TIMEBASE: std::sync::OnceLock<(u32, u32)> = std::sync::OnceLock::new();
    let (numer, denom) = *TIMEBASE.get_or_init(|| {
        let mut tb = Timebase { numer: 0, denom: 0 };
        let rc = unsafe { mach_timebase_info(&mut tb) };
        if rc != 0 || tb.denom == 0 {
            (1, 1)
        } else {
            (tb.numer, tb.denom)
        }
    });
    ((ticks as u128 * numer as u128) / denom as u128) as u64
}

/// An integer sysctl, by name.
pub fn sysctl_int(name: &str) -> Option<i64> {
    let cname = std::ffi::CString::new(name).ok()?;
    let mut value: i64 = 0;
    let mut size: libc::size_t = std::mem::size_of::<i64>();
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            &mut value as *mut _ as *mut c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    // A 4-byte sysctl fills the low half; read it as the int it is.
    Some(if size == 4 { value as i32 as i64 } else { value })
}

/// The highest priority any thread of `pid` may run at: 4 while the process
/// is in the background, 63 for an ordinary one. The only readback there is —
/// `getpriority` answers 0 either way.
#[cfg(test)]
pub fn max_thread_priority(pid: i32) -> Option<i32> {
    const PROC_PIDLISTTHREADS: c_int = 6;
    let mut handles = vec![0u64; 256];
    let bytes = (handles.len() * std::mem::size_of::<u64>()) as c_int;
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            PROC_PIDLISTTHREADS,
            0,
            handles.as_mut_ptr() as *mut c_void,
            bytes,
        )
    };
    if n <= 0 {
        return None;
    }
    handles.truncate(n as usize / std::mem::size_of::<u64>());
    let mut best: Option<i32> = None;
    for handle in handles {
        let mut info: libc::proc_threadinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_threadinfo>() as c_int;
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTHREADINFO,
                handle,
                &mut info as *mut _ as *mut c_void,
                size,
            )
        };
        if got == size {
            best = Some(best.map_or(info.pth_maxpriority, |b| b.max(info.pth_maxpriority)));
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command};
    use std::time::{Duration, Instant};

    /// A shell that starts two sleepers and waits on them: a three-process
    /// tree this test owns outright.
    fn spawn_tree() -> Child {
        Command::new("/bin/sh")
            .args(["-c", "sleep 60 & sleep 60 & wait"])
            .spawn()
            .expect("spawn sh")
    }

    fn wait_for_children(pid: i32, n: usize) -> Vec<i32> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let kids = children(pid);
            if kids.len() >= n || Instant::now() > deadline {
                return kids;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn reap(mut child: Child, pids: &[i32]) {
        for pid in pids {
            unsafe { libc::kill(*pid, libc::SIGKILL) };
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn a_tree_is_found_and_slowed_process_by_process() {
        let child = spawn_tree();
        let root = child.id() as i32;
        let kids = wait_for_children(root, 2);
        assert_eq!(kids.len(), 2, "both sleepers are children of the shell");
        let all = tree(root);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0], root, "parents come first");

        for pid in &all {
            assert_eq!(max_thread_priority(*pid), Some(63), "starts at full speed");
            set_background(*pid, true).expect("our own process");
        }
        for pid in &all {
            assert_eq!(max_thread_priority(*pid), Some(4), "pid {pid} is slowed");
        }
        for pid in &all {
            set_background(*pid, false).expect("our own process");
        }
        for pid in &all {
            assert_eq!(max_thread_priority(*pid), Some(63), "pid {pid} is back");
        }
        reap(child, &kids);
    }

    #[test]
    fn slowing_a_parent_leaves_its_existing_children_alone() {
        // Why the governor walks the tree instead of setting the root.
        let child = spawn_tree();
        let root = child.id() as i32;
        let kids = wait_for_children(root, 2);
        set_background(root, true).unwrap();
        assert_eq!(max_thread_priority(root), Some(4));
        for pid in &kids {
            assert_eq!(max_thread_priority(*pid), Some(63));
        }
        set_background(root, false).unwrap();
        reap(child, &kids);
    }

    /// The highest thread priority `pid` settles at within two seconds.
    fn settled_priority(pid: i32, want: i32) -> Option<i32> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let now = max_thread_priority(pid);
            if now == Some(want) || Instant::now() > deadline {
                return now;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_child_started_while_slowed_is_slowed_without_being_asked() {
        // The shell is slowed before it forks, so its sleeper inherits it.
        // The kernel applies the inherited flag a moment after the fork: a
        // child read the instant it appears can still show full speed (seen
        // for up to ~20 ms on a busy Mac), so this waits for it to settle.
        let mut child = Command::new("/bin/sh")
            .args(["-c", "read _; sleep 60 & wait"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let root = child.id() as i32;
        set_background(root, true).unwrap();
        use std::io::Write;
        child.stdin.as_mut().unwrap().write_all(b"go\n").unwrap();
        let kids = wait_for_children(root, 1);
        assert_eq!(kids.len(), 1);
        assert_eq!(settled_priority(kids[0], 4), Some(4));
        set_background(kids[0], false).unwrap();
        set_background(root, false).unwrap();
        reap(child, &kids);
    }

    #[test]
    fn identity_sees_the_start_time_and_the_owner() {
        let child = spawn_tree();
        let root = child.id() as i32;
        let kids = wait_for_children(root, 2);
        let (id, ours) = identity(root).expect("alive");
        assert!(ours);
        assert!(still(id));
        assert!(!still(ProcId { pid: root, started_us: id.started_us + 1 }));
        reap(child, &kids);
        assert!(!still(id), "gone once reaped");
    }

    #[test]
    fn procargs_are_unpacked() {
        let mut buf = 3i32.to_ne_bytes().to_vec();
        buf.extend_from_slice(b"/usr/local/bin/node\0\0\0\0");
        buf.extend_from_slice(b"node\0/opt/claude-code/cli.js\0--resume\0PATH=/bin\0");
        assert_eq!(
            parse_procargs(&buf),
            vec!["node", "/opt/claude-code/cli.js", "--resume"]
        );
        assert!(parse_procargs(&[1, 0]).is_empty());
    }

    #[test]
    fn our_own_usage_reads() {
        let me = std::process::id() as i32;
        let u = usage(me).expect("own usage");
        assert!(u.footprint_bytes > 0);
        assert!(path(me).len() > 1);
        assert!(!name(me).is_empty());
        assert!(all_pids().contains(&me));
    }
}

//! Handing freed memory back to the operating system.
//!
//! A long-lived process that does one large piece of work and frees it can
//! keep the pages anyway: the system allocator holds freed memory for reuse,
//! so the process's footprint stays near its high-water mark for as long as
//! it lives. `aura mcp` is that process. It lives for a whole agent session,
//! and some of its tools (pushing the function bodies of every file a session
//! touched, reading the semantic graph) briefly need tens to hundreds of
//! megabytes. One such call was enough to leave a server holding over half a
//! gigabyte all day while doing nothing.
//!
//! On macOS the allocator keeps freed large blocks in a cache with no useful
//! limit, and asking it to let go (`malloc_zone_pressure_relief`) released
//! nothing at all when measured on macOS 27.2. What does work is the
//! allocator's space-efficient mode, which it reads from the environment once,
//! when the process starts. So [`start_lean`] restarts `aura mcp` once, as the
//! same process (exec keeps the pid and the stdin and stdout the agent talks
//! to), with that mode on. Measured on this repository after a fixed round of
//! tool calls: a footprint of 57-77 MB before, 4-5 MB after, at the same speed.
//! The setting is not in Apple's malloc(3) page; if a later macOS ignores it,
//! the server simply runs as it did before.
//!
//! On Linux, glibc's `malloc_trim` does return freed memory, and [`give_back`]
//! calls it between tool calls.

use std::ffi::OsString;

/// The allocator setting [`start_lean`] turns on.
#[cfg(target_os = "macos")]
const SPACE_EFFICIENT: &str = "MallocSpaceEfficient";

/// For `aura mcp` on macOS, restart this process once with the allocator's
/// space-efficient mode on. Returns at once for any other command, when the
/// mode is already on (this is the restarted process, or the caller set it),
/// and when the restart cannot happen; the server then runs as it always has.
pub fn start_lean(args: &[OsString]) {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::process::CommandExt;
        if args.get(1).map(|a| a.as_os_str()) != Some(std::ffi::OsStr::new("mcp")) {
            return;
        }
        if std::env::var_os(SPACE_EFFICIENT).is_some() {
            return;
        }
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let mut cmd = std::process::Command::new(exe);
        if let Some(name) = args.first() {
            cmd.arg0(name);
        }
        // `exec` only returns when it failed.
        let _ = cmd.args(&args[1..]).env(SPACE_EFFICIENT, "1").exec();
    }
    #[cfg(not(target_os = "macos"))]
    let _ = args;
}

/// Return free allocator memory to the operating system, where the platform
/// can be asked to (glibc). Called between requests, never inside one, so it
/// only ever lowers the footprint of memory nothing is using.
pub fn give_back() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: glibc's `malloc_trim` releases free memory at the top of the
        // heap and in free arenas; it never touches memory in use.
        unsafe {
            libc::malloc_trim(0);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn giving_memory_back_leaves_live_allocations_intact() {
        let kept: Vec<Vec<u8>> = (0..64).map(|i| vec![i as u8; 64 * 1024]).collect();
        {
            let freed: Vec<Vec<u8>> = (0..256).map(|_| vec![7u8; 64 * 1024]).collect();
            drop(freed);
        }
        super::give_back();
        for (i, block) in kept.iter().enumerate() {
            assert!(block.iter().all(|b| *b == i as u8), "a live block changed");
        }
    }

    #[test]
    fn only_the_mcp_server_is_restarted() {
        // Any other command returns straight away and carries on; were it
        // restarted, this test process would be replaced and never finish.
        super::start_lean(&["aura".into(), "live".into(), "check".into()]);
        super::start_lean(&["aura".into()]);
        super::start_lean(&[]);
    }
}

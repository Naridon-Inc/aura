//! Keeps the Mac responsive while agents run in Aura's terminals.
//!
//! When the Mac is strained — memory pressure at warning or critical, or the
//! processor saturated for half a minute — the agents Aura started in
//! workspaces the person is not looking at go into the background with
//! `PRIO_DARWIN_BG`: efficiency cores only, disk and network behind everyone
//! else (see `procs` for what that does, as measured). They keep running.
//! Nothing is stopped, frozen or killed, and nothing Aura did not start is
//! touched.
//!
//! Everything is put back when the Mac has been calm for a minute, the moment
//! the person opens that workspace, when they choose "Run at full speed", and
//! when Aura quits — daemon-hosted terminals outlive the app, and must not
//! outlive it slowed.

mod footprint;
mod policy;
mod pressure;
#[cfg(target_os = "macos")]
mod procs;
#[cfg(target_os = "macos")]
mod sessions;

pub use footprint::AppFootprint;
pub use pressure::{Cause, MemoryPressure};

use serde::Serialize;
use std::sync::{Condvar, Mutex, OnceLock};

/// How a terminal's processes are governed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// An agent terminal: the agent and everything it runs.
    Whole,
    /// A plain terminal: only agents started at its prompt.
    AgentsInside,
}

/// One terminal Aura holds, as its registry reports it.
#[derive(Debug, Clone)]
pub struct SessionRoot {
    pub id: String,
    /// The agent id ("claude") for an agent terminal.
    pub agent: Option<String>,
    /// The workspace it belongs to, or the folder it opened in.
    pub place: String,
    pub place_is_cwd: bool,
    /// The child's pid; `None` until known (daemon-hosted terminals).
    pub pid: Option<u32>,
    pub in_daemon: bool,
    pub scope: Scope,
}

/// What the footer shows.
#[derive(Debug, Clone, Serialize, Default)]
pub struct GovernorStatus {
    /// False where Aura cannot slow anything (not a Mac).
    pub available: bool,
    pub memory: MemoryPressure,
    /// Why agents are being slowed; `None` while the Mac is calm.
    pub cause: Option<Cause>,
    pub slowed: Vec<SlowedAgent>,
    /// The person asked for every agent at full speed.
    pub all_full_speed: bool,
    /// The biggest apps on the Mac, while memory is critical.
    pub biggest: Vec<AppFootprint>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SlowedAgent {
    pub key: String,
    pub name: String,
    /// The workspace's folder name.
    pub place: String,
}

#[cfg(target_os = "macos")]
struct Slowed {
    name: String,
    place: String,
    place_is_cwd: bool,
    procs: std::collections::HashSet<procs::ProcId>,
}

#[derive(Default)]
struct State {
    focus: policy::Focus,
    overrides: policy::Overrides,
    strain: pressure::Strain,
    cause: Option<Cause>,
    #[cfg(target_os = "macos")]
    slowed: std::collections::HashMap<String, Slowed>,
}

struct Governor {
    state: Mutex<State>,
    /// Rung when focus or a choice changes, so the loop looks again at once.
    nudge: Condvar,
}

fn governor() -> &'static Governor {
    static G: OnceLock<Governor> = OnceLock::new();
    G.get_or_init(|| Governor {
        state: Mutex::new(State::default()),
        nudge: Condvar::new(),
    })
}

/// How often the loop looks while any terminal is open…
#[cfg(target_os = "macos")]
const TICK: std::time::Duration = std::time::Duration::from_secs(5);
/// …and while none is, when there is nothing to slow but the strain clock
/// still has to run.
#[cfg(target_os = "macos")]
const IDLE_TICK: std::time::Duration = std::time::Duration::from_secs(30);

/// Start the loop. Once, from setup.
pub fn install(app: &tauri::AppHandle) {
    #[cfg(target_os = "macos")]
    {
        let app = app.clone();
        let spawned = std::thread::Builder::new()
            .name("aura-mac-governor".into())
            .spawn(move || run(app));
        if let Err(e) = spawned {
            tracing::warn!(target: "governor", "not started: {e}");
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = app;
}

#[cfg(target_os = "macos")]
fn run(app: tauri::AppHandle) {
    use std::collections::HashMap;
    use std::time::Instant;

    let mut cpu = pressure::CpuSampler::new();
    let efficiency = pressure::efficiency_cores();
    let mut seen = sessions::Seen::new();
    let mut cpu_seen: HashMap<procs::ProcId, u64> = HashMap::new();
    let mut last = Instant::now();
    let g = governor();
    loop {
        // The tree walk and the daemon ask happen outside the lock.
        let units = sessions::units(&app, &mut seen);
        let memory = pressure::memory_pressure();
        let busy = cpu.sample();
        let now = Instant::now();
        let elapsed = now.duration_since(last);
        last = now;

        let mut st = g.state.lock().unwrap_or_else(|p| p.into_inner());
        let slowed_cores = slowed_cpu(&st.slowed, &mut cpu_seen, elapsed);
        let reading = pressure::Reading {
            memory,
            busy,
            slowed_cores,
        };
        st.cause = st.strain.update(&reading, now, efficiency);
        apply(&mut st, &units);
        let wait = if units.is_empty() && st.slowed.is_empty() {
            IDLE_TICK
        } else {
            TICK
        };
        drop(g.nudge.wait_timeout(st, wait));
    }
}

/// Cores' worth of processor the slowed agents used since the last look.
#[cfg(target_os = "macos")]
fn slowed_cpu(
    slowed: &std::collections::HashMap<String, Slowed>,
    seen: &mut std::collections::HashMap<procs::ProcId, u64>,
    elapsed: std::time::Duration,
) -> f32 {
    let mut used_ns: u64 = 0;
    let mut next = std::collections::HashMap::new();
    for id in slowed.values().flat_map(|s| s.procs.iter()) {
        let Some(u) = procs::usage(id.pid) else { continue };
        if let Some(before) = seen.get(id) {
            used_ns += u.cpu_ns.saturating_sub(*before);
        }
        next.insert(*id, u.cpu_ns);
    }
    *seen = next;
    let span = elapsed.as_nanos().max(1) as f32;
    used_ns as f32 / span
}

/// Slow what should be slow, put back what should not, and pick up any
/// process an agent started since the last look.
#[cfg(target_os = "macos")]
fn apply(st: &mut State, units: &[sessions::Unit]) {
    use std::collections::HashSet;

    let strained = st.cause.is_some();
    let live: HashSet<&str> = units.iter().map(|u| u.key.as_str()).collect();
    st.overrides.retain(&live);
    let want: HashSet<&str> = units
        .iter()
        .filter(|u| {
            policy::should_slow(
                strained,
                &st.focus,
                &st.overrides,
                &u.key,
                &u.place,
                u.place_is_cwd,
            )
        })
        .map(|u| u.key.as_str())
        .collect();

    let release: Vec<String> = st
        .slowed
        .keys()
        .filter(|k| !want.contains(k.as_str()))
        .cloned()
        .collect();
    for key in release {
        if let Some(s) = st.slowed.remove(&key) {
            restore(&s);
        }
    }

    let me = std::process::id() as i32;
    for unit in units.iter().filter(|u| want.contains(u.key.as_str())) {
        let entry = st.slowed.entry(unit.key.clone()).or_insert_with(|| Slowed {
            name: unit.name.clone(),
            place: unit.place.clone(),
            place_is_cwd: unit.place_is_cwd,
            procs: HashSet::new(),
        });
        entry.procs.retain(|id| procs::still(*id));
        for pid in unit.pids.iter().copied().filter(|p| *p != me) {
            let Some((id, ours)) = procs::identity(pid) else { continue };
            if !ours || entry.procs.contains(&id) {
                continue;
            }
            match procs::set_background(pid, true) {
                Ok(()) => {
                    entry.procs.insert(id);
                }
                Err(e) => tracing::debug!(target: "governor", pid, "not slowed: {e}"),
            }
        }
    }
}

/// Put back every process of one agent that is still the process it was, and
/// everything those processes started since the last look: a child forked
/// from a slowed process inherits the slowdown without ever being recorded,
/// and would otherwise stay slow after its agent came back.
#[cfg(target_os = "macos")]
fn restore(s: &Slowed) {
    let mut back = std::collections::HashSet::new();
    for id in &s.procs {
        if !procs::still(*id) {
            continue;
        }
        // The process first, so nothing it forks from here on inherits it.
        let _ = procs::set_background(id.pid, false);
        back.insert(id.pid);
        for pid in procs::tree(id.pid).into_iter().skip(1) {
            if !back.insert(pid) {
                continue;
            }
            if let Some((_, true)) = procs::identity(pid) {
                let _ = procs::set_background(pid, false);
            }
        }
    }
}

/// Put back the slowed agents `release` picks, at once rather than at the next
/// look: opening a workspace must bring its agents back before the person has
/// had time to notice they were slow.
fn release_where(st: &mut State, release: impl Fn(&State, &str) -> bool) {
    #[cfg(target_os = "macos")]
    {
        let keys: Vec<String> = st
            .slowed
            .keys()
            .filter(|k| release(st, k))
            .cloned()
            .collect();
        for key in keys {
            if let Some(s) = st.slowed.remove(&key) {
                restore(&s);
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (st, release);
}

/// A window says which workspace it shows.
#[tauri::command]
pub async fn governor_set_focus(window: tauri::Window, roots: Vec<String>) -> Result<(), String> {
    let g = governor();
    let mut st = g.state.lock().map_err(|e| e.to_string())?;
    st.focus.set(window.label(), roots);
    release_where(&mut st, |st, key| {
        #[cfg(target_os = "macos")]
        {
            st.slowed
                .get(key)
                .is_some_and(|s| st.focus.in_front(&s.place, s.place_is_cwd))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (st, key);
            false
        }
    });
    g.nudge.notify_all();
    Ok(())
}

/// "Run at full speed" for one agent (`key`) or all of them (`None`), or —
/// with `on: false` and no key — let Aura slow them again.
#[tauri::command]
pub async fn governor_full_speed(key: Option<String>, on: bool) -> Result<(), String> {
    let g = governor();
    let mut st = g.state.lock().map_err(|e| e.to_string())?;
    st.overrides.set(key.as_deref(), on);
    release_where(&mut st, |st, key| st.overrides.full_speed(key));
    g.nudge.notify_all();
    Ok(())
}

/// A window closed: what it showed is no longer in front.
pub fn forget_window(label: &str) {
    let g = governor();
    if let Ok(mut st) = g.state.lock() {
        st.focus.forget(label);
        g.nudge.notify_all();
    }
}

/// Put every slowed process back. From the quit path.
pub fn restore_all() {
    #[cfg(target_os = "macos")]
    if let Ok(mut st) = governor().state.lock() {
        for (_, s) in st.slowed.drain() {
            restore(&s);
        }
    }
}

/// What the footer shows. The memory level is read fresh; the biggest apps
/// are looked up only while memory is critical, at most every few seconds.
pub fn status() -> GovernorStatus {
    #[cfg(target_os = "macos")]
    {
        let memory = pressure::memory_pressure();
        let biggest = if memory == MemoryPressure::Critical {
            biggest_cached()
        } else {
            Vec::new()
        };
        let Ok(st) = governor().state.lock() else {
            return GovernorStatus::default();
        };
        let mut slowed: Vec<SlowedAgent> = st
            .slowed
            .iter()
            .filter(|(_, s)| !s.procs.is_empty())
            .map(|(key, s)| SlowedAgent {
                key: key.clone(),
                name: s.name.clone(),
                place: folder_name(&s.place),
            })
            .collect();
        slowed.sort_by(|a, b| a.place.cmp(&b.place).then_with(|| a.name.cmp(&b.name)));
        GovernorStatus {
            available: true,
            memory,
            cause: st.cause,
            slowed,
            all_full_speed: st.overrides.all(),
            biggest,
        }
    }
    #[cfg(not(target_os = "macos"))]
    GovernorStatus::default()
}

#[cfg(target_os = "macos")]
fn biggest_cached() -> Vec<AppFootprint> {
    use std::time::{Duration, Instant};
    static CACHE: Mutex<Option<(Instant, Vec<AppFootprint>)>> = Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((at, list)) = cache.as_ref() {
        if at.elapsed() < Duration::from_secs(5) {
            return list.clone();
        }
    }
    let list = footprint::scan(5);
    *cache = Some((Instant::now(), list.clone()));
    list
}

fn folder_name(path: &str) -> String {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
        .to_string()
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::process::Command;

    fn unit(key: &str, place: &str, pids: Vec<i32>) -> sessions::Unit {
        sessions::Unit {
            key: key.into(),
            name: "Claude Code".into(),
            place: place.into(),
            place_is_cwd: false,
            pids,
        }
    }

    fn strained_state(front: &str) -> State {
        let mut st = State::default();
        st.focus.set("main", vec![front.into()]);
        st.cause = Some(Cause::Memory);
        st
    }

    /// The whole decision, on a process tree this test owns: slowed behind,
    /// put back on focus, and put back when calm.
    #[test]
    fn background_agents_slow_and_come_back() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "sleep 60 & wait"])
            .spawn()
            .unwrap();
        let root = child.id() as i32;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while procs::children(root).is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let tree = procs::tree(root);
        assert_eq!(tree.len(), 2);
        let units = vec![unit("t1", "/r/other", tree.clone())];

        let mut st = strained_state("/r/app");
        apply(&mut st, &units);
        for pid in &tree {
            assert_eq!(procs::max_thread_priority(*pid), Some(4), "slowed while behind");
        }
        assert_eq!(st.slowed["t1"].procs.len(), 2);

        // Opening its workspace puts it back without waiting for a look.
        st.focus.set("main", vec!["/r/other".into()]);
        release_where(&mut st, |st, key| {
            st.slowed
                .get(key)
                .is_some_and(|s| st.focus.in_front(&s.place, s.place_is_cwd))
        });
        for pid in &tree {
            assert_eq!(procs::max_thread_priority(*pid), Some(63), "back on focus");
        }

        // Behind again, then the Mac calms down.
        st.focus.set("main", vec!["/r/app".into()]);
        apply(&mut st, &units);
        assert_eq!(procs::max_thread_priority(root), Some(4));
        st.cause = None;
        apply(&mut st, &units);
        assert!(st.slowed.is_empty());
        for pid in &tree {
            assert_eq!(procs::max_thread_priority(*pid), Some(63), "back when calm");
        }

        // Full speed by choice.
        st.cause = Some(Cause::Processor);
        apply(&mut st, &units);
        st.overrides.set(Some("t1"), true);
        release_where(&mut st, |st, key| st.overrides.full_speed(key));
        assert_eq!(procs::max_thread_priority(root), Some(63));
        apply(&mut st, &units);
        assert_eq!(procs::max_thread_priority(root), Some(63), "the choice holds");

        for pid in tree.iter().skip(1) {
            unsafe { libc::kill(*pid, libc::SIGKILL) };
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn a_child_started_later_is_slowed_at_the_next_look() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "read _; sleep 60 & wait"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let root = child.id() as i32;
        let mut st = strained_state("/r/app");
        apply(&mut st, &[unit("t2", "/r/other", procs::tree(root))]);
        assert_eq!(procs::max_thread_priority(root), Some(4));

        use std::io::Write;
        child.stdin.as_mut().unwrap().write_all(b"go\n").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while procs::children(root).is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let tree = procs::tree(root);
        assert_eq!(tree.len(), 2);
        apply(&mut st, &[unit("t2", "/r/other", tree.clone())]);
        assert_eq!(st.slowed["t2"].procs.len(), 2, "the new child is recorded");

        restore_state(&mut st);
        for pid in &tree {
            assert_eq!(procs::max_thread_priority(*pid), Some(63));
        }
        unsafe { libc::kill(tree[1], libc::SIGKILL) };
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn a_child_started_between_looks_comes_back_with_its_agent() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "read _; sleep 60 & wait"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let root = child.id() as i32;
        let mut st = strained_state("/r/app");
        apply(&mut st, &[unit("t3", "/r/other", procs::tree(root))]);
        assert_eq!(procs::max_thread_priority(root), Some(4));

        // The shell forks after the look: its child is slowed by inheritance
        // alone, and the governor has no record of it.
        use std::io::Write;
        child.stdin.as_mut().unwrap().write_all(b"go\n").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut kids = procs::children(root);
        while kids.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
            kids = procs::children(root);
        }
        assert_eq!(kids.len(), 1);
        let kid = kids[0];
        while procs::max_thread_priority(kid) != Some(4) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(procs::max_thread_priority(kid), Some(4), "inherited");
        assert!(!st.slowed["t3"].procs.iter().any(|id| id.pid == kid));

        restore_state(&mut st);
        assert_eq!(procs::max_thread_priority(root), Some(63));
        assert_eq!(procs::max_thread_priority(kid), Some(63), "back with its agent");
        unsafe { libc::kill(kid, libc::SIGKILL) };
        let _ = child.kill();
        let _ = child.wait();
    }

    fn restore_state(st: &mut State) {
        for (_, s) in st.slowed.drain() {
            restore(&s);
        }
    }

    #[test]
    fn folder_names() {
        assert_eq!(folder_name("/r/app/"), "app");
        assert_eq!(folder_name("/r/app"), "app");
    }
}

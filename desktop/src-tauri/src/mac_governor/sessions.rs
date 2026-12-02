//! What the governor may touch: agent processes Aura started, grouped by the
//! terminal they run in.
//!
//! Every process here descends from a terminal Aura opened, so nothing the
//! person started elsewhere can be reached. An agent terminal (Claude Code,
//! Codex, … opened as an agent) is governed whole. A plain terminal is not:
//! its shell, and whatever the person runs by hand, stay as they are, and
//! only an agent started at its prompt — and everything that agent runs — is
//! governed.

use super::footprint::{agent_label, AGENTS};
use super::procs::{self, ProcId};
use super::{Scope, SessionRoot};
use std::collections::HashMap;
use tauri::{AppHandle, Manager, Wry};

/// One agent and every process it runs, as found this time round.
pub struct Unit {
    /// Stable for the agent's life: the terminal's id, plus the agent's pid
    /// when it runs inside a plain terminal.
    pub key: String,
    /// "Claude Code".
    pub name: String,
    pub place: String,
    pub place_is_cwd: bool,
    pub pids: Vec<i32>,
}

/// Which agent a process is, remembered per process so an interpreter's
/// arguments are read once rather than on every look.
pub type Seen = HashMap<ProcId, Option<&'static str>>;

/// Every agent in every terminal Aura holds right now.
pub fn units(app: &AppHandle<Wry>, seen: &mut Seen) -> Vec<Unit> {
    let mut roots: Vec<SessionRoot> = Vec::new();
    if let Some(reg) = app.try_state::<crate::cmd_agent_pty::AgentPtyRegistry>() {
        roots.extend(reg.governor_roots());
    }
    if let Some(reg) = app.try_state::<crate::cmd_pty::PtyRegistry>() {
        roots.extend(reg.governor_roots());
    }
    if let Some(mgr) = app.try_state::<crate::cmd_native_term::NativeTermManager>() {
        roots.extend(mgr.governor_roots());
    }
    fill_daemon_pids(&mut roots);
    if seen.len() > 4096 {
        seen.clear();
    }

    let mut out = Vec::new();
    for root in roots {
        let Some(pid) = root.pid.map(|p| p as i32).filter(|p| *p > 1) else {
            continue;
        };
        match root.scope {
            Scope::Whole => out.push(Unit {
                key: root.id.clone(),
                name: agent_label(root.agent.as_deref().unwrap_or("agent")),
                place: root.place.clone(),
                place_is_cwd: root.place_is_cwd,
                pids: procs::tree(pid),
            }),
            Scope::AgentsInside => {
                for (agent_pid, agent) in agents_below(pid, seen) {
                    out.push(Unit {
                        key: format!("{}:{agent_pid}", root.id),
                        name: agent_label(agent),
                        place: root.place.clone(),
                        place_is_cwd: root.place_is_cwd,
                        pids: procs::tree(agent_pid),
                    });
                }
            }
        }
    }
    out
}

/// Daemon-hosted terminals are children of the daemon, not of this process,
/// so their pids come from asking it. Asked only when this window holds one.
fn fill_daemon_pids(roots: &mut [SessionRoot]) {
    if !roots.iter().any(|r| r.in_daemon && r.pid.is_none()) {
        return;
    }
    let Ok(listed) =
        tauri::async_runtime::block_on(crate::pty_daemon::client::list_detailed())
    else {
        return;
    };
    let by_id: HashMap<&str, &crate::pty_daemon::proto::SessionInfo> =
        listed.iter().map(|s| (s.session_id.as_str(), s)).collect();
    for root in roots.iter_mut().filter(|r| r.in_daemon) {
        if let Some(info) = by_id.get(root.id.as_str()) {
            root.pid = info.pid;
            if root.place.is_empty() && !info.repo_root.is_empty() {
                root.place = info.repo_root.clone();
                root.place_is_cwd = false;
            }
        }
    }
}

/// The agents started under a plain shell: the first agent on each branch,
/// whose own children belong to it rather than being agents of their own.
fn agents_below(shell: i32, seen: &mut Seen) -> Vec<(i32, &'static str)> {
    let mut found = Vec::new();
    let mut stack = procs::children(shell);
    let mut visited = 0;
    while let Some(pid) = stack.pop() {
        visited += 1;
        if visited > 4096 {
            break;
        }
        match detect(pid, seen) {
            Some(agent) => found.push((pid, agent)),
            None => stack.extend(procs::children(pid)),
        }
    }
    found
}

fn detect(pid: i32, seen: &mut Seen) -> Option<&'static str> {
    let (id, _) = procs::identity(pid)?;
    if let Some(known) = seen.get(&id) {
        return *known;
    }
    let short = procs::name(pid);
    let path = procs::path(pid);
    let agent = agent_from_exe(&path, &short).or_else(|| {
        if is_interpreter(&short) {
            agent_from_argv(&procs::argv(pid))
        } else {
            None
        }
    });
    seen.insert(id, agent);
    agent
}

/// An agent by its executable: `claude`, `codex`, … wherever installed, and
/// Claude Code's own installer, which names the binary after its version.
pub fn agent_from_exe(path: &str, short: &str) -> Option<&'static str> {
    let exe = path.rsplit('/').next().filter(|s| !s.is_empty()).unwrap_or(short);
    if let Some((id, _)) = AGENTS.iter().find(|(id, _)| *id == exe || *id == short) {
        return Some(id);
    }
    if path.contains("/claude/versions/") {
        return Some("claude");
    }
    None
}

fn is_interpreter(short: &str) -> bool {
    matches!(short, "node" | "bun" | "deno") || short.starts_with("python")
}

/// An agent run by an interpreter (`node …/cli.js`): by the name it gave
/// itself (`argv[0]`, which Node rewrites to `process.title`), by its script,
/// or by the package the script ships in.
pub fn agent_from_argv(argv: &[String]) -> Option<&'static str> {
    const PACKAGES: &[(&str, &str)] = &[
        ("@anthropic-ai/claude-code", "claude"),
        ("@google/gemini-cli", "gemini"),
        ("@openai/codex", "codex"),
    ];
    for arg in argv.iter().take(2) {
        let base = arg.rsplit('/').next().unwrap_or(arg);
        let stem = base
            .trim_end_matches(".js")
            .trim_end_matches(".mjs")
            .trim_end_matches(".cjs");
        if let Some((id, _)) = AGENTS.iter().find(|(id, _)| *id == stem) {
            return Some(id);
        }
        if let Some((_, id)) = PACKAGES.iter().find(|(pkg, _)| arg.contains(pkg)) {
            return Some(id);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn agents_by_executable() {
        assert_eq!(agent_from_exe("/Users/me/.local/bin/claude", "claude"), Some("claude"));
        assert_eq!(
            agent_from_exe("/Users/me/.local/share/claude/versions/2.1.3", "2.1.3"),
            Some("claude")
        );
        assert_eq!(agent_from_exe("/opt/homebrew/bin/codex", "codex"), Some("codex"));
        assert_eq!(agent_from_exe("/bin/zsh", "zsh"), None);
        assert_eq!(agent_from_exe("/usr/bin/git", "git"), None);
    }

    #[test]
    fn agents_run_by_an_interpreter() {
        assert_eq!(agent_from_argv(&v(&["claude", "--resume"])), Some("claude"));
        assert_eq!(
            agent_from_argv(&v(&["node", "/opt/homebrew/bin/gemini"])),
            Some("gemini")
        );
        assert_eq!(
            agent_from_argv(&v(&[
                "node",
                "/usr/local/lib/node_modules/@anthropic-ai/claude-code/cli.js"
            ])),
            Some("claude")
        );
        assert_eq!(agent_from_argv(&v(&["node", "server.js"])), None);
        // Only the program and its script: a file *argument* named after an
        // agent is not an agent.
        assert_eq!(agent_from_argv(&v(&["node", "build.js", "claude"])), None);
    }

    #[test]
    fn a_shell_runs_no_agent_until_one_starts() {
        // A shell this test owns, running only `sleep`: nothing to govern.
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 30 & wait"])
            .spawn()
            .unwrap();
        let shell = child.id() as i32;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while procs::children(shell).is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let mut seen = Seen::new();
        assert!(agents_below(shell, &mut seen).is_empty());
        assert!(!seen.is_empty(), "the sleeper was looked at once and remembered");
        for pid in procs::children(shell) {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

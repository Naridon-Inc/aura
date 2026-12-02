//! The biggest things on the Mac, by app. Shown when memory is critical, so
//! the person can see what is actually filling it. Information only: Aura
//! offers no button for anything it did not start.
//!
//! Memory is `phys_footprint` (see `procs::Usage`), the figure the kernel's
//! out-of-memory killer uses, not resident size, which leaves out everything
//! compressed or swapped — on a Mac deep in swap, most of it.

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use serde::Serialize;
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AppFootprint {
    /// "Google Chrome", "Claude Code", "Virtual machine".
    pub name: String,
    /// How many processes it is made of.
    pub count: u32,
    pub memory_mb: u64,
    /// A coding agent, whose process count is how many are running — worth
    /// saying ("Claude Code ×12"), where a browser's helper count is not.
    pub agent: bool,
}

/// What a coding agent's executable is called, and what a person calls it.
pub const AGENTS: &[(&str, &str)] = &[
    ("claude", "Claude Code"),
    ("codex", "Codex"),
    ("gemini", "Gemini CLI"),
    ("cursor-agent", "Cursor Agent"),
    ("aider", "Aider"),
    ("opencode", "OpenCode"),
    ("goose", "Goose"),
    ("amp", "Amp"),
    ("qwen", "Qwen Code"),
    ("droid", "Droid"),
    ("crush", "Crush"),
    ("kimi", "Kimi CLI"),
    ("copilot", "GitHub Copilot CLI"),
];

/// A person's name for an agent id ("claude" → "Claude Code"); the id itself
/// for one this list does not know.
pub fn agent_label(id: &str) -> String {
    AGENTS
        .iter()
        .find(|(exe, _)| *exe == id)
        .map(|(_, label)| label.to_string())
        .unwrap_or_else(|| id.to_string())
}

/// Which app a process belongs to, from its executable path and short name.
///
/// In order: a coding agent by its executable name (wherever it was
/// installed — Codex ships inside ChatGPT.app, and it is Codex that is using
/// the memory); a virtual machine, whose guest memory the host process is
/// charged for; the outermost `.app` bundle (so every Chrome helper counts as
/// Chrome); and last the executable's own name.
pub fn group_name(path: &str, short: &str) -> String {
    let exe = path.rsplit('/').next().filter(|s| !s.is_empty()).unwrap_or(short);
    if let Some((_, label)) = AGENTS.iter().find(|(name, _)| *name == exe || *name == short) {
        return label.to_string();
    }
    if path.contains("/claude/versions/") {
        return "Claude Code".into();
    }
    if path.contains("com.apple.Virtualization.VirtualMachine")
        || exe.starts_with("qemu-system")
        || short.starts_with("qemu-system")
    {
        return "Virtual machine".into();
    }
    if let Some(idx) = path.find(".app/") {
        let bundle = &path[..idx];
        if let Some(name) = bundle.rsplit('/').next().filter(|s| !s.is_empty()) {
            return name.to_string();
        }
    }
    if exe.is_empty() {
        short.to_string()
    } else {
        exe.to_string()
    }
}

/// Sum per app and keep the `top` biggest. Apps under `floor_mb` are left out:
/// they are not where the memory went.
pub fn biggest<I>(samples: I, top: usize, floor_mb: u64) -> Vec<AppFootprint>
where
    I: IntoIterator<Item = (String, u64)>,
{
    let mut by_app: HashMap<String, (u32, u64)> = HashMap::new();
    for (name, bytes) in samples {
        let e = by_app.entry(name).or_default();
        e.0 += 1;
        e.1 += bytes;
    }
    let mut out: Vec<AppFootprint> = by_app
        .into_iter()
        .map(|(name, (count, bytes))| AppFootprint {
            agent: AGENTS.iter().any(|(_, label)| *label == name),
            name,
            count,
            memory_mb: bytes / 1024 / 1024,
        })
        .filter(|a| a.memory_mb >= floor_mb)
        .collect();
    out.sort_by(|a, b| b.memory_mb.cmp(&a.memory_mb).then_with(|| a.name.cmp(&b.name)));
    out.truncate(top);
    out
}

/// Walk every process this user may ask about and group it. A few
/// milliseconds for a thousand processes; called only while memory is
/// critical and someone is looking.
#[cfg(target_os = "macos")]
pub fn scan(top: usize) -> Vec<AppFootprint> {
    use super::procs;
    let samples = procs::all_pids().into_iter().filter_map(|pid| {
        let usage = procs::usage(pid)?;
        let path = procs::path(pid);
        let short = procs::name(pid);
        Some((group_name(&path, &short), usage.footprint_bytes))
    });
    biggest(samples, top, 200)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers_count_as_their_app() {
        let p = "/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework/Versions/1/Helpers/Google Chrome Helper (Renderer).app/Contents/MacOS/Google Chrome Helper (Renderer)";
        assert_eq!(group_name(p, "Google Chrome He"), "Google Chrome");
    }

    #[test]
    fn agents_are_named_wherever_they_live() {
        let codex = "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex";
        assert_eq!(group_name(codex, "codex"), "Codex");
        assert_eq!(group_name("/Users/me/.local/bin/claude", "claude"), "Claude Code");
        assert_eq!(
            group_name("/Users/me/.local/share/claude/versions/2.1.3", "2.1.3"),
            "Claude Code"
        );
        // Claude's desktop app is not Claude Code.
        assert_eq!(group_name("/Applications/Claude.app/Contents/MacOS/Claude", "Claude"), "Claude");
    }

    #[test]
    fn virtual_machines_are_named() {
        let vz = "/System/Library/Frameworks/Virtualization.framework/Versions/A/XPCServices/com.apple.Virtualization.VirtualMachine.xpc/Contents/MacOS/com.apple.Virtualization.VirtualMachine";
        assert_eq!(group_name(vz, "com.apple.Virtu"), "Virtual machine");
        assert_eq!(group_name("/opt/homebrew/bin/qemu-system-aarch64", "qemu-system-aar"), "Virtual machine");
    }

    #[test]
    fn plain_tools_keep_their_name() {
        assert_eq!(group_name("/opt/homebrew/bin/node", "node"), "node");
        assert_eq!(group_name("", "launchd"), "launchd");
    }

    #[test]
    fn grouped_counted_and_ranked() {
        let gb = 1024 * 1024 * 1024;
        let samples = vec![
            ("Google Chrome".to_string(), 3 * gb),
            ("Claude Code".to_string(), gb / 2),
            ("Google Chrome".to_string(), 2 * gb),
            ("Claude Code".to_string(), gb / 2),
            ("Virtual machine".to_string(), 12 * gb),
            ("tiny".to_string(), 1024),
        ];
        let out = biggest(samples, 3, 200);
        assert_eq!(
            out,
            vec![
                AppFootprint {
                    name: "Virtual machine".into(),
                    count: 1,
                    memory_mb: 12 * 1024,
                    agent: false,
                },
                AppFootprint {
                    name: "Google Chrome".into(),
                    count: 2,
                    memory_mb: 5 * 1024,
                    agent: false,
                },
                AppFootprint {
                    name: "Claude Code".into(),
                    count: 2,
                    memory_mb: 1024,
                    agent: true,
                },
            ]
        );
    }

    #[test]
    fn agent_labels() {
        assert_eq!(agent_label("claude"), "Claude Code");
        assert_eq!(agent_label("my-agent"), "my-agent");
    }
}

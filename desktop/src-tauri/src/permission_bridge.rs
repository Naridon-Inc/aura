//! How a `claude -p` Aura starts gets to ask the person for permission.
//!
//! A headless Claude has nobody to ask, so a call it needs permission for is
//! refused. `--permission-prompt-tool` names an MCP tool to ask instead: here
//! that is `aura-shell-mcp`, which puts the question to this app over its
//! socket (`cmd_permission_socket`) and waits for the card to be answered.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const SERVER: &str = "aura_shell";

/// The tool Claude is told to ask.
pub(crate) const PROMPT_TOOL: &str = "mcp__aura_shell__permission_prompt";

/// What Claude offers a headless turn only because a prompt tool is attached.
/// None works through a permission card: Allow would answer AskUserQuestion
/// with nothing, or leave plan mode with no plan read. Switched off, a bridged
/// turn has the tools an unbridged one has, and asks through `aura ask-user`.
const ONLY_WITH_A_PROMPT_TOOL: &str =
    "AskUserQuestion,EnterPlanMode,ExitPlanMode,SendToProject,SendToProjectContext";

/// How long a card may wait. Claude gives up on an MCP call by itself after
/// half an hour without this, and a person can be away for longer.
const ANSWER_WAIT_MS: u64 = 86_400_000;

/// `aura-shell-mcp` beside this executable. Never PATH: it must be the one
/// built with this app.
pub(crate) fn shim() -> Option<PathBuf> {
    let mut path = std::env::current_exe().ok()?;
    path.pop();
    path.push(if cfg!(windows) { "aura-shell-mcp.exe" } else { "aura-shell-mcp" });
    path.exists().then_some(path)
}

/// The `--mcp-config` document for one channel.
pub(crate) fn config(shim: &Path, socket: &Path, channel: &str) -> Value {
    json!({
        "mcpServers": {
            SERVER: {
                "command": shim.to_string_lossy(),
                "timeout": ANSWER_WAIT_MS,
                "env": {
                    "AURA_SHELL_SOCK": socket.to_string_lossy(),
                    "AURA_SHELL_CHANNEL": channel,
                }
            }
        }
    })
}

/// One conversation in one folder. "Allow for this session" is remembered
/// under this, so a yes in one project is not a yes in the next.
fn chat_channel(session_id: &str, cwd: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(session_id.as_bytes());
    hash.update([0]);
    hash.update(cwd.as_bytes());
    let digest = format!("{:x}", hash.finalize());
    format!("manager_{}", &digest[..24])
}

/// The flags that attach the bridge. The order matters: the first two flags
/// take a list, so each must be followed by another flag.
fn flags(shim: &Path, socket: &Path, channel: &str) -> Vec<String> {
    vec![
        "--disallowedTools".into(),
        ONLY_WITH_A_PROMPT_TOOL.into(),
        "--mcp-config".into(),
        config(shim, socket, channel).to_string(),
        "--permission-prompt-tool".into(),
        PROMPT_TOOL.into(),
    ]
}

/// Let a chat turn on this laptop ask the person. Other engines have no such
/// flag, and a CLI on another machine can't reach this app's socket.
pub(crate) fn attach_chat(agent_id: &str, args: &mut Vec<String>, session_id: &str, cwd: &str) {
    if aura_agents::canonical_agent_id(agent_id) != "claude" {
        return;
    }
    let Some(shim) = shim() else {
        tracing::warn!(
            "aura-shell-mcp is missing beside the app: this Claude chat can't ask, so calls needing permission will be refused"
        );
        return;
    };
    let socket = crate::cmd_permission_socket::socket_path();
    args.extend(flags(&shim, &socket, &chat_channel(session_id, cwd)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_flags_name_the_tool_the_config_serves() {
        let args = flags(Path::new("/app/aura-shell-mcp"), Path::new("/run/a.sock"), "manager_x");
        assert_eq!(args[0], "--disallowedTools");
        assert_eq!(args[2], "--mcp-config");
        assert_eq!(args[4], "--permission-prompt-tool");
        assert_eq!(args.len(), 6, "a list flag left last would swallow what is appended after it");

        let config: Value = serde_json::from_str(&args[3]).unwrap();
        let server = &config["mcpServers"][SERVER];
        assert_eq!(args[5], format!("mcp__{SERVER}__permission_prompt"));
        assert_eq!(server["command"], "/app/aura-shell-mcp");
        assert_eq!(server["timeout"], ANSWER_WAIT_MS);
        assert_eq!(server["env"]["AURA_SHELL_SOCK"], "/run/a.sock");
        assert_eq!(server["env"]["AURA_SHELL_CHANNEL"], "manager_x");
    }

    #[test]
    fn a_channel_is_one_chat_in_one_folder() {
        let here = chat_channel("s1", "/repo/a");
        assert_eq!(here, chat_channel("s1", "/repo/a"));
        assert_ne!(here, chat_channel("s1", "/repo/b"));
        assert_ne!(here, chat_channel("s2", "/repo/a"));
        assert_ne!(chat_channel("ab", "c"), chat_channel("a", "bc"));
        assert!(here.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
    }

    #[test]
    fn only_claude_is_given_the_flags() {
        let mut args = vec!["-p".to_string()];
        attach_chat("codex", &mut args, "s1", "/repo/a");
        assert_eq!(args, ["-p"]);
    }
}

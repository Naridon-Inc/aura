//! AuraWatch — coding-agent-CLI inference backend.
//!
//! The user's machine usually already has an *authenticated* coding
//! agent installed (Claude Code, Gemini CLI, Codex). That's the most
//! natural zero-setup source for filling in a change reason — no API
//! key to paste, no ollama to start. This module:
//!
//!   1. Reuses the shell's existing agent discovery (`cmd_agents::
//!      installed_agents`) — the SAME registry + PATH probe the composer
//!      uses — to learn which coding-agent CLIs are installed and
//!      runnable, and where their binary lives. It starts none of them.
//!   2. Shells out to one of them in tight, one-shot, NO-TOOLS mode to
//!      get a single short change-reason sentence.
//!
//! We never install or start anything: we only run a CLI that's already
//! on PATH and already signed in. The invocation is deliberately *not*
//! routed through `aura_agents::build_invocation` — that path injects
//! `--allowedTools` / `--yolo` / sandbox flags meant for autonomous
//! coding turns. For a change-reason completion we want the opposite:
//! no tools, no file writes, just text out.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::aurawatch_inference::{InferContext, InferError, InferTask};
use crate::cmd_agents::installed_agents;
use crate::helper_budget::{self, Budget, Stopped};

/// One installed, runnable coding-agent CLI we can use to fill in a
/// change reason. `kind` is the stable registry id ("claude" /
/// "gemini" / "codex"); `label` is the human name ("Claude Code");
/// `bin` is the absolute path to the executable on disk.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AgentCliInfo {
    pub kind: String,
    pub label: String,
    pub bin: String,
}

/// The coding-agent kinds we know how to drive in one-shot, no-tools
/// mode for a change-reason completion. Other agents in the registry
/// (cursor, kimi, opencode, pi…) don't expose a verified non-tool
/// print mode here, so we don't claim them — never fake availability.
const SUPPORTED_KINDS: &[&str] = &["claude", "gemini", "codex"];

/// Discover installed coding-agent CLIs we can use as a fill-in source.
/// The registry + PATH probe, filtered to the kinds we can drive
/// non-interactively and that are runnable right now. Never installs or
/// starts anything, not even for a `--version`: the status poll calls this
/// every 30 seconds.
pub async fn detect_agent_clis() -> Vec<AgentCliInfo> {
    installed_agents()
        .await
        .into_iter()
        .filter(|(kind, _, _)| SUPPORTED_KINDS.contains(&kind.as_str()))
        .map(|(kind, label, bin)| AgentCliInfo { kind, label, bin })
        .collect()
}

/// A small/fast model id for each agent so the completion is cheap and
/// snappy. `None` means "let the agent use its own default" — still
/// correct, just not pinned to a small model.
pub fn default_small_model(kind: &str) -> Option<String> {
    match kind {
        // Haiku — fast, cheap, plenty for one sentence.
        "claude" => Some("claude-haiku-4-5-20251001".to_string()),
        // Flash — Gemini's small tier.
        "gemini" => Some("gemini-2.5-flash".to_string()),
        // Codex has no small-model flag worth pinning here; default.
        _ => None,
    }
}

/// Run the agent CLI once, no tools, to get a single change-reason
/// sentence. Returns `InferError` on any failure so the caller falls
/// through to the next candidate (or generic copy) exactly like the
/// HTTP backends do.
///
/// One commit asks for a sentence per file and angle, all in the same
/// moment. They take turns: one at a time for each task, [`RUN_LANES`] in
/// all. Each looks for a refusal again once its turn comes, so a hook that
/// says no is asked once, not once for everything queued behind it.
pub async fn infer_agent_cli(
    bin: &str,
    model: Option<&str>,
    kind: &str,
    ctx: &InferContext,
) -> Result<String, InferError> {
    // A hook in the user's own agent settings already said no to this kind
    // of prompt. Asking again would only spawn another CLI to be refused.
    if refused_recently(kind, ctx.task, Instant::now()) {
        return Err(turned_off());
    }

    let prompt = build_prompt(ctx);
    let (args, env): (Vec<String>, Vec<(String, String)>) =
        build_args(kind, model, &prompt)
            .ok_or_else(|| InferError::BadResponse(format!("unsupported agent kind: {kind}")))?;

    // The task's turn first, then a lane, so a queue of one task can't hold
    // every lane while it waits.
    let turn = turn_for(kind, ctx.task);
    let _turn = turn.lock().await;
    let _lane = LANES
        .acquire()
        .await
        .map_err(|e| InferError::Http(e.to_string()))?;
    // The run this one waited behind may have been refused.
    if refused_recently(kind, ctx.task, Instant::now()) {
        return Err(turned_off());
    }

    let output = run_once(bin.to_string(), args, env).await?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    // Checked before the exit status: a refusing hook can exit 0 and print
    // its notice on stdout, which used to be read back as the answer.
    if hook_refused(&stdout) || hook_refused(&stderr) {
        remember_refusal(kind, ctx.task, Instant::now());
        return Err(InferError::BadResponse(
            "a hook in the agent's settings blocked the prompt".into(),
        ));
    }

    if !output.status.success() {
        let head = stderr.lines().next().unwrap_or("non-zero exit").trim();
        return Err(InferError::BadResponse(format!(
            "agent CLI failed: {head}"
        )));
    }

    let cleaned = clean_reason(&stdout);
    if cleaned.is_empty() {
        return Err(InferError::BadResponse("empty agent output".into()));
    }
    if looks_like_cli_error(&cleaned) {
        return Err(InferError::BadResponse(format!(
            "agent CLI printed an error: {cleaned}"
        )));
    }
    Ok(cleaned)
}

fn turned_off() -> InferError {
    InferError::BadResponse("this prompt is turned off by a hook in the agent's settings".into())
}

/// How many of these one-shots run at once, over every task. Each is a whole
/// agent CLI and whatever MCP servers it loads.
const RUN_LANES: usize = 2;

static LANES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(RUN_LANES);

type Turn = Arc<tokio::sync::Mutex<()>>;

/// One turn per `(agent kind, task)`, the same key a refusal is kept under.
static TURNS: Mutex<Vec<(String, InferTask, Turn)>> = Mutex::new(Vec::new());

fn turn_for(kind: &str, task: InferTask) -> Turn {
    let mut list = TURNS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, _, turn)) = list.iter().find(|(k, t, _)| k == kind && *t == task) {
        return turn.clone();
    }
    let turn = Turn::default();
    list.push((kind.to_string(), task, turn.clone()));
    turn
}

/// 20 s — a one-sentence completion on a small model is well under this even
/// cold. Past it the CLI is ended with everything it started, so a hung one
/// can't keep its turn or outlive it.
const RUN_LIMIT: Duration = Duration::from_secs(20);

/// The CLI itself, not the model. Well above a normal one-shot.
const RUN_MAX_MB: u64 = 1536;

/// Start the CLI in the home folder, not in whatever folder Aura was launched
/// from: that folder's project settings and MCP servers have nothing to do
/// with the prompt. The user's own settings, and their hooks, still apply.
async fn run_once(
    bin: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
) -> Result<std::process::Output, InferError> {
    tokio::task::spawn_blocking(move || {
        let mut cmd = std::process::Command::new(bin);
        cmd.args(args)
            .envs(env)
            .current_dir(crate::spawn_dir::safe_spawn_dir(
                &std::env::var("HOME").unwrap_or_default(),
            ));
        // A job of its own: these wait their turn, they don't replace each other.
        let job = format!("agent-one-shot:{}", uuid::Uuid::new_v4());
        let budget = Budget::light("Change summary", job, std::path::Path::new(""))
            .timeout(RUN_LIMIT)
            .max_mb(RUN_MAX_MB);
        helper_budget::output(cmd, budget)
    })
    .await
    .map_err(|e| InferError::Http(e.to_string()))?
    .map_err(|stop| match stop {
        Stopped::TookTooLong(_) => InferError::Http("agent CLI timed out".into()),
        other => InferError::Http(other.to_string()),
    })
}

/// How long a hook's refusal stands before the same prompt is tried again.
/// Long enough that a refused summary task spawns the CLI about once an hour
/// instead of once per file open; short enough that removing the hook brings
/// summaries back without restarting the app.
const REFUSAL_COOLDOWN: Duration = Duration::from_secs(60 * 60);

/// `(agent kind, task, when)` for every prompt a hook refused. Keyed on the
/// task because a hook matches on the prompt's text: a user can turn off the
/// plain-language summaries and still want the commit-reason lines.
static REFUSALS: Mutex<Vec<(String, InferTask, Instant)>> = Mutex::new(Vec::new());

fn remember_refusal(kind: &str, task: InferTask, now: Instant) {
    let Ok(mut list) = REFUSALS.lock() else { return };
    list.retain(|(k, t, _)| !(k == kind && *t == task));
    list.push((kind.to_string(), task, now));
}

fn refused_recently(kind: &str, task: InferTask, now: Instant) -> bool {
    let Ok(list) = REFUSALS.lock() else { return false };
    list.iter().any(|(k, t, at)| {
        k == kind && *t == task && now.saturating_duration_since(*at) < REFUSAL_COOLDOWN
    })
}

/// Did a hook in the user's agent settings stop the prompt before it reached
/// the model? Claude Code prints "UserPromptSubmit operation blocked by hook:"
/// and the hook's own message.
///
/// The refusal is respected, never worked around: the CLI is not re-run with
/// hooks switched off. A user who installs a hook that blocks these prompts
/// is telling Aura to stop asking.
pub(crate) fn hook_refused(text: &str) -> bool {
    let l = text.to_ascii_lowercase();
    l.contains("blocked by hook")
        || l.contains("operation blocked by")
        || l.contains("blocked by a hook")
        || l.contains("hook blocked")
}

/// Is this line the CLI talking about itself (an error, a refusal, a usage
/// banner, a sign-in prompt) rather than the model's answer? Such text must
/// never be shown or cached as a description of the code.
///
/// Prefixes are matched only at the start of the line. A real description can
/// mention an error ("Shows an error when the upload fails") but never opens
/// with "Error:".
pub(crate) fn looks_like_cli_error(line: &str) -> bool {
    // List furniture first: a hook's own message arrives as "- blocked: …".
    let l = line
        .trim()
        .trim_start_matches(|c: char| c == '-' || c == '*' || c == '•')
        .trim()
        .to_ascii_lowercase();
    if l.is_empty() {
        return false;
    }
    if hook_refused(&l) {
        return true;
    }
    const PREFIXES: &[&str] = &[
        "error:",
        "error -",
        "fatal:",
        "warning:",
        "usage:",
        "api error",
        "execution error",
        "invalid api key",
        "invalid model",
        "unknown option",
        "unknown argument",
        "unknown command",
        "unexpected argument",
        "command not found",
        "permission denied",
        "traceback",
        "blocked:",
        "not logged in",
        "credit balance is too low",
        "prompt is too long",
        "rate limit exceeded",
    ];
    if PREFIXES.iter().any(|p| l.starts_with(p)) {
        return true;
    }
    // Phrases no plain-language description would contain, wherever they sit.
    const ANYWHERE: &[&str] = &[
        "please run /login",
        "panicked at",
        "overloaded_error",
        "authentication_error",
        "invalid_request_error",
        "--help for more information",
    ];
    ANYWHERE.iter().any(|p| l.contains(p))
}

/// Build the tight one-shot prompt. We fold the system prompt into the
/// user prompt because the headless agent CLIs take a single `-p`/exec
/// string, not a system+user split like the HTTP APIs.
fn build_prompt(ctx: &InferContext) -> String {
    // The task-aware system prompt + trailer already live on the
    // context (WHY vs plain-language WHAT), so we just fold them in.
    format!("{}\n\n{}", ctx.system_prompt(), ctx.user_prompt())
}

/// Per-agent non-interactive argv + env. Mirrors the exact one-shot
/// shapes the `aura-agents` providers use, but stripped of the
/// autonomous-coding flags (`--allowedTools`, `--yolo`, sandbox) so the
/// agent can't run tools — it's a pure text completion.
///
///   * claude: `claude [--model <m>] -p <prompt>`
///   * gemini: `gemini [-m <m>] -p <prompt>`   (reads its own auth/env)
///   * codex:  `codex [-c model=<m>] exec <prompt>`
fn build_args(
    kind: &str,
    model: Option<&str>,
    prompt: &str,
) -> Option<(Vec<String>, Vec<(String, String)>)> {
    match kind {
        "claude" => {
            let mut args: Vec<String> = Vec::new();
            if let Some(m) = model {
                args.push("--model".into());
                args.push(m.into());
            }
            args.push("-p".into());
            args.push(prompt.into());
            Some((args, Vec::new()))
        }
        "gemini" => {
            let mut args: Vec<String> = Vec::new();
            if let Some(m) = model {
                args.push("-m".into());
                args.push(m.into());
            }
            args.push("-p".into());
            args.push(prompt.into());
            // No `--yolo`: we don't want it editing files. Plain `-p` is
            // a non-interactive prompt; gemini reads its own stored auth.
            Some((args, Vec::new()))
        }
        "codex" => {
            let mut args: Vec<String> = Vec::new();
            if let Some(m) = model {
                args.push("-c".into());
                args.push(format!("model={m}"));
            }
            args.push("exec".into());
            args.push(prompt.into());
            Some((args, Vec::new()))
        }
        _ => None,
    }
}

/// Squeeze the agent's stdout down to a single short reason line. The
/// print/exec modes emit just the assistant text (no stream-json), but
/// a model may still wrap it in quotes or add a stray blank line, so we
/// keep the first non-empty line and trim decoration.
fn clean_reason(raw: &str) -> String {
    let line = raw
        .lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let line = line.trim_matches(|c| c == '"' || c == '`' || c == '\'');
    let mut s = line.trim().to_string();
    if s.len() > 240 {
        s.truncate(240);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    // The text Claude Code prints when a UserPromptSubmit hook exits 2. Before
    // this check its first line was cached and shown as "what changed".
    const BLOCKED: &str = "UserPromptSubmit operation blocked by hook:\n\
- blocked: Aura change-summary narration is disabled on this machine\n";

    #[test]
    fn a_blocking_hook_is_recognised_on_either_stream() {
        assert!(hook_refused(BLOCKED));
        assert!(hook_refused("Operation blocked by hook"));
        assert!(!hook_refused("Now blocks a sign-in after three wrong passwords."));
    }

    #[test]
    fn the_first_line_of_a_refusal_reads_as_an_error_not_an_answer() {
        assert!(looks_like_cli_error(&clean_reason(BLOCKED)));
    }

    #[test]
    fn cli_errors_and_banners_are_rejected() {
        for s in [
            "Error: Invalid API key · Please run /login",
            "error: unknown option '--modle'",
            "Usage: claude [options] [command] [prompt]",
            "API Error: 529 {\"type\":\"overloaded_error\"}",
            "Execution error",
            "Credit balance is too low",
            "Invalid API key · Please run /login",
            "Prompt is too long",
            "fatal: not a git repository",
        ] {
            assert!(looks_like_cli_error(s), "should have rejected: {s}");
        }
    }

    #[test]
    fn real_descriptions_that_mention_errors_are_kept() {
        for s in [
            "Shows an error when the upload fails instead of hanging.",
            "Now stops retrying after three errors in a row.",
            "Warns the team before a shared folder is removed.",
            "Checks the sign-in before saving the settings.",
            "Shows a banner when you are not logged in.",
        ] {
            assert!(!looks_like_cli_error(s), "should have kept: {s}");
        }
    }

    /// A stand-in CLI that counts its runs, then prints what Claude Code
    /// 2.1.330 prints, with exit status 0, when a hook blocks the prompt.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn prompts_queued_together_stop_at_the_first_refusal() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("aura-refusal-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("claude");
        let runs = dir.join("runs");
        std::fs::write(
            &bin,
            "#!/bin/sh\n\
echo \"$*\" | head -1 >> \"$(dirname \"$0\")/runs\"\n\
sleep 1\n\
echo 'UserPromptSubmit operation blocked by hook:'\n\
echo '[stand-in hook]: blocked: probe'\n\
echo\n\
echo 'Original prompt: stand-in prompt'\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let bin = bin.to_string_lossy().into_owned();

        let ask = |task: InferTask| {
            let bin = bin.clone();
            async move {
                let ctx = InferContext {
                    files: vec!["src/example.rs".into()],
                    diff_excerpt: "+one line".into(),
                    assistant_tail: String::new(),
                    task,
                };
                infer_agent_cli(&bin, None, "claude", &ctx).await
            }
        };

        let mut burst = tokio::task::JoinSet::new();
        for _ in 0..16 {
            burst.spawn(ask(InferTask::What));
        }
        while let Some(answer) = burst.join_next().await {
            assert!(answer.unwrap().is_err(), "a refusal was read as an answer");
        }
        let first = std::fs::read_to_string(&runs).unwrap();
        assert_eq!(first.lines().count(), 1, "a refused prompt was asked again");
        // Respecting the hook means never asking for hooks to be switched off.
        assert!(first.starts_with("-p "), "unexpected arguments: {first}");

        // Another task wasn't refused, so it still gets asked.
        assert!(ask(InferTask::Why).await.is_err());
        assert_eq!(std::fs::read_to_string(&runs).unwrap().lines().count(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_refusal_holds_per_task_and_expires() {
        let t0 = Instant::now();
        // A kind no real backend uses, so a parallel test cannot collide.
        let kind = "test-refusal-kind";
        assert!(!refused_recently(kind, InferTask::What, t0));
        remember_refusal(kind, InferTask::What, t0);
        assert!(refused_recently(kind, InferTask::What, t0 + Duration::from_secs(60)));
        // The commit-reason prompt was not refused; it still runs.
        assert!(!refused_recently(kind, InferTask::Why, t0));
        // An hour on, the prompt is tried again.
        assert!(!refused_recently(kind, InferTask::What, t0 + REFUSAL_COOLDOWN));
    }
}

//! The trail a meaning edit leaves, matching what a text Edit leaves.
//!
//! A text Edit from an agent goes through hooks: before it, `aura
//! snapshot-file <path> --why …` parks the reason and takes a whole-file
//! snapshot; while it runs, `validate-tool` puts an editing event on the team
//! radar; after it, the post-tool-use hook runs `aura log-intent … --tool
//! Edit --file <path>`, which claims the parked reason into the file's intent
//! row. Those hooks only fire for the editor's own tools, never for an MCP
//! tool, so a meaning edit does the same three things itself.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::awareness::emit::{emit_throttled, EmitInput};
use crate::awareness::model::AwarenessKind;
use crate::checkpoint::SnapshotStore;

/// One file a meaning edit is about to write.
#[derive(Debug, Clone)]
pub(crate) struct FileRef {
    /// Where it is on disk.
    pub abs: PathBuf,
    /// As the repository names it: what intent rows and the radar key on.
    pub rel: String,
    /// What its snapshot is filed under. Snapshots are matched by exact path
    /// string, so this is the path the caller used (and will pass to
    /// `aura_rewind`), or for files the caller never named, the path relative
    /// to the server's directory.
    pub snapshot_key: String,
}

pub(crate) struct Recorder {
    /// The `aura` binary to run `log-intent` with. `None` writes no intent
    /// rows (and, with `record` off, nothing at all — for unit tests, whose
    /// working directory is a real checkout).
    aura_bin: Option<PathBuf>,
    record: bool,
    agent: String,
}

/// How a hook names the agent on an intent row: `Claude`, not `claude`.
fn row_agent(agent: &str) -> String {
    match agent {
        "claude" => "Claude".into(),
        "gemini" => "Gemini".into(),
        "cursor" => "Cursor".into(),
        "codex" => "Codex".into(),
        "copilot" => "Copilot".into(),
        other => other.to_string(),
    }
}

impl Recorder {
    pub fn for_mcp(agent: &str) -> Self {
        Self { aura_bin: std::env::current_exe().ok(), record: true, agent: agent.to_string() }
    }

    /// Records nothing. The tools still do everything else.
    #[cfg(test)]
    pub fn silent() -> Self {
        Self { aura_bin: None, record: false, agent: "test".into() }
    }

    /// Park the reason and snapshot the file, as `aura snapshot-file <path>
    /// --why <why>` does. Returns the snapshot id.
    pub fn before_write(&self, repo_root: &Path, file: &FileRef, why: &str) -> Result<String, String> {
        if !self.record {
            return Ok("(not recorded)".into());
        }
        crate::edit_reason::record(repo_root, &file.abs.to_string_lossy(), why, crate::agent_session::current().as_deref());
        SnapshotStore::snapshot_file(&file.snapshot_key, "mcp_pre_edit", &self.agent)
            .map_err(|e| format!("could not take the pre-edit snapshot of {}: {e} — nothing was changed", file.rel))
    }

    /// The radar event and the per-file intent rows, after the files are
    /// written. Neither can fail the edit: the write already happened.
    pub fn after_write(&self, repo_root: &Path, files: &[FileRef], symbol: &str, why: &str, tool: &str) {
        if !self.record {
            return;
        }
        for f in files {
            emit_throttled(
                EmitInput {
                    kind: AwarenessKind::Editing,
                    file: Some(f.rel.clone()),
                    symbol: Some(symbol.to_string()),
                    intent: (!why.trim().is_empty()).then(|| why.trim().to_string()),
                    impact: None,
                    agent: Some(self.agent.clone()),
                },
                90_000,
            );
        }
        let Some(bin) = self.aura_bin.clone() else { return };
        let agent = row_agent(&self.agent);
        let root = repo_root.to_path_buf();
        let rels: Vec<String> = files.iter().map(|f| f.rel.clone()).collect();
        let tool = tool.to_string();
        let session = crate::agent_session::current();
        // In the background, one file at a time, as the hook's `&` does: the
        // caller is waiting on the edit, not on the log. One at a time because
        // each run rewrites the parked-reasons file.
        std::thread::spawn(move || {
            for rel in rels {
                let mut cmd = Command::new(&bin);
                cmd.arg("log-intent")
                    .arg(format!("{agent} {tool} on {rel}"))
                    .args(["--tool", &tool, "--file", &rel])
                    .env("AURA_AGENT", &agent)
                    .current_dir(&root)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                if let Some(s) = &session {
                    cmd.args(["--session", s]);
                }
                let _ = cmd.status();
            }
        });
    }
}

//! Where the last graph sync's fill stopped.
//!
//! A sync carries a capped batch: what changed first, then as much of the
//! rest of the graph as fits. The rest is taken in node-id order, so without a
//! memory every sync would fill with the same first nodes and the others would
//! never reach the cloud. This is that memory: one node id for each cloud and
//! repository, in a small file in the git directory, shared by the
//! repository's worktrees.

use std::collections::BTreeMap;
use std::path::PathBuf;

use git2::Repository;

const FILE: &str = "AURA_GRAPH_SYNC.json";

/// The remembered position for one cloud and repository. Losing it costs a
/// fill that starts again from the first node id, never a wrong row, so a
/// file that cannot be read or written is passed over.
pub(super) struct FillCursor {
    file: Option<PathBuf>,
    key: String,
}

impl FillCursor {
    pub(super) fn open(repo: Option<&Repository>, cloud_url: &str, repo_full_name: &str) -> Self {
        FillCursor {
            file: repo.map(|r| r.commondir().join(FILE)),
            key: format!("{cloud_url} {repo_full_name}"),
        }
    }

    fn all(&self) -> BTreeMap<String, String> {
        self.file
            .as_ref()
            .and_then(|file| std::fs::read(file).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// The node id the next fill starts after.
    pub(super) fn get(&self) -> Option<String> {
        self.all().remove(&self.key)
    }

    /// Remember `last`, once the cloud has taken the whole batch that ended
    /// its fill there.
    pub(super) fn set(&self, last: &str) {
        let Some(file) = &self.file else { return };
        let mut all = self.all();
        all.insert(self.key.clone(), last.to_string());
        let Ok(body) = serde_json::to_vec(&all) else { return };
        let temp = file.with_extension(format!("{}.tmp", std::process::id()));
        if std::fs::write(&temp, body).and_then(|()| std::fs::rename(&temp, file)).is_err() {
            let _ = std::fs::remove_file(&temp);
        }
    }
}

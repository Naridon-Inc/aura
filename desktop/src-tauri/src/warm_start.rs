//! A new workspace's build, shared in from the project it was made from.
//!
//! Every way the app makes a copy of a repository (a workspace, a manager
//! task's copy, a lane, a worktree made from the file tree) ends here right
//! after git has made it. The project's existing build and package folders —
//! and each nested repository's — are shared into the copy by
//! [`aura_env::warm`], which never copies bytes and leaves the copy cold when
//! it can't share. The copy is usable at once; this runs on its own thread and
//! says when it is done.
//!
//! What it did is kept beside the workspace's setup runs
//! (`~/.aura/workspace-scripts/<key>/warm.json`, machine state, never in the
//! repository) and announced on [`EVENT`], so the first chat in the copy can
//! say "Ready to build" whether it opened before or after the copy finished.
//! Each copy gets its own folders; none of them is a build folder two copies
//! share.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};

use crate::workspace_scripts::store;

pub const EVENT: &str = "workspace-warm";

/// Set once at startup so a copy made far from any command (the manager's
/// dispatch, a lane) can still be announced.
static APP: OnceLock<AppHandle> = OnceLock::new();

pub fn install(app: &AppHandle) {
    let _ = APP.set(app.clone());
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WarmPhase {
    Copying,
    Done,
}

/// What the first chat in a copy shows about its build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WarmState {
    pub worktree_path: String,
    pub phase: WarmPhase,
    /// The one plain line, once done; `None` when there was nothing to copy.
    pub line: Option<String>,
    /// Whether anything arrived (the line is a success, not an explanation).
    pub copied: bool,
}

fn record_path(worktree_path: &str) -> Option<PathBuf> {
    store::root().map(|root| store::dir_for(&root, worktree_path).join("warm.json"))
}

/// Keep the state and announce it. Best effort: a copy that can't be recorded
/// is still a warm copy.
fn publish(state: &WarmState) {
    if let Some(path) = record_path(&state.worktree_path) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_vec(state) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }
    if let Some(app) = APP.get() {
        let _ = app.emit(EVENT, state.clone());
    }
}

/// Share the project's build into `worktree`, and each nested repository's
/// into its own copy inside it. Blocking; callers that make a copy for a
/// person to use go through [`warm_in_background`].
pub fn warm_copy(repo_root: &Path, worktree: &Path) -> aura_env::WarmReport {
    let worktree_path = worktree.to_string_lossy().into_owned();
    publish(&WarmState { worktree_path: worktree_path.clone(), phase: WarmPhase::Copying, line: None, copied: false });
    let report = warm_tree(repo_root, worktree);
    for left in report.notable() {
        eprintln!("[warm] {}: {} left out: {}", worktree_path, left.rel.display(), left.why.describe());
    }
    publish(&WarmState {
        worktree_path,
        phase: WarmPhase::Done,
        line: report.line(),
        copied: !report.copied.is_empty(),
    });
    report
}

/// The sharing itself, recorded nowhere: the project's folders, then each
/// nested repository's into the copy git made of it.
fn warm_tree(repo_root: &Path, worktree: &Path) -> aura_env::WarmReport {
    let mut report = aura_env::warm(repo_root, worktree);
    for nested in crate::nested_repos::detect_nested_repos(repo_root) {
        let copy = worktree.join(&nested.rel_path);
        // Only where the nested repository got a copy of its own.
        if copy.join(".git").exists() {
            report.absorb(Path::new(&nested.rel_path), aura_env::warm(Path::new(&nested.root), &copy));
        }
    }
    report
}

/// [`warm_copy`] on its own thread, then `then` with what it did — the setup
/// script, for a workspace, so setup finds the packages already there.
pub fn warm_in_background<F>(repo_root: &Path, worktree: &Path, then: F)
where
    F: FnOnce(aura_env::WarmReport) + Send + 'static,
{
    let (repo_root, worktree) = (repo_root.to_path_buf(), worktree.to_path_buf());
    let spawned = std::thread::Builder::new()
        .name("aura-warm-start".into())
        .spawn(move || then(warm_copy(&repo_root, &worktree)));
    if let Err(e) = spawned {
        eprintln!("[warm] couldn't start: {e}");
    }
}

/// A copy made for a person or an agent with nothing to run after it.
pub fn warm_detached(repo_root: &Path, worktree: &Path) {
    warm_in_background(repo_root, worktree, |_| {});
}

/// How a copy's build stands, for a chat that opens after it was announced.
#[tauri::command]
pub async fn workspace_warm_state(worktree_path: String) -> Result<Option<WarmState>, String> {
    Ok(crate::blocking::run(move || {
        let bytes = std::fs::read(record_path(&worktree_path)?).ok()?;
        serde_json::from_slice(&bytes).ok()
    })
    .await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_state_reads_the_way_the_chat_expects() {
        let state = WarmState {
            worktree_path: "/w".into(),
            phase: WarmPhase::Done,
            line: Some("Ready to build: copied your existing build in 2 s".into()),
            copied: true,
        };
        let json = serde_json::to_value(&state).unwrap();
        assert_eq!(json["worktreePath"], "/w");
        assert_eq!(json["phase"], "done");
        assert_eq!(json["copied"], true);
        let back: WarmState = serde_json::from_value(json).unwrap();
        assert_eq!(back, state);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_nested_repository_gets_its_own_build_too() {
        use std::process::Command;
        let git = |dir: &Path, args: &[&str]| {
            let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        let init = |dir: &Path, ignore: &str| {
            std::fs::create_dir_all(dir).unwrap();
            git(dir, &["init", "-q", "-b", "main"]);
            git(dir, &["config", "user.email", "t@t"]);
            git(dir, &["config", "user.name", "t"]);
            std::fs::write(dir.join(".gitignore"), ignore).unwrap();
            git(dir, &["add", "-A"]);
            git(dir, &["commit", "-q", "-m", "init"]);
        };
        let base = std::env::temp_dir().join(format!("aura-warm-start-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let outer = base.join("outer");
        init(&outer, "/target\ncloud/\n");
        init(&outer.join("cloud"), "/target\n");
        std::fs::create_dir_all(outer.join("target/debug")).unwrap();
        std::fs::write(outer.join("target/debug/app"), "outer build").unwrap();
        std::fs::create_dir_all(outer.join("cloud/target/debug")).unwrap();
        std::fs::write(outer.join("cloud/target/debug/server"), "cloud build").unwrap();

        let copy = base.join("copy");
        git(&outer, &["worktree", "add", "-q", "-b", "ws", copy.to_str().unwrap()]);
        crate::nested_repos::create_nested_worktrees(&outer, &copy, Some("ws"));

        let report = warm_tree(&outer, &copy);
        let mut copied: Vec<String> = report.copied.iter().map(|c| c.rel.display().to_string()).collect();
        copied.sort();
        assert_eq!(copied, vec!["cloud/target", "target"]);
        assert_eq!(std::fs::read_to_string(copy.join("cloud/target/debug/server")).unwrap(), "cloud build");
        let _ = std::fs::remove_dir_all(&base);
    }
}

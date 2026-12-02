//! Where check runs keep their queue and their answers.
//!
//! One directory per repository under `~/.aura/checks/`, outside the
//! repository itself: what is queued and what was found is this machine's
//! state, not the project's. Every file is replaced by rename, so a reader
//! sees the old content or the new, never half of either.
//!
//! - `plan.json`: edits waiting for a run, and the environment to run in.
//! - `running.json`: the run in progress, for `aura checks status`.
//! - `last.json`: what the last finished run found.
//! - `pending/<session>.json`: results not yet shown to that session.
//! - `state.lock` guards the plan and the pending files; `drain.lock` is held
//!   by the one process running this repository's checks.
//!
//! `~/.aura/checks/heavy.lock` is shared by every repository: builds take it,
//! so two never run at once on this machine.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::ident::Proc;
use super::select::Symbol;

/// The environment a run gets: what finding a toolchain needs, nothing else.
/// A hook's environment can hold tokens; a test run doesn't need them.
pub const ENV_KEPT: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "CARGO_BUILD_JOBS",
    "CARGO_TARGET_DIR",
    "RUSTC_WRAPPER",
    "VIRTUAL_ENV",
    "PYTHONPATH",
    "NODE_PATH",
    "BUN_INSTALL",
    "NVM_DIR",
    "DO_NOT_TRACK",
];

/// One edit waiting for its checks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edit {
    pub rel: String,
    pub symbols: Vec<Symbol>,
    pub session: String,
    pub at_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Plan {
    /// Goes up with every edit queued, so a run can tell that more arrived.
    pub generation: u64,
    pub edits: Vec<Edit>,
    pub env: Vec<(String, String)>,
}

/// A result waiting to be shown.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delivery {
    pub at_ms: u64,
    /// The symbols it is about; a newer result about the same ones replaces it.
    pub covers: Vec<String>,
    pub text: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Running {
    /// The drainer doing the run. `None` if it couldn't be looked up, and
    /// then nothing this record names is ever signalled.
    pub drainer: Option<Proc>,
    /// The leader of the run's own process group (its pid is the group's
    /// id), so a later drainer can end the run if this one died without
    /// doing so, after checking that the pid still names that leader.
    pub leader: Option<Proc>,
    pub started_ms: u64,
    /// The run's own time limit: past it (and a margin) the run would have
    /// been stopped, so a record that old is only cleared.
    pub timeout_ms: u64,
    pub runner: String,
    pub covers: Vec<String>,
    pub tests: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Last {
    pub finished_ms: u64,
    pub duration_ms: u64,
    pub peak_mb: u64,
    pub edits: usize,
    pub tests: usize,
    pub passed: usize,
    pub failed: usize,
    /// Runs cut short because the files they tested changed again.
    pub superseded: u32,
    pub text: String,
}

pub struct Store {
    pub dir: PathBuf,
}

impl Store {
    /// The store for the repository at `root`, under `$HOME/.aura/checks`.
    pub fn for_repo(root: &Path) -> Option<Store> {
        let base = base_dir()?;
        let canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let name = canon.file_name().and_then(|n| n.to_str()).unwrap_or("repo");
        let name: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
        let hash = hex::encode(Sha256::digest(canon.to_string_lossy().as_bytes()));
        Some(Store { dir: base.join(format!("{name}-{}", &hash[..12])) })
    }

    pub fn at(dir: PathBuf) -> Store {
        Store { dir }
    }

    fn ensure(&self) -> io::Result<()> {
        private_dir(&self.dir)?;
        private_dir(&self.dir.join("pending"))
    }

    fn state_lock(&self) -> io::Result<File> {
        self.ensure()?;
        let f = lock_file(&self.dir.join("state.lock"))?;
        f.lock()?;
        Ok(f)
    }

    /// Held for as long as this process runs the repository's checks. `None`
    /// when another process already does.
    pub fn try_drain_lock(&self) -> io::Result<Option<File>> {
        self.ensure()?;
        let f = lock_file(&self.dir.join("drain.lock"))?;
        match f.try_lock() {
            Ok(()) => Ok(Some(f)),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
    }

    /// Add an edit to the queue; the newest environment wins.
    pub fn queue(&self, edit: Edit, env: Vec<(String, String)>) -> io::Result<u64> {
        let _lock = self.state_lock()?;
        let mut plan: Plan = read_json(&self.dir.join("plan.json")).unwrap_or_default();
        plan.generation += 1;
        plan.edits.push(edit);
        plan.env = env;
        write_json(&self.dir.join("plan.json"), &plan)?;
        Ok(plan.generation)
    }

    /// Everything queued, leaving the queue empty.
    pub fn take(&self) -> io::Result<Plan> {
        let _lock = self.state_lock()?;
        let plan: Plan = read_json(&self.dir.join("plan.json")).unwrap_or_default();
        let left = Plan { generation: plan.generation, edits: Vec::new(), env: plan.env.clone() };
        write_json(&self.dir.join("plan.json"), &left)?;
        Ok(plan)
    }

    /// The queue as it stands, without taking it.
    pub fn peek(&self) -> Plan {
        read_json(&self.dir.join("plan.json")).unwrap_or_default()
    }

    /// Leave `delivery` for each session. An older result about the same
    /// symbols (or fewer) is dropped: it describes code that has changed.
    pub fn deliver(&self, sessions: &BTreeSet<String>, delivery: &Delivery) -> io::Result<()> {
        let _lock = self.state_lock()?;
        let covers: BTreeSet<&String> = delivery.covers.iter().collect();
        for session in sessions {
            let path = self.pending_path(session);
            let mut waiting: Vec<Delivery> = read_json(&path).unwrap_or_default();
            waiting.retain(|d| !d.covers.iter().all(|c| covers.contains(c)));
            waiting.push(delivery.clone());
            write_json(&path, &waiting)?;
        }
        Ok(())
    }

    /// Results waiting for `session`, oldest first; they are gone afterwards.
    pub fn collect(&self, session: &str) -> Vec<Delivery> {
        let path = self.pending_path(session);
        if !path.exists() {
            return Vec::new();
        }
        let Ok(_lock) = self.state_lock() else { return Vec::new() };
        let waiting: Vec<Delivery> = read_json(&path).unwrap_or_default();
        let _ = std::fs::remove_file(&path);
        waiting
    }

    /// How many results wait, across sessions.
    pub fn waiting(&self) -> usize {
        let Ok(dir) = std::fs::read_dir(self.dir.join("pending")) else { return 0 };
        dir.flatten().filter_map(|e| read_json::<Vec<Delivery>>(&e.path())).map(|v| v.len()).sum()
    }

    fn pending_path(&self, session: &str) -> PathBuf {
        let id = hex::encode(Sha256::digest(session.as_bytes()));
        self.dir.join("pending").join(format!("{}.json", &id[..16]))
    }

    pub fn running(&self) -> Option<Running> {
        read_json(&self.dir.join("running.json"))
    }

    pub fn set_running(&self, running: Option<&Running>) {
        let path = self.dir.join("running.json");
        match running {
            Some(r) => {
                let _ = self.ensure().and_then(|_| write_json(&path, r));
            }
            None => {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    pub fn last(&self) -> Option<Last> {
        read_json(&self.dir.join("last.json"))
    }

    pub fn set_last(&self, last: &Last) {
        let _ = self.ensure().and_then(|_| write_json(&self.dir.join("last.json"), last));
    }
}

/// `$HOME/.aura/checks`.
pub fn base_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    Some(PathBuf::from(home).join(".aura").join("checks"))
}

/// The machine-wide turn for builds, waited for until `deadline`.
pub fn heavy_turn(deadline: Instant) -> io::Result<Option<File>> {
    let base = base_dir().ok_or_else(|| io::Error::other("no home directory"))?;
    private_dir(&base)?;
    let f = lock_file(&base.join("heavy.lock"))?;
    loop {
        match f.try_lock() {
            Ok(()) => return Ok(Some(f)),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The variables in [`ENV_KEPT`] that this process has.
pub fn kept_env() -> Vec<(String, String)> {
    ENV_KEPT.iter().filter_map(|k| std::env::var(k).ok().map(|v| (k.to_string(), v))).collect()
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn private_dir(dir: &Path) -> io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec(value)?)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(rel: &str, name: &str, session: &str) -> Edit {
        let symbols = vec![Symbol { rel: rel.into(), name: name.into(), container: None, test: false }];
        Edit { rel: rel.into(), symbols, session: session.into(), at_ms: now_ms() }
    }

    #[test]
    fn edits_queue_up_and_are_taken_together() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::at(dir.path().join("r"));
        assert_eq!(s.queue(edit("a.rs", "f", "s1"), vec![("PATH".into(), "/bin".into())]).unwrap(), 1);
        assert_eq!(s.queue(edit("a.rs", "g", "s2"), vec![("PATH".into(), "/usr/bin".into())]).unwrap(), 2);
        let plan = s.take().unwrap();
        assert_eq!(plan.edits.len(), 2);
        assert_eq!(plan.env, vec![("PATH".to_string(), "/usr/bin".to_string())]);
        let after = s.peek();
        assert!(after.edits.is_empty());
        assert_eq!(after.generation, 2, "the count keeps going");
    }

    #[test]
    fn results_wait_per_session_and_newer_ones_replace_older() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::at(dir.path().join("r"));
        let d = |covers: &[&str], text: &str| Delivery { at_ms: 1, covers: covers.iter().map(|c| c.to_string()).collect(), text: text.into() };
        let both: BTreeSet<String> = ["s1".to_string(), "s2".to_string()].into();
        s.deliver(&both, &d(&["login"], "old")).unwrap();
        s.deliver(&both, &d(&["logout"], "other")).unwrap();
        s.deliver(&["s1".to_string()].into(), &d(&["login", "logout"], "new")).unwrap();
        assert_eq!(s.waiting(), 3);
        let s1: Vec<String> = s.collect("s1").into_iter().map(|d| d.text).collect();
        assert_eq!(s1, vec!["new"]);
        assert!(s.collect("s1").is_empty(), "shown once");
        let s2: Vec<String> = s.collect("s2").into_iter().map(|d| d.text).collect();
        assert_eq!(s2, vec!["old", "other"]);
    }

    #[test]
    fn one_drainer_per_repository() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::at(dir.path().join("r"));
        let first = s.try_drain_lock().unwrap();
        assert!(first.is_some());
        assert!(s.try_drain_lock().unwrap().is_none());
        drop(first);
        assert!(s.try_drain_lock().unwrap().is_some());
    }

    #[test]
    fn repositories_get_their_own_directory() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let (Some(x), Some(y)) = (Store::for_repo(a.path()), Store::for_repo(b.path())) else { return };
        assert_ne!(x.dir, y.dir);
        assert!(x.dir.parent().unwrap().ends_with(".aura/checks"));
    }
}

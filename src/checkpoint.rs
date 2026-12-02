use git2::{Repository, Signature};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Resolve the real `.git` directory, honouring worktrees where `.git`
/// is a file pointer rather than a directory. Falls back to a literal
/// `.git` path if we can't open the repo (e.g. aura invoked outside a
/// repo — the subsequent write will fail loudly with a git error, which
/// is the correct behaviour).
fn git_dir() -> PathBuf {
    Repository::open(".")
        .map(|r| r.path().to_path_buf())
        .unwrap_or_else(|_| PathBuf::from(".git"))
}

use crate::models::AstNode;
use crate::savepoint::{self, Manifest, SaveMeta, SavePoint};
use crate::savepoint::read::Budget;

#[cfg(test)]
#[path = "checkpoint_anchor_tests.rs"]
mod checkpoint_anchor_tests;

#[derive(Serialize, Deserialize, Clone)]
pub struct CheckpointData {
    pub id: String,
    pub agent_id: String,
    pub intent: String,
    pub ast_nodes: Vec<AstNode>,
    /// When this checkpoint was written. **Milliseconds** since the epoch —
    /// read it through [`CheckpointData::written_at_ms`] rather than directly,
    /// because notes on disk are not all in the same unit: `aura init` wrote
    /// its baseline checkpoint in seconds while every other writer used
    /// milliseconds, so a repo initialised before that was fixed still has
    /// both. Comparing a seconds value against a milliseconds clock silently
    /// saturates to zero, which is how "graph is 0 seconds old" ended up on
    /// every atlas and every deletion-impact confidence score.
    pub timestamp: u64,
    #[serde(default)]
    pub intent_vector: Option<Vec<f32>>,
    /// Which embedding model produced `intent_vector` (W1). Vectors from
    /// different models live in different spaces — `aura ask` only compares
    /// same-model. Additive: old checkpoints deserialize with `None`.
    #[serde(default)]
    pub intent_vector_model: Option<String>,
    #[serde(default)]
    pub env_fingerprint: Option<String>,
    /// Content address of every file whose nodes are in `ast_nodes`, keyed by
    /// the same `file_path` those nodes carry. The value is a git blob OID —
    /// an exact content hash — so the next capture can tell, without reading a
    /// byte of source, which files are unchanged and reuse their nodes instead
    /// of re-parsing them.
    ///
    /// Additive and self-healing: a checkpoint written before this field
    /// deserializes with an empty map, which simply means "nothing to reuse"
    /// and costs one full parse.
    #[serde(default)]
    pub file_oids: std::collections::HashMap<String, String>,
    /// Canonical scope manifest (AUDIT-CAP-01) — repo/checkout/session this
    /// checkpoint belongs to. Old checkpoints deserialize with `None`.
    #[serde(default)]
    pub scope: Option<serde_json::Value>,
}

impl CheckpointData {
    /// Any epoch value below this is too small to be milliseconds — it would
    /// put the checkpoint before 2001 — so it is a legacy seconds value.
    /// Milliseconds stay above it until the year 33658.
    const MILLIS_FLOOR: u64 = 1_000_000_000_000;

    /// When this checkpoint was written, in milliseconds since the epoch,
    /// with legacy seconds-valued checkpoints converted.
    pub fn written_at_ms(&self) -> u64 {
        Self::millis_from(self.timestamp)
    }

    /// [`Self::written_at_ms`] for a stored timestamp on its own — for readers
    /// that take a note's header without building the checkpoint.
    pub fn millis_from(timestamp: u64) -> u64 {
        if timestamp < Self::MILLIS_FLOOR {
            timestamp.saturating_mul(1000)
        } else {
            timestamp
        }
    }

    /// How long ago this checkpoint was written, in seconds. A checkpoint
    /// stamped in the future (clock skew, or a note fetched from a machine
    /// running ahead) reads as 0 rather than wrapping.
    pub fn age_secs(&self) -> u64 {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        now_ms.saturating_sub(self.written_at_ms()) / 1000
    }
}

/// A durable file-level snapshot stored on disk in .aura/snapshots/
/// This survives regardless of git state — even if no commit exists.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct FileSnapshot {
    pub file_path: String,
    pub content: String,
    pub timestamp: u64,
    pub trigger: String,  // "mcp_edit", "watcher", "pre_commit", "manual"
    pub agent_id: String,
}

pub struct SnapshotStore;

impl SnapshotStore {
    const SNAPSHOT_DIR: &'static str = ".aura/snapshots";
    const MAX_SNAPSHOTS_PER_FILE: usize = 50;
    const MAX_TOTAL_SNAPSHOTS: usize = 500;

    /// Ensure the snapshot directory exists
    fn ensure_dir() {
        let _ = fs::create_dir_all(Self::SNAPSHOT_DIR);
    }

    /// Take a durable snapshot of a file before it gets modified.
    /// Returns the snapshot ID (filename) on success.
    pub fn snapshot_file(file_path: &str, trigger: &str, agent_id: &str) -> Result<String, String> {
        Self::ensure_dir();

        let content = fs::read_to_string(file_path)
            .map_err(|e| format!("Cannot snapshot {}: {}", file_path, e))?;

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        let snapshot = FileSnapshot {
            file_path: file_path.to_string(),
            content,
            timestamp,
            trigger: trigger.to_string(),
            agent_id: agent_id.to_string(),
        };

        // Filename: sanitized_path__timestamp.json
        let safe_name = file_path.replace('/', "__").replace('\\', "__");
        let filename = format!("{}__{}.json", safe_name, timestamp);
        let snap_path = format!("{}/{}", Self::SNAPSHOT_DIR, filename);

        let json = serde_json::to_string(&snapshot)
            .map_err(|e| format!("Serialize error: {}", e))?;

        // Atomic write
        let tmp_path = format!("{}.tmp", snap_path);
        fs::write(&tmp_path, &json).map_err(|e| format!("Write error: {}", e))?;
        fs::rename(&tmp_path, &snap_path).map_err(|e| format!("Rename error: {}", e))?;

        // Prune old snapshots for this file
        Self::prune_file_snapshots(file_path);

        // Best-effort cloud push (async, never blocks)
        let config = crate::config::ConfigManager::load();
        if config.sync_enabled && config.cloud_api_token.is_some() {
            use sha2::{Digest, Sha256};
            let mut hasher = Sha256::new();
            hasher.update(snapshot.content.as_bytes());
            let sha = format!("{:x}", hasher.finalize());
            let size = snapshot.content.len() as u64;
            let repo_full = git2::Repository::open(".").ok()
                .and_then(|r| r.find_remote("origin").ok().and_then(|rem| rem.url().map(String::from)));
            crate::sync::GlobalSync::push_snapshot(
                &snapshot.file_path,
                &sha,
                size,
                &snapshot.trigger,
                &snapshot.agent_id,
                repo_full.as_deref(),
            );
        }

        Ok(filename)
    }

    /// Snapshot a file that lives OUTSIDE the current working tree — e.g. inside
    /// a throwaway loop worktree that's about to be discarded — into a chosen
    /// repo's `.aura/snapshots/`. Reads `source` (any readable path) and writes
    /// the durable snapshot under `repo_root/.aura/snapshots/`, keyed by
    /// `logical_path` (the repo-relative path to recover to). Unlike
    /// [`Self::snapshot_file`], the read source and the write destination are
    /// decoupled, so a recovery snapshot survives the source worktree's deletion.
    /// Local-first: no cloud push (recovery is on this machine).
    pub fn snapshot_external(
        repo_root: &Path,
        source: &Path,
        logical_path: &str,
        trigger: &str,
        agent_id: &str,
    ) -> Result<String, String> {
        let dir = repo_root.join(".aura").join("snapshots");
        fs::create_dir_all(&dir)
            .map_err(|e| format!("Cannot create snapshot dir: {}", e))?;

        let content = fs::read_to_string(source)
            .map_err(|e| format!("Cannot snapshot {}: {}", source.display(), e))?;

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        let snapshot = FileSnapshot {
            file_path: logical_path.to_string(),
            content,
            timestamp,
            trigger: trigger.to_string(),
            agent_id: agent_id.to_string(),
        };

        let safe_name = logical_path.replace('/', "__").replace('\\', "__");
        let filename = format!("{}__{}.json", safe_name, timestamp);
        let snap_path = dir.join(&filename);

        let json = serde_json::to_string(&snapshot)
            .map_err(|e| format!("Serialize error: {}", e))?;
        let tmp_path = dir.join(format!("{}.tmp", filename));
        fs::write(&tmp_path, &json).map_err(|e| format!("Write error: {}", e))?;
        fs::rename(&tmp_path, &snap_path).map_err(|e| format!("Rename error: {}", e))?;

        Ok(filename)
    }

    /// Collect every on-disk snapshot whose stored `file_path` is exactly
    /// `file_path`, paired with its path so callers can prune by real time.
    ///
    /// The sanitized filename is only a cheap prefix pre-filter — it is NOT
    /// authoritative, because one file's sanitized name can be a prefix of
    /// another's: `src/index.ts` → `src__index.ts` is a prefix of
    /// `src__index.tsx__<ts>.json`, and `a` → `a__` is a prefix of `a/b`'s
    /// `a__b__<ts>.json`. Requiring the trailing `__` separator drops the
    /// first case, and confirming the deserialized `file_path` drops the
    /// second. Matching on the filename alone (as this used to) meant a
    /// sibling's snapshots were pulled into a file's set — so a query
    /// returned the wrong file's history and a prune deleted it.
    fn snapshots_of(file_path: &str) -> Vec<(PathBuf, FileSnapshot)> {
        let safe_prefix = format!("{}__", file_path.replace('/', "__").replace('\\', "__"));
        let mut out = Vec::new();
        if let Ok(entries) = fs::read_dir(Self::SNAPSHOT_DIR) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.ends_with(".json") || !name.starts_with(&safe_prefix) {
                    continue;
                }
                if let Ok(content) = fs::read_to_string(entry.path()) {
                    if let Ok(snap) = serde_json::from_str::<FileSnapshot>(&content) {
                        if snap.file_path == file_path {
                            out.push((entry.path(), snap));
                        }
                    }
                }
            }
        }
        out
    }

    /// Get all snapshots for a specific file, sorted newest first
    pub fn get_snapshots_for_file(file_path: &str) -> Vec<FileSnapshot> {
        Self::ensure_dir();
        let mut snapshots: Vec<FileSnapshot> =
            Self::snapshots_of(file_path).into_iter().map(|(_, s)| s).collect();
        snapshots.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
        snapshots
    }

    /// Get all snapshots across all files, sorted newest first
    pub fn get_all_snapshots() -> Vec<FileSnapshot> {
        Self::ensure_dir();
        let mut snapshots = Vec::new();

        if let Ok(entries) = fs::read_dir(Self::SNAPSHOT_DIR) {
            for entry in entries.flatten() {
                if entry.path().extension().map(|e| e == "json").unwrap_or(false) {
                    if let Ok(content) = fs::read_to_string(entry.path()) {
                        if let Ok(snap) = serde_json::from_str::<FileSnapshot>(&content) {
                            snapshots.push(snap);
                        }
                    }
                }
            }
        }

        snapshots.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
        snapshots
    }

    /// Find the most recent snapshot of a file that contains a specific function/identifier
    pub fn find_snapshot_with_node(file_path: &str, identifier: &str) -> Option<FileSnapshot> {
        let snapshots = Self::get_snapshots_for_file(file_path);
        for snap in snapshots {
            // Quick check: does the snapshot content contain the identifier?
            if snap.content.contains(identifier) {
                return Some(snap);
            }
        }
        None
    }

    /// Prune old snapshots for a file, keeping only MAX_SNAPSHOTS_PER_FILE
    fn prune_file_snapshots(file_path: &str) {
        let mut entries = Self::snapshots_of(file_path);

        if entries.len() > Self::MAX_SNAPSHOTS_PER_FILE {
            // Oldest first by the snapshot's own timestamp. Sorting by
            // filename (as this used to) is wrong: `a.rs__2.json` sorts after
            // `a.rs__10.json` lexicographically, so the string order does not
            // track time, and deleting from the front dropped the wrong rows.
            entries.sort_by_key(|(_, snap)| snap.timestamp);
            let to_remove = entries.len() - Self::MAX_SNAPSHOTS_PER_FILE;
            for (path, _) in entries.iter().take(to_remove) {
                let _ = fs::remove_file(path);
            }
        }
    }

    /// Global prune to keep total snapshots under MAX_TOTAL_SNAPSHOTS
    pub fn prune_global() {
        let mut entries: Vec<(PathBuf, u64)> = Vec::new();

        if let Ok(dir) = fs::read_dir(Self::SNAPSHOT_DIR) {
            for entry in dir.flatten() {
                let path = entry.path();
                if path.extension().map(|e| e == "json").unwrap_or(false) {
                    if let Ok(content) = fs::read_to_string(&path) {
                        if let Ok(snap) = serde_json::from_str::<FileSnapshot>(&content) {
                            entries.push((path, snap.timestamp));
                        }
                    }
                }
            }
        }

        if entries.len() > Self::MAX_TOTAL_SNAPSHOTS {
            // Globally oldest first, by timestamp — never by filename, whose
            // lexicographic order would drop the alphabetically-earliest
            // filenames instead of the actually-oldest snapshots.
            entries.sort_by_key(|(_, ts)| *ts);
            let to_remove = entries.len() - Self::MAX_TOTAL_SNAPSHOTS;
            for (path, _) in entries.iter().take(to_remove) {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// What a size-capped read of the newest checkpoint found
/// ([`CheckpointStore::latest_checkpoint_capped`]).
pub enum CappedCheckpoint {
    /// The newest checkpoint, read in full because its note fit the cap.
    Loaded(CheckpointData),
    /// The newest checkpoint's note is larger than the cap and was left
    /// unread. `bytes` is the note's stored (uncompressed) size.
    TooLarge { bytes: u64 },
    /// The write log holds no readable checkpoint.
    Missing,
}

/// Names the checkpoint rather than printing it: a loaded one can hold millions
/// of nodes.
impl std::fmt::Debug for CappedCheckpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CappedCheckpoint::Loaded(cp) => write!(
                f,
                "Loaded {{ id: {:?}, ast_nodes: {} }}",
                cp.id,
                cp.ast_nodes.len()
            ),
            CappedCheckpoint::TooLarge { bytes } => write!(f, "TooLarge {{ bytes: {bytes} }}"),
            CappedCheckpoint::Missing => write!(f, "Missing"),
        }
    }
}


/// A staged save point written as a note blob, not yet attached.
pub struct Staged {
    pub header: crate::checkpoint_stream::CheckpointHeader,
    /// The manifest blob that becomes the note.
    pub blob: git2::Oid,
    /// Its pieces commit, linked into the notes ref's history on attach.
    pub link: git2::Oid,
}

#[cfg(test)]
/// Read the note in `blob` as a whole checkpoint, whichever form it is in.
fn read_note(repo: &Repository, blob: git2::Oid) -> Option<CheckpointData> {
    SavePoint::open(repo, blob).ok()?.load(&Budget::unlimited()).ok()
}

pub struct CheckpointStore;

impl CheckpointStore {
    pub const NOTES_REF: &'static str = "refs/notes/aura";

    /// Version stamp carried in every `file_oids` value.
    ///
    /// The cache says "this file's bytes are unchanged, so its AST is
    /// unchanged" — which is only true while the parser produces the same nodes
    /// for the same bytes. Bump this whenever the grammar set, the node shape or
    /// the hashing changes, and every cached entry stops matching, so the next
    /// capture re-parses from source instead of trusting a stale AST.
    // Version 3 refreshes is_stub, including markers nested in executable expressions.
    ///
    /// 4: a save point holds the indexed bytes. Version 3 parsed the working
    /// copy, so its pieces can hold text that was never committed and must
    /// not be reused.
    pub const AST_CACHE_VERSION: u32 = 4;

    /// Build a `file_oids` value from a git blob OID.
    ///
    /// The OID is an exact content hash, so two files with the same key have
    /// byte-identical contents; the version prefix makes the key also mean "and
    /// this parser would produce the same nodes for it".
    pub fn content_key(blob_oid: &str) -> String {
        format!("v{}:{}", Self::AST_CACHE_VERSION, blob_oid)
    }

    /// A whole checkpoint staged by a capture from before save points.
    fn staged_path() -> PathBuf {
        git_dir().join("AURA_CTX.json")
    }

    /// The staged save point: a manifest whose pieces are already in the
    /// object store. A different name from the legacy file on purpose — an
    /// older `persist-checkpoint` looks only at that one, so it can never
    /// attach a manifest without the link that keeps its pieces alive.
    fn save_point_path() -> PathBuf {
        git_dir().join("AURA_SAVEPOINT.json")
    }

    /// The staged file to persist — the newer of the two when both are
    /// there, which only happens when two builds take turns.
    fn staged_file() -> Option<(PathBuf, bool)> {
        Self::staged_file_in(&git_dir())
    }

    /// [`Self::staged_file`] in the git directory `git_dir`.
    fn staged_file_in(git_dir: &Path) -> Option<(PathBuf, bool)> {
        let modified = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok();
        let manifest = git_dir.join("AURA_SAVEPOINT.json");
        let legacy = git_dir.join("AURA_CTX.json");
        match (modified(&manifest), modified(&legacy)) {
            (Some(m), Some(l)) if l > m => Some((legacy, false)),
            (Some(_), _) => Some((manifest, true)),
            (None, Some(_)) => Some((legacy, false)),
            (None, None) => None,
        }
    }

    /// Stage a captured save point for the post-commit hook to attach.
    /// Written beside the real file and renamed over it, so a reader never
    /// sees half a manifest.
    pub fn stage_save_point(manifest: &Manifest) -> Result<(), Box<dyn std::error::Error>> {
        let path = Self::save_point_path();
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, manifest.to_vec()?)?;
        fs::rename(&tmp, &path)?;
        // Anything an older capture staged is superseded by this one.
        let _ = fs::remove_file(Self::staged_path());
        Ok(())
    }

    /// Stage a whole checkpoint: it is cut into pieces first, so what is
    /// staged is a save point like any other.
    pub fn stage_checkpoint(repo: &Repository, data: &CheckpointData) -> Result<(), Box<dyn std::error::Error>> {
        let pieces = savepoint::legacy::pieces_of(repo, data)?;
        Self::stage_save_point(&Manifest::new(SaveMeta::of(data), pieces))
    }

    /// The staged checkpoint's id, read from the first bytes of the file.
    pub fn staged_id() -> Option<String> {
        Self::staged_id_in(&git_dir())
    }

    /// The id staged in the git directory `git_dir`: a staged save point's,
    /// or a whole checkpoint's staged by an older capture.
    pub fn staged_id_in(git_dir: &Path) -> Option<String> {
        let (path, _) = Self::staged_file_in(git_dir)?;
        let file = fs::File::open(path).ok()?;
        crate::checkpoint_stream::id_from_reader(io::BufReader::with_capacity(8 * 1024, file))
    }

    /// The staged save point as a note blob, ready to attach. A whole
    /// checkpoint staged by an older capture is cut into pieces on the way,
    /// one file's nodes at a time. `None` when nothing is staged.
    ///
    /// The pieces commit must already be in this repository: a manifest is
    /// never attached naming pieces that are not there.
    pub fn staged_blob(repo: &Repository) -> Result<Option<Staged>, Box<dyn std::error::Error>> {
        let Some((path, is_manifest)) = Self::staged_file() else { return Ok(None) };
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let manifest = if is_manifest {
            Manifest::from_slice(&bytes)?
        } else {
            let (meta, pieces) = savepoint::legacy::pieces_of_note(repo, &bytes)?;
            Manifest::new(meta, pieces)
        };
        drop(bytes);
        Ok(Some(Self::manifest_blob(repo, &manifest)?))
    }

    /// Write `manifest` as a note blob, once its pieces commit is confirmed
    /// to be in the object store.
    fn manifest_blob(repo: &Repository, manifest: &Manifest) -> Result<Staged, Box<dyn std::error::Error>> {
        let link = manifest.pieces_commit()?;
        if let Err(e) = repo.find_commit(link) {
            return Err(format!("the save point's pieces ({link}) are not in this repository: {e}").into());
        }
        let blob = repo.blob(&manifest.to_vec()?)?;
        Ok(Staged { header: manifest.header(), blob, link })
    }

    /// Attach a staged save point as HEAD's note, linking its pieces into
    /// the notes ref's history. `None` when there is no HEAD commit yet to
    /// attach it to.
    pub fn note_on_head(repo: &Repository, staged: &Staged) -> Result<Option<git2::Oid>, Box<dyn std::error::Error>> {
        let head = match repo.head().and_then(|r| r.peel_to_commit()) {
            Ok(c) => c,
            Err(_) => return Ok(None),
        };
        let sig = Signature::now("Aura Agent", "ai@aura.vcs")?;
        let at = crate::checkpoint_stream::write_note_blob_linked(
            repo,
            Self::NOTES_REF,
            head.id(),
            staged.blob,
            &sig,
            Some(staged.link),
        )?;
        Ok(Some(at))
    }

    /// Clean up the staged checkpoint, in either form.
    pub fn cleanup_staged() {
        let _ = fs::remove_file(Self::save_point_path());
        let _ = fs::remove_file(Self::staged_path());
    }

    /// Persist the staged checkpoint permanently into Git Notes attached to
    /// the current HEAD. The staged file stays when there is no HEAD to attach
    /// it to — it is then the only record of the checkpoint.
    pub fn commit_staged(repo: &Repository) -> Result<(), Box<dyn std::error::Error>> {
        let Some(staged) = Self::staged_blob(repo)? else {
            return Ok(()); // Nothing to commit
        };
        if Self::note_on_head(repo, &staged)?.is_some() {
            Self::cleanup_staged();
        }
        Ok(())
    }

    /// Attach a semantic checkpoint as a Git Note to a specific commit.
    ///
    /// The checkpoint is cut into pieces — one per file, stored once however
    /// many save points share it — and the note is the small manifest that
    /// names them. Overwrites any note already on this commit, as before.
    pub fn add_note(repo: &Repository, commit: &git2::Commit, data: &CheckpointData) -> Result<(), Box<dyn std::error::Error>> {
        let pieces = savepoint::legacy::pieces_of(repo, data)?;
        let staged = Self::manifest_blob(repo, &Manifest::new(SaveMeta::of(data), pieces))?;
        let signature = Signature::now("Aura Agent", "ai@aura.vcs")?;
        crate::checkpoint_stream::write_note_blob_linked(
            repo,
            Self::NOTES_REF,
            commit.id(),
            staged.blob,
            &signature,
            Some(staged.link),
        )?;
        Ok(())
    }

    /// Commit directly (used by daemon). In the Notes architecture, we attach to current HEAD.
    pub fn commit_direct(repo: &Repository, data: &CheckpointData) -> Result<(), Box<dyn std::error::Error>> {
        if let Ok(head) = repo.head().and_then(|r| r.peel_to_commit()) {
            Self::add_note(repo, &head, data)?;
        }
        Ok(())
    }

    /// Retrieve all checkpoints from the repository by scanning Git Notes.
    ///
    /// Kept for tests only, with the other readers that build whole
    /// checkpoints in memory: every command reads through a save point, a
    /// file at a time, or walks the newest notes within a budget.
    #[cfg(test)]
    pub fn get_all_checkpoints(repo: &Repository) -> Result<Vec<CheckpointData>, Box<dyn std::error::Error>> {
        let mut checkpoints = Vec::new();
        
        // Notes in Git are stored in a tree where filenames are OIDs.
        // We find the 'refs/notes/aura' reference and walk its tree.
        let notes_ref = match repo.find_reference(Self::NOTES_REF) {
            Ok(r) => r,
            Err(_) => return Ok(checkpoints), // No notes yet
        };

        let commit = notes_ref.peel_to_commit()?;
        let tree = commit.tree()?;

        // Recursively walk the tree to find all note blobs
        self::walk_notes_tree(repo, &tree, &mut checkpoints)?;
        
        // Sort by timestamp descending
        // Through the accessor, not the raw field: notes written before the
        // unit was made uniform are in seconds, and comparing those against
        // milliseconds sorts every legacy checkpoint to the bottom regardless
        // of when it was actually written.
        checkpoints.sort_by(|a, b| b.written_at_ms().cmp(&a.written_at_ms()));
        Ok(checkpoints)
    }

    /// How far back down the notes ref's own history to look for the last note
    /// that was written, before giving up and reading everything. Any commit on
    /// that ref that touches a note ends the search, so this only ever advances
    /// past commits that changed nothing we can read — the bound exists so a
    /// corrupt or foreign notes ref cannot turn into an unbounded walk.
    const WRITE_LOG_LOOKBACK: usize = 128;

    #[cfg(test)]
    /// The most recently written checkpoint.
    ///
    /// Equivalent to `get_all_checkpoints(repo)?.into_iter().next()`, without
    /// its cost. That call inflates and deserializes every note — on this repo,
    /// 423 notes totalling 4.4 GB, about 14 seconds — to build a `Vec` that the
    /// caller then throws away except for its first element.
    ///
    /// The shortcut is that `refs/notes/aura` is its own write log: every
    /// `add_note` appends a commit to it, so the newest commit on that ref names
    /// the note that was written last. Walk back to the first commit that
    /// touched a note and read only that one.
    ///
    /// Two properties worth stating, because they are what make this equivalent
    /// rather than merely similar:
    ///
    ///   - It orders by when a checkpoint was *written*, which is what
    ///     `CheckpointData::timestamp` records — it is stamped from the clock
    ///     immediately before the note is added. Ordering by the annotated
    ///     commit's date would not be the same thing: checkpoints are attached
    ///     to HEAD, and HEAD is routinely days older than the checkpoint, so in
    ///     a repo with several worktrees the newest commit carrying a note is
    ///     often not the one whose checkpoint was written last.
    ///   - A note that is overwritten counts as a write, which is correct:
    ///     re-checkpointing the same commit does produce the newest checkpoint.
    ///
    /// Falls back to the full scan if the write log yields nothing readable, so
    /// a repo whose notes ref was rebuilt by other tooling still gets an answer.
    pub fn latest_checkpoint(
        repo: &Repository,
    ) -> Result<Option<CheckpointData>, Box<dyn std::error::Error>> {
        Ok(Self::latest_checkpoints(repo, 1)?.into_iter().next())
    }

    #[cfg(test)]
    /// The newest `limit` checkpoints, newest first, without reading the rest.
    ///
    /// Almost every caller wants a bounded prefix — the latest one for a status
    /// line, ten for a history listing, a handful to assemble context — and
    /// getting it through `get_all_checkpoints` costs the whole store. On this
    /// repo that is 423 notes, 4.7 GB and 2.9 million AST nodes; the ten newest
    /// are a few megabytes, because a checkpoint is only large on the runs that
    /// captured a large tree.
    ///
    /// Returns fewer than `limit` when the store holds fewer — that is a
    /// complete answer, not a truncated one. Falls back to the full scan only
    /// when the write log yields nothing at all.
    pub fn latest_checkpoints(
        repo: &Repository,
        limit: usize,
    ) -> Result<Vec<CheckpointData>, Box<dyn std::error::Error>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let found = Self::from_write_log(repo, limit);
        if !found.is_empty() {
            return Ok(found);
        }
        Ok(Self::get_all_checkpoints(repo)?
            .into_iter()
            .take(limit)
            .collect())
    }

    /// How many checkpoints the store holds, without reading any of them.
    ///
    /// A note's existence is a tree entry; the megabytes are in the blob it
    /// points at, and counting never needs them.
    pub fn count(repo: &Repository) -> usize {
        match repo.notes(Some(Self::NOTES_REF)) {
            Ok(notes) => notes.count(),
            Err(_) => 0,
        }
    }

    #[cfg(test)]
    /// Walk `refs/notes/aura` backwards, newest first, reading the notes each
    /// commit touched until `limit` distinct checkpoints have been collected.
    ///
    /// Empty means the write log could not answer — no such ref, or nothing
    /// readable within [`Self::WRITE_LOG_LOOKBACK`] consecutive commits that
    /// changed no note we can parse. The bound counts *barren* commits rather
    /// than steps, so a long history does not cut the walk short while it is
    /// still producing checkpoints, and a corrupt or foreign notes ref still
    /// cannot turn into an unbounded walk.
    fn from_write_log(repo: &Repository, limit: usize) -> Vec<CheckpointData> {
        Self::write_log_prefix(repo, limit, |blob| read_note(repo, blob), |cp| (cp.id.clone(), cp.written_at_ms()))
    }

    /// The newest `limit` checkpoints' headers, newest first — id, agent,
    /// intent, time and node count, with no node read. Every note's header is
    /// read when the write log cannot answer, one note at a time.
    pub fn latest_headers(repo: &Repository, limit: usize) -> Vec<crate::checkpoint_stream::CheckpointHeader> {
        use crate::checkpoint_stream::CheckpointHeader;
        if limit == 0 {
            return Vec::new();
        }
        let header = |blob: git2::Oid| SavePoint::open(repo, blob).ok()?.header().ok();
        let found = Self::write_log_prefix(repo, limit, header, |h: &CheckpointHeader| (h.id.clone(), h.written_at_ms()));
        if !found.is_empty() {
            return found;
        }
        let mut all: Vec<CheckpointHeader> = Vec::new();
        if let Ok(notes) = repo.notes(Some(Self::NOTES_REF)) {
            for (blob, _) in notes.flatten() {
                if let Some(h) = header(blob) {
                    all.push(h);
                }
            }
        }
        all.sort_by(|a, b| b.written_at_ms().cmp(&a.written_at_ms()));
        all.truncate(limit);
        all
    }

    /// The walk behind [`Self::from_write_log`], over any reading of a note:
    /// `read` turns a note blob into a `T`, and `key` names its checkpoint id
    /// and write time.
    fn write_log_prefix<T>(
        repo: &Repository,
        limit: usize,
        read: impl Fn(git2::Oid) -> Option<T>,
        key: impl Fn(&T) -> (String, u64),
    ) -> Vec<T> {
        let Some(mut commit) = repo
            .find_reference(Self::NOTES_REF)
            .ok()
            .and_then(|r| r.peel_to_commit().ok())
        else {
            return Vec::new();
        };

        let mut out: Vec<T> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut barren = 0usize;

        loop {
            let Ok(tree) = commit.tree() else { break };
            let parent_tree = commit.parent(0).ok().and_then(|p| p.tree().ok());
            let Ok(diff) = repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), None) else {
                break;
            };

            // Normally exactly one note changed. More than one means a merge or
            // an import of somebody else's notes, so the batch is ordered among
            // itself before being taken.
            let mut batch: Vec<(String, u64, T)> = Vec::new();
            for delta in diff.deltas() {
                if !matches!(delta.status(), git2::Delta::Added | git2::Delta::Modified) {
                    continue;
                }
                let Some(parsed) = read(delta.new_file().id()) else {
                    continue;
                };
                let (id, at) = key(&parsed);
                batch.push((id, at, parsed));
            }
            batch.sort_by(|a, b| b.1.cmp(&a.1));

            let before = out.len();
            for (id, _, cp) in batch {
                // A note that is rewritten appears again further back; the
                // first time we meet it is the newest version of it.
                if seen.insert(id) {
                    out.push(cp);
                    if out.len() >= limit {
                        return out;
                    }
                }
            }

            barren = if out.len() > before { 0 } else { barren + 1 };
            if barren >= Self::WRITE_LOG_LOOKBACK {
                break;
            }
            match commit.parent(0) {
                Ok(parent) => commit = parent,
                Err(_) => break,
            }
        }

        out
    }

    /// The largest checkpoint note a graph-reading command will inflate.
    ///
    /// A checkpoint is only as large as the tree it captured. A run that swept a
    /// whole monorepo (node_modules-sized JSON trees and all) writes a note of
    /// hundreds of megabytes, and reading it costs the blob, then the parsed
    /// nodes, then whatever the caller builds over them — 2 GB and minutes of
    /// CPU for `aura change-note` on a 13-file commit. 64 MiB of JSON parses in
    /// well under a second and stays a few hundred megabytes resident.
    pub const GRAPH_NOTE_MAX_BYTES: u64 = 64 * 1024 * 1024;

    /// The newest checkpoint, read only if its note fits in `max_bytes`.
    ///
    /// Same ordering as [`Self::latest_checkpoint`] — newest *write* first —
    /// but the note's size is read from the object header before the blob is
    /// inflated, so an oversized note costs a header lookup instead of its
    /// whole body. When the newest write holds a note over the cap the answer
    /// is [`CappedCheckpoint::TooLarge`], not an older checkpoint: an older,
    /// smaller one describes a different tree, and handing it back as "the
    /// graph" would be wrong rather than partial.
    ///
    /// Unlike `latest_checkpoint` there is no full-scan fallback — the full
    /// scan reads every note, which is the cost this exists to avoid. A notes
    /// ref the write log cannot read answers [`CappedCheckpoint::Missing`].
    pub fn latest_checkpoint_capped(repo: &Repository, max_bytes: u64) -> CappedCheckpoint {
        let Some(mut commit) = repo
            .find_reference(Self::NOTES_REF)
            .ok()
            .and_then(|r| r.peel_to_commit().ok())
        else {
            return CappedCheckpoint::Missing;
        };

        let mut barren = 0usize;
        loop {
            let Ok(tree) = commit.tree() else { break };
            let parent_tree = commit.parent(0).ok().and_then(|p| p.tree().ok());
            let Ok(diff) = repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), None) else {
                break;
            };

            let mut fitting: Vec<CheckpointData> = Vec::new();
            let mut oversized: Option<u64> = None;
            for delta in diff.deltas() {
                if !matches!(delta.status(), git2::Delta::Added | git2::Delta::Modified) {
                    continue;
                }
                // Opening reads a manifest (it is small) but never inflates a
                // large legacy note; either way the size of every node is
                // known before any of them is read.
                let Ok(point) = SavePoint::open(repo, delta.new_file().id()) else {
                    continue;
                };
                let size = point.full_bytes();
                if size > max_bytes {
                    oversized = Some(oversized.map_or(size, |b| b.max(size)));
                    continue;
                }
                let Ok(parsed) = point.load(&Budget::unlimited()) else {
                    continue;
                };
                fitting.push(parsed);
            }

            // Order inside one commit can't be known for a note we refused to
            // read, so an oversized note anywhere in the newest productive
            // commit makes the newest checkpoint unreadable.
            if let Some(bytes) = oversized {
                return CappedCheckpoint::TooLarge { bytes };
            }
            if let Some(newest) = fitting.into_iter().max_by_key(|c| c.written_at_ms()) {
                return CappedCheckpoint::Loaded(newest);
            }

            barren += 1;
            if barren >= Self::WRITE_LOG_LOOKBACK {
                break;
            }
            match commit.parent(0) {
                Ok(parent) => commit = parent,
                Err(_) => break,
            }
        }
        CappedCheckpoint::Missing
    }

    /// The newest written save point, opened but not read.
    ///
    /// The same note [`Self::latest_checkpoint`] would load, found the same
    /// way, but nothing past the manifest is read: its header, its file list
    /// and any one file's nodes are each a cheap read from here. A legacy
    /// note is opened as one too, and read whole only when its nodes are
    /// asked for. When the write log yields nothing, every note's header is
    /// read to find the newest — the full scan's answer, one note in memory
    /// at a time. `None` when there is no note this build can open.
    pub fn latest_save_point(repo: &Repository) -> Option<SavePoint<'_>> {
        if let Some(found) = Self::newest_in_write_log(repo) {
            return Some(found);
        }
        let mut newest: Option<(u64, SavePoint<'_>)> = None;
        for (blob, _) in repo.notes(Some(Self::NOTES_REF)).ok()?.flatten() {
            let Ok(point) = SavePoint::open(repo, blob) else { continue };
            let Ok(header) = point.header() else { continue };
            let at = header.written_at_ms();
            if newest.as_ref().map_or(true, |(best, _)| at > *best) {
                newest = Some((at, point));
            }
        }
        newest.map(|(_, point)| point)
    }

    /// Up to `limit` nodes of one file in the newest save point, in the order
    /// they were saved. `file` is a path as a person or tool gives it —
    /// absolute, `./`-led or repo-relative. Reads that file's piece only;
    /// a legacy note is filtered as it streams, within the graph read limit.
    pub fn latest_file_nodes(repo: &Repository, file: &str, limit: usize) -> Vec<AstNode> {
        if limit == 0 {
            return Vec::new();
        }
        let rel = match (Path::new(file).is_absolute(), repo.workdir()) {
            (true, Some(top)) => {
                let under = |f: &Path, t: &Path| f.strip_prefix(t).ok().map(|r| r.to_string_lossy().into_owned());
                // A temp or home folder reached through a symlink names the
                // same file two ways; compare the resolved paths too.
                let resolved = || under(&fs::canonicalize(file).ok()?, &fs::canonicalize(top).ok()?);
                match under(Path::new(file), top).or_else(resolved) {
                    Some(rel) => rel,
                    None => return Vec::new(),
                }
            }
            _ => file.trim_start_matches("./").to_string(),
        }
        .replace('\\', "/");
        let Some(point) = Self::latest_save_point(repo) else { return Vec::new() };
        let budget = Budget::new(savepoint::Limits {
            max_piece_bytes: Self::GRAPH_NOTE_MAX_BYTES,
            max_bytes: Self::GRAPH_NOTE_MAX_BYTES,
            deadline: None,
            skip_oversized: true,
        });
        let mut nodes: Vec<AstNode> = Vec::new();
        let _ = point.nodes_in::<AstNode>(&budget, &[rel.as_str()], &mut |node| {
            nodes.push(node);
            if nodes.len() >= limit {
                crate::checkpoint_stream::NodeFlow::Done
            } else {
                crate::checkpoint_stream::NodeFlow::More
            }
        });
        nodes
    }

    fn newest_in_write_log(repo: &Repository) -> Option<SavePoint<'_>> {
        let mut commit = repo.find_reference(Self::NOTES_REF).ok()?.peel_to_commit().ok()?;
        let mut barren = 0usize;
        loop {
            let tree = commit.tree().ok()?;
            let parent_tree = commit.parent(0).ok().and_then(|p| p.tree().ok());
            let diff = repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), None).ok()?;
            let mut newest: Option<(u64, SavePoint<'_>)> = None;
            for delta in diff.deltas() {
                if !matches!(delta.status(), git2::Delta::Added | git2::Delta::Modified) {
                    continue;
                }
                let Ok(point) = SavePoint::open(repo, delta.new_file().id()) else { continue };
                let Ok(header) = point.header() else { continue };
                let at = header.written_at_ms();
                if newest.as_ref().map_or(true, |(best, _)| at > *best) {
                    newest = Some((at, point));
                }
            }
            if let Some((_, point)) = newest {
                return Some(point);
            }
            barren += 1;
            if barren >= Self::WRITE_LOG_LOOKBACK {
                return None;
            }
            commit = commit.parent(0).ok()?;
        }
    }

    #[cfg(test)]
    /// The snapshot taken on **this exact commit**, or `None`. Deliberately does
    /// not look at neighbours: a caller that needs to say "this commit was
    /// checked" must not be handed the commit next door's evidence. The
    /// resolving lookup below is the other, explicitly-borrowing question.
    pub fn checkpoint_for_commit(repo: &Repository, rev: &str) -> Option<CheckpointData> {
        Self::save_point_at(repo, rev)?.load(&Budget::unlimited()).ok()
    }

    /// [`Self::checkpoint_for_commit`] opened but not read: the save point on
    /// this exact commit, when its header reads.
    pub fn save_point_at<'r>(repo: &'r Repository, rev: &str) -> Option<SavePoint<'r>> {
        let oid = repo.revparse_single(rev).ok()?.peel_to_commit().ok()?.id();
        Self::save_point_on(repo, oid).filter(|p| p.header().is_ok())
    }

    #[cfg(test)]
    /// Retrieve the checkpoint that best represents the code **at a given commit** —
    /// so a goal can be proven against the snapshot that session actually produced,
    /// not whatever branch happens to be checked out. Resolution order:
    ///   1. a checkpoint note attached directly to `commit_ish`,
    ///   2. else the nearest **descendant** commit that carries a note (the first
    ///      checkpoint taken *after* this commit — its tree is the closest superset
    ///      of this commit's code, so functions present here are present there),
    ///   3. else the nearest **ancestor** commit that carries a note (best-effort
    ///      fallback when nothing downstream was ever checkpointed).
    /// Returns `None` when the commit can't be resolved or no note exists anywhere
    /// reachable — the caller treats that as "can't tell", never "not reached".
    ///
    /// Why the descendant-first fallback matters: intent rows point at the commit a
    /// file was written on (e.g. the notes-store commit), but a checkpoint is only
    /// taken later, at a session-log commit downstream. That descendant checkpoint's
    /// full-tree AST still contains everything this commit introduced, so proving
    /// against it yields the honest verdict for the session's own code.
    pub fn get_checkpoint_for_commit(repo: &Repository, commit_ish: &str) -> Option<CheckpointData> {
        Self::save_point_for_commit(repo, commit_ish)?.load(&Budget::unlimited()).ok()
    }

    /// [`Self::get_checkpoint_for_commit`] opened but not read — the same
    /// resolution, so a reader can take only the nodes it needs.
    pub fn save_point_for_commit<'r>(repo: &'r Repository, commit_ish: &str) -> Option<SavePoint<'r>> {
        let target = repo
            .revparse_single(commit_ish)
            .ok()?
            .peel_to_commit()
            .ok()?
            .id();

        // 1. Direct hit — a note on this exact commit.
        if let Some(point) = Self::save_point_at(repo, commit_ish) {
            return Some(point);
        }

        // Which commits carry a note is a listing of the notes tree; no note
        // is read until the nearest one is chosen. A note that cannot be read
        // gives way to the next nearest, as when only readable notes counted.
        let bearing = Self::checkpoint_bearing_commits(repo);
        let readable = |blob: git2::Oid| SavePoint::open(repo, blob).ok().filter(|p| p.header().is_ok());

        // 2. Nearest DESCENDANT with a note (fewest commits ahead of target).
        let mut descendants: Vec<(usize, git2::Oid)> = Vec::new();
        for (oid, blob) in &bearing {
            if *oid == target {
                if let Some(point) = readable(*blob) {
                    return Some(point);
                }
                continue;
            }
            if repo.graph_descendant_of(*oid, target).unwrap_or(false) {
                let ahead = repo
                    .graph_ahead_behind(*oid, target)
                    .map(|(a, _)| a)
                    .unwrap_or(usize::MAX);
                descendants.push((ahead, *blob));
            }
        }
        descendants.sort_by_key(|(ahead, _)| *ahead);
        if let Some(point) = descendants.iter().find_map(|(_, blob)| readable(*blob)) {
            return Some(point);
        }

        // 3. Nearest ANCESTOR with a note (fewest commits behind target).
        let mut ancestors: Vec<(usize, git2::Oid)> = Vec::new();
        for (oid, blob) in &bearing {
            if repo.graph_descendant_of(target, *oid).unwrap_or(false) {
                let behind = repo
                    .graph_ahead_behind(target, *oid)
                    .map(|(a, _)| a)
                    .unwrap_or(usize::MAX);
                ancestors.push((behind, *blob));
            }
        }
        ancestors.sort_by_key(|(behind, _)| *behind);
        ancestors.iter().find_map(|(_, blob)| readable(*blob))
    }

    /// The save point attached to one commit, opened but not read.
    pub fn save_point_on(repo: &Repository, commit: git2::Oid) -> Option<SavePoint<'_>> {
        let note = repo.find_note(Some(Self::NOTES_REF), commit).ok()?;
        SavePoint::open(repo, note.id()).ok()
    }

    /// Id, agent, intent, time and node count of the note on one commit,
    /// without its nodes. A legacy note is streamed for them, never parsed
    /// into a tree of values.
    pub fn header_on(repo: &Repository, commit: git2::Oid) -> Option<crate::checkpoint_stream::CheckpointHeader> {
        Self::save_point_on(repo, commit)?.header().ok()
    }

    /// Every commit that carries an Aura checkpoint note, with the note's
    /// blob. A listing of the notes tree: nothing is read.
    fn checkpoint_bearing_commits(repo: &Repository) -> Vec<(git2::Oid, git2::Oid)> {
        let mut out = Vec::new();
        if let Ok(notes) = repo.notes(Some(Self::NOTES_REF)) {
            for (blob, annotated) in notes.flatten() {
                out.push((annotated, blob));
            }
        }
        out
    }

    /// Semantic Compaction: prune old git notes, keeping the last N checkpoints.
    /// Shadow branch is unaffected (it's the permanent archive).
    ///
    /// Which checkpoints are newest is decided from headers alone, one note
    /// at a time, so compaction never holds the store in memory. Removing a
    /// note removes its entry only: the notes ref's history, and every save
    /// point's pieces with it, stays.
    pub fn compact_history(repo: &Repository, keep: usize) -> Result<usize, Box<dyn std::error::Error>> {
        if repo.find_reference(Self::NOTES_REF).is_err() {
            return Ok(0);
        }

        let mut dated: Vec<(u64, git2::Oid)> = Vec::new();
        for (annotated, blob) in Self::checkpoint_bearing_commits(repo) {
            let Ok(point) = SavePoint::open(repo, blob) else { continue };
            let Ok(header) = point.header() else { continue };
            dated.push((header.written_at_ms(), annotated));
        }
        if dated.len() <= keep {
            return Ok(0);
        }
        // Newest first; everything past the first `keep` goes.
        dated.sort_by(|a, b| b.0.cmp(&a.0));
        let to_remove: std::collections::HashSet<git2::Oid> =
            dated.split_off(keep).into_iter().map(|(_, annotated)| annotated).collect();
        let sig = Signature::now("Aura Agent", "ai@aura.vcs")?;

        let mut pruned = 0;
        let mut revwalk = repo.revwalk()?;
        revwalk.push_head()?;
        for oid in revwalk.take(200) {
            let oid = match oid { Ok(o) => o, Err(_) => continue };
            if to_remove.contains(&oid) && repo.note_delete(oid, Some(Self::NOTES_REF), &sig, &sig).is_ok() {
                pruned += 1;
            }
        }

        Ok(pruned)
    }

    // ── Shadow Branch: durable checkpoint storage that survives rebase/stash/pull ──

    const SHADOW_BRANCH: &'static str = "aura/checkpoints";
    /// Shadow session dir lives under the per-worktree gitdir so each
    /// worktree tracks its own base commit independently.
    fn shadow_session_dir() -> PathBuf {
        git_dir().join("aura-sessions")
    }

    /// Condense checkpoint + session data onto the shadow orphan branch.
    /// Called after persist-checkpoint to make data rebase-proof.
    ///
    /// Storage layout (256-shard, multi-session per checkpoint):
    ///   <id[0..2]>/<id[2..]>/
    ///     metadata.json          — aggregated checkpoint summary
    ///     <session_count>/       — numbered subfolder per session (0, 1, 2, ...)
    ///       checkpoint.json      — full checkpoint data
    ///       session.json         — session metadata
    ///       transcript.jsonl     — conversation transcript
    #[cfg(test)]
    pub fn condense_to_shadow(repo: &Repository, data: &CheckpointData) -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Write;
        let mut writer = repo.blob_writer(None)?;
        {
            let mut out = io::BufWriter::with_capacity(256 * 1024, &mut writer);
            serde_json::to_writer(&mut out, data)?;
            out.flush()?;
        }
        let blob = writer.commit()?;
        let header = crate::checkpoint_stream::CheckpointHeader {
            id: data.id.clone(),
            agent_id: data.agent_id.clone(),
            intent: data.intent.clone(),
            timestamp: data.timestamp,
            node_count: data.ast_nodes.len(),
        };
        Self::condense_blob_to_shadow(repo, &header, blob)
    }

    /// [`Self::condense_to_shadow`] for a checkpoint already in the object
    /// store — the persist path hands over the very blob it attached as the
    /// note, so the shadow copy is the same object rather than a second
    /// serialization of the same data.
    pub fn condense_blob_to_shadow(
        repo: &Repository,
        data: &crate::checkpoint_stream::CheckpointHeader,
        blob_oid: git2::Oid,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let sig = Signature::now("Aura Agent", "ai@aura.vcs")?;

        // Shard by checkpoint ID: first 2 chars / rest (256 shards)
        let (shard, rest) = match (data.id.get(..2), data.id.get(2..)) {
            (Some(shard), Some(rest)) if !rest.is_empty() => (shard, rest),
            _ => return Err(format!("checkpoint id {:?} is too short to shard", data.id).into()),
        };

        // Get existing shadow tree or start empty
        let parent = repo.find_reference(&format!("refs/heads/{}", Self::SHADOW_BRANCH))
            .ok()
            .and_then(|r| r.peel_to_commit().ok());

        let mut tb = repo.treebuilder(parent.as_ref().and_then(|c| c.tree().ok()).as_ref())?;

        // Get or create shard tree
        let existing_shard = parent.as_ref()
            .and_then(|c| c.tree().ok())
            .and_then(|t| t.get_name(shard).map(|e| e.id()));
        let mut shard_tb = if let Some(shard_oid) = existing_shard {
            let shard_tree = repo.find_tree(shard_oid)?;
            repo.treebuilder(Some(&shard_tree))?
        } else {
            repo.treebuilder(None)?
        };

        // Determine session number: count existing numbered subfolders in this checkpoint
        let existing_cp = existing_shard
            .and_then(|sid| repo.find_tree(sid).ok())
            .and_then(|st| st.get_name(rest).map(|e| e.id()))
            .and_then(|cid| repo.find_tree(cid).ok());

        let session_num = if let Some(ref cp_tree) = existing_cp {
            // Count existing numbered session subfolders
            cp_tree.iter()
                .filter(|e| e.kind() == Some(git2::ObjectType::Tree))
                .filter(|e| e.name().map(|n| n.parse::<u32>().is_ok()).unwrap_or(false))
                .count() as u32
        } else {
            0
        };

        // Build session subfolder: <session_num>/<files>
        let mut sess_tb = repo.treebuilder(None)?;

        sess_tb.insert("checkpoint.json", blob_oid, 0o100644)?;
        // A save point's nodes are in its pieces, not its manifest; filing
        // their tree beside it keeps the archived copy whole on its own.
        if let Some(pieces) = SavePoint::open(repo, blob_oid).ok().and_then(|p| p.pieces_tree()) {
            sess_tb.insert("pieces", pieces, 0o040000)?;
        }

        // Nothing else is filed. This branch is a branch like any other and
        // can be pushed, so it never gets the transcript or the session file:
        // both hold what the person typed and stay under `.aura` on this disk.
        let sess_tree_oid = sess_tb.write()?;

        // Build the checkpoint subtree with existing sessions + new one
        let mut cp_tb = if let Some(ref cp_tree) = existing_cp {
            repo.treebuilder(Some(cp_tree))?
        } else {
            repo.treebuilder(None)?
        };

        cp_tb.insert(&session_num.to_string(), sess_tree_oid, 0o040000)?;

        // Write aggregated metadata
        let metadata = serde_json::json!({
            "checkpoint_id": data.id,
            "agent_id": data.agent_id,
            "session_count": session_num + 1,
            "latest_timestamp": data.timestamp,
            "ast_node_count": data.node_count,
        });
        let meta_blob = repo.blob(metadata.to_string().as_bytes())?;
        cp_tb.insert("metadata.json", meta_blob, 0o100644)?;

        let cp_tree_oid = cp_tb.write()?;
        shard_tb.insert(rest, cp_tree_oid, 0o040000)?;
        let shard_tree_oid = shard_tb.write()?;
        tb.insert(shard, shard_tree_oid, 0o040000)?;

        let tree_oid = tb.write()?;
        let tree = repo.find_tree(tree_oid)?;

        // Commit onto the shadow branch
        let msg = format!(
            "aura: checkpoint {} (session {})",
            crate::text::clip(&data.id, 8),
            session_num
        );
        if let Some(ref parent_commit) = parent {
            repo.commit(
                Some(&format!("refs/heads/{}", Self::SHADOW_BRANCH)),
                &sig, &sig, &msg, &tree, &[parent_commit],
            )?;
        } else {
            repo.commit(
                Some(&format!("refs/heads/{}", Self::SHADOW_BRANCH)),
                &sig, &sig, &msg, &tree, &[],
            )?;
        }

        Ok(())
    }

    /// Migrate shadow branch when HEAD changes (after rebase/pull/stash-apply).
    /// Reads stored base_commit from session state and compares with current HEAD.
    /// If they differ, renames the shadow branch reference.
    pub fn migrate_shadow_if_needed(repo: &Repository) -> Result<bool, Box<dyn std::error::Error>> {
        let session_dir = Self::shadow_session_dir();
        let _ = fs::create_dir_all(&session_dir);

        let state_path = session_dir.join("base_commit.txt");
        let current_head = repo.head()
            .ok()
            .and_then(|h| h.peel_to_commit().ok())
            .map(|c| c.id().to_string()[..7].to_string());

        let current_head = match current_head {
            Some(h) => h,
            None => return Ok(false),
        };

        if let Ok(stored) = fs::read_to_string(&state_path) {
            let stored = stored.trim().to_string();
            if stored != current_head && !stored.is_empty() {
                // HEAD changed — rebase/pull happened
                // The shadow branch data is still valid, just update the stored base
                fs::write(&state_path, &current_head)?;
                return Ok(true); // Signal that migration occurred
            }
        }

        // Store current HEAD for future comparisons
        fs::write(&state_path, &current_head)?;
        Ok(false)
    }

    /// How many checkpoints the shadow branch archives, without reading one.
    ///
    /// [`Self::get_shadow_checkpoints`] deserializes every archived checkpoint
    /// so it can sort them by time. A checkpoint is the whole semantic graph of
    /// the repository at one moment, so on a repository with real history those
    /// blobs run to tens of megabytes each — 465 of them here, eleven gigabytes
    /// of JSON in total. Every caller that only ever wanted the number was
    /// paying for all of it: `aura doctor` grew past eight gigabytes resident
    /// and was killed by the kernel around twenty-six seconds in, having
    /// written nothing at all. That is what the desktop's Project Health card
    /// sat waiting on, and why it never stopped saying it was still checking.
    ///
    /// Counting is a tree walk. Git already knows the shape of the archive
    /// without a single blob being inflated, so this stays constant-memory and
    /// answers in milliseconds however large the history behind it grows.
    pub fn count_shadow_checkpoints(repo: &Repository) -> Result<usize, Box<dyn std::error::Error>> {
        let shadow_ref = match repo.find_reference(&format!("refs/heads/{}", Self::SHADOW_BRANCH)) {
            Ok(r) => r,
            Err(_) => return Ok(0),
        };

        let root_tree = shadow_ref.peel_to_commit()?.tree()?;
        let mut count = 0usize;

        // The same shard/rest/<session_num>/checkpoint.json layout the loader
        // walks, minus the part that reads what it finds.
        for shard_entry in root_tree.iter() {
            if shard_entry.kind() != Some(git2::ObjectType::Tree) { continue; }
            let shard_tree = repo.find_tree(shard_entry.id())?;
            for cp_entry in shard_tree.iter() {
                if cp_entry.kind() != Some(git2::ObjectType::Tree) { continue; }
                let cp_tree = repo.find_tree(cp_entry.id())?;
                // Rows written before the layout gained numbered session
                // folders put checkpoint.json directly here. There is one such
                // row in this repository's archive, and every walker that
                // assumed the newer shape has been quietly skipping it.
                if cp_tree.get_name("checkpoint.json").is_some() {
                    count += 1;
                    continue;
                }
                for sess_entry in cp_tree.iter() {
                    if sess_entry.kind() != Some(git2::ObjectType::Tree) { continue; }
                    if let Ok(sess_tree) = repo.find_tree(sess_entry.id()) {
                        if sess_tree.get_name("checkpoint.json").is_some() {
                            count += 1;
                        }
                    }
                }
            }
        }

        Ok(count)
    }

    #[cfg(test)]
    /// Retrieve checkpoints from the shadow branch (survives rebase)
    pub fn get_shadow_checkpoints(repo: &Repository) -> Result<Vec<CheckpointData>, Box<dyn std::error::Error>> {
        let mut checkpoints = Vec::new();

        let shadow_ref = match repo.find_reference(&format!("refs/heads/{}", Self::SHADOW_BRANCH)) {
            Ok(r) => r,
            Err(_) => return Ok(checkpoints),
        };

        let commit = shadow_ref.peel_to_commit()?;
        let root_tree = commit.tree()?;

        // Walk shard/rest/<session_num>/checkpoint.json (multi-session layout)
        for shard_entry in root_tree.iter() {
            if shard_entry.kind() != Some(git2::ObjectType::Tree) { continue; }
            let shard_tree = repo.find_tree(shard_entry.id())?;
            for cp_entry in shard_tree.iter() {
                if cp_entry.kind() != Some(git2::ObjectType::Tree) { continue; }
                let cp_tree = repo.find_tree(cp_entry.id())?;
                // A pre-multi-session row keeps checkpoint.json right here
                // rather than under a numbered folder. Walking straight past
                // it made an archived checkpoint unreadable for good.
                if let Some(legacy) = cp_tree.get_name("checkpoint.json") {
                    if let Some(data) = read_note(repo, legacy.id()) {
                        checkpoints.push(data);
                    }
                    continue;
                }
                // Look inside numbered session subfolders
                for sess_entry in cp_tree.iter() {
                    if sess_entry.kind() != Some(git2::ObjectType::Tree) { continue; }
                    if let Ok(sess_tree) = repo.find_tree(sess_entry.id()) {
                        if let Some(blob_entry) = sess_tree.get_name("checkpoint.json") {
                            if let Some(data) = read_note(repo, blob_entry.id()) {
                                checkpoints.push(data);
                            }
                        }
                    }
                }
            }
        }

        // Through the accessor, not the raw field: notes written before the
        // unit was made uniform are in seconds, and comparing those against
        // milliseconds sorts every legacy checkpoint to the bottom regardless
        // of when it was actually written.
        checkpoints.sort_by(|a, b| b.written_at_ms().cmp(&a.written_at_ms()));
        Ok(checkpoints)
    }
}

#[cfg(test)]
fn walk_notes_tree(repo: &Repository, tree: &git2::Tree, checkpoints: &mut Vec<CheckpointData>) -> Result<(), Box<dyn std::error::Error>> {
    for entry in tree.iter() {
        match entry.kind() {
            Some(git2::ObjectType::Blob) => {
                if let Some(data) = read_note(repo, entry.id()) {
                    checkpoints.push(data);
                }
            }
            Some(git2::ObjectType::Tree) => {
                let subtree = repo.find_tree(entry.id())?;
                walk_notes_tree(repo, &subtree, checkpoints)?;
            }
            _ => {}
        }
    }
    Ok(())
}


#[cfg(test)]
mod tests {
    #[test]
    fn old_placeholder_verdicts_are_not_reused_for_unchanged_source() {
        let blob = "unchanged-blob";
        assert_ne!(super::CheckpointStore::content_key(blob), format!("v1:{blob}"));
        assert_ne!(super::CheckpointStore::content_key(blob), format!("v2:{blob}"));
    }

    use super::*;
    use git2::{Oid, Time};

    fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    fn checkpoint(id: &str, timestamp: u64) -> CheckpointData {
        CheckpointData {
            id: id.to_string(),
            agent_id: "test-agent".to_string(),
            intent: format!("checkpoint {id}"),
            ast_nodes: Vec::new(),
            timestamp,
            intent_vector: None,
            intent_vector_model: None,
            env_fingerprint: None,
            // Nothing to reuse: these fixtures carry no ast_nodes, so there is
            // no file whose blob OID a later capture could match against.
            file_oids: Default::default(),
            scope: None,
        }
    }

    /// A commit with a chosen committer date, so a fixture can put the newest
    /// commit and the newest checkpoint on different commits.
    fn commit_at(repo: &Repository, when: i64, message: &str) -> Oid {
        let time = Time::new(when, 0);
        let signature = Signature::new("Aura Test", "test@aura.local", &time).unwrap();
        let tree_oid = repo.treebuilder(None).unwrap().write().unwrap();
        let tree = repo.find_tree(tree_oid).unwrap();

        match repo.head().and_then(|head| head.peel_to_commit()) {
            Ok(parent) => repo
                .commit(Some("HEAD"), &signature, &signature, message, &tree, &[&parent])
                .unwrap(),
            Err(_) => repo
                .commit(Some("HEAD"), &signature, &signature, message, &tree, &[])
                .unwrap(),
        }
    }

    /// Three commits, oldest first, with committer dates a day apart.
    fn repo_with_three_commits() -> (tempfile::TempDir, Repository, Vec<Oid>) {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let commits = (0..3)
            .map(|i| commit_at(&repo, 1_700_000_000 + i * 86_400, &format!("commit-{i}")))
            .collect();
        (dir, repo, commits)
    }

    fn write_checkpoint(repo: &Repository, commit: Oid, id: &str, timestamp: u64) {
        let commit = repo.find_commit(commit).unwrap();
        CheckpointStore::add_note(repo, &commit, &checkpoint(id, timestamp)).unwrap();
    }

    #[test]
    fn latest_checkpoint_agrees_with_the_full_scan() {
        // The production case: checkpoints are stamped from the clock as they
        // are written, so write order and timestamp order are the same and the
        // shortcut must land on exactly what reading everything would.
        let (_dir, repo, commits) = repo_with_three_commits();
        let base = now_ms();
        for (i, commit) in commits.iter().enumerate() {
            write_checkpoint(&repo, *commit, &format!("checkpoint-{i}"), base + i as u64 * 1000);
        }

        let all = CheckpointStore::get_all_checkpoints(&repo).unwrap();
        let latest = CheckpointStore::latest_checkpoint(&repo).unwrap().unwrap();

        assert_eq!(latest.id, all.first().unwrap().id);
        assert_eq!(latest.timestamp, all.first().unwrap().timestamp);
    }

    #[test]
    fn latest_checkpoint_is_the_one_written_last_not_the_one_on_the_newest_commit() {
        // Checkpoints attach to HEAD, and HEAD is routinely days older than the
        // checkpoint — a branch you have not committed to today still gets a
        // checkpoint written today. Ordering by the annotated commit's date
        // would hand back the other branch's older graph.
        let (_dir, repo, commits) = repo_with_three_commits();
        let base = now_ms();

        // Newest commit, written first — and therefore NOT the answer.
        write_checkpoint(&repo, commits[2], "on-the-newest-commit", base);
        // Oldest commit, written last — the current picture.
        write_checkpoint(&repo, commits[0], "written-last", base + 5_000);

        let latest = CheckpointStore::latest_checkpoint(&repo).unwrap().unwrap();
        assert_eq!(latest.id, "written-last");
        assert_eq!(
            latest.id,
            CheckpointStore::get_all_checkpoints(&repo).unwrap()[0].id,
        );
    }

    #[test]
    fn re_checkpointing_the_same_commit_is_the_newest_write() {
        let (_dir, repo, commits) = repo_with_three_commits();
        let base = now_ms();
        write_checkpoint(&repo, commits[0], "first", base);
        write_checkpoint(&repo, commits[1], "second", base + 1_000);
        write_checkpoint(&repo, commits[0], "overwrote-the-first", base + 2_000);

        let latest = CheckpointStore::latest_checkpoint(&repo).unwrap().unwrap();
        assert_eq!(latest.id, "overwrote-the-first");
    }

    #[test]
    fn latest_checkpoint_is_none_without_notes_ref() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();

        assert!(CheckpointStore::latest_checkpoint(&repo).unwrap().is_none());
    }

    #[test]
    fn capped_read_loads_the_newest_write_when_it_fits() {
        let (_dir, repo, commits) = repo_with_three_commits();
        let base = now_ms();
        write_checkpoint(&repo, commits[2], "older", base);
        write_checkpoint(&repo, commits[0], "newest", base + 5_000);

        let got = CheckpointStore::latest_checkpoint_capped(
            &repo,
            CheckpointStore::GRAPH_NOTE_MAX_BYTES,
        );
        match got {
            CappedCheckpoint::Loaded(cp) => assert_eq!(cp.id, "newest"),
            other => panic!("expected the newest checkpoint, got {other:?}"),
        }
    }

    #[test]
    fn capped_read_refuses_an_oversized_note_without_falling_back_to_an_older_one() {
        // The older checkpoint would fit; the newest would not. Handing back the
        // older one as "the graph" would describe a different tree.
        let (_dir, repo, commits) = repo_with_three_commits();
        let base = now_ms();
        write_checkpoint(&repo, commits[1], "small-and-old", base);
        let mut big = checkpoint("big-and-new", base + 5_000);
        big.intent = "x".repeat(4_096);
        let commit = repo.find_commit(commits[2]).unwrap();
        CheckpointStore::add_note(&repo, &commit, &big).unwrap();

        match CheckpointStore::latest_checkpoint_capped(&repo, 1_024) {
            CappedCheckpoint::TooLarge { bytes } => assert!(bytes > 4_096, "bytes = {bytes}"),
            other => panic!("expected TooLarge, got {other:?}"),
        }
        // The uncapped reader still sees the same newest write.
        assert_eq!(
            CheckpointStore::latest_checkpoint(&repo).unwrap().unwrap().id,
            "big-and-new",
        );
    }

    #[test]
    fn capped_read_is_missing_without_notes_ref() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        assert!(matches!(
            CheckpointStore::latest_checkpoint_capped(&repo, CheckpointStore::GRAPH_NOTE_MAX_BYTES),
            CappedCheckpoint::Missing
        ));
    }

    #[test]
    fn a_prefix_is_the_same_prefix_the_full_scan_would_give() {
        // The whole point of the bounded walk: a caller asking for the newest
        // few must get exactly what reading all of them and taking the first
        // few would give, or it is a different answer that merely looks cheaper.
        let (_dir, repo, commits) = repo_with_three_commits();
        let base = now_ms();
        for (i, commit) in commits.iter().enumerate() {
            write_checkpoint(&repo, *commit, &format!("checkpoint-{i}"), base + i as u64 * 1000);
        }

        let all = CheckpointStore::get_all_checkpoints(&repo).unwrap();
        for limit in 1..=3 {
            let prefix = CheckpointStore::latest_checkpoints(&repo, limit).unwrap();
            let expected: Vec<&str> = all.iter().take(limit).map(|c| c.id.as_str()).collect();
            let got: Vec<&str> = prefix.iter().map(|c| c.id.as_str()).collect();
            assert_eq!(got, expected, "limit {limit}");
        }
    }

    #[test]
    fn asking_for_more_than_exist_returns_what_there_is() {
        // A short answer here is complete, not truncated — and it must not send
        // the caller down the full-scan fallback, which would read everything
        // to arrive at the same list.
        let (_dir, repo, commits) = repo_with_three_commits();
        let base = now_ms();
        write_checkpoint(&repo, commits[0], "only-one", base);

        let found = CheckpointStore::latest_checkpoints(&repo, 50).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "only-one");
    }

    #[test]
    fn asking_for_none_reads_nothing() {
        let (_dir, repo, commits) = repo_with_three_commits();
        write_checkpoint(&repo, commits[0], "unread", now_ms());

        assert!(CheckpointStore::latest_checkpoints(&repo, 0).unwrap().is_empty());
    }

    #[test]
    fn a_rewritten_checkpoint_appears_once() {
        // Re-checkpointing a commit replaces its note, and the old version is
        // still down the write log. Without the dedupe a caller asking for two
        // gets the same checkpoint twice and never sees the second-newest.
        let (_dir, repo, commits) = repo_with_three_commits();
        let base = now_ms();
        write_checkpoint(&repo, commits[0], "older", base);
        write_checkpoint(&repo, commits[1], "newer", base + 1_000);
        write_checkpoint(&repo, commits[1], "newer", base + 2_000);

        let found = CheckpointStore::latest_checkpoints(&repo, 2).unwrap();
        let ids: Vec<&str> = found.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["newer", "older"]);
    }

    /// Put a `checkpoint.json` on the shadow branch whose bytes are not a
    /// checkpoint at all, at a path the layout says is one. Nothing writes
    /// this on purpose; a run interrupted mid-commit can leave it.
    fn plant_unparseable_shadow_entry(repo: &Repository, shard: &str, rest: &str) {
        let sig = Signature::now("Aura Test", "test@aura.local").unwrap();
        let parent = repo
            .find_reference(&format!("refs/heads/{}", CheckpointStore::SHADOW_BRANCH))
            .ok()
            .and_then(|r| r.peel_to_commit().ok());

        let blob = repo.blob(b"{ this was never valid json").unwrap();
        let mut sess_tb = repo.treebuilder(None).unwrap();
        sess_tb.insert("checkpoint.json", blob, 0o100644).unwrap();
        let sess_oid = sess_tb.write().unwrap();

        let mut cp_tb = repo.treebuilder(None).unwrap();
        cp_tb.insert("0", sess_oid, 0o040000).unwrap();
        let cp_oid = cp_tb.write().unwrap();

        let mut shard_tb = repo.treebuilder(None).unwrap();
        shard_tb.insert(rest, cp_oid, 0o040000).unwrap();
        let shard_oid = shard_tb.write().unwrap();

        let mut tb = repo
            .treebuilder(parent.as_ref().and_then(|c| c.tree().ok()).as_ref())
            .unwrap();
        tb.insert(shard, shard_oid, 0o040000).unwrap();
        let tree = repo.find_tree(tb.write().unwrap()).unwrap();

        let parents: Vec<&git2::Commit> = parent.iter().collect();
        repo.commit(
            Some(&format!("refs/heads/{}", CheckpointStore::SHADOW_BRANCH)),
            &sig,
            &sig,
            "aura: a torn write",
            &tree,
            &parents,
        )
        .unwrap();
    }

    /// Write `shard/rest/checkpoint.json` with no numbered session folder —
    /// the shape the archive used before it carried several sessions per
    /// checkpoint.
    fn plant_flat_shadow_entry(repo: &Repository, shard: &str, rest: &str, data: &CheckpointData) {
        let sig = Signature::now("Aura Test", "test@aura.local").unwrap();
        let parent = repo
            .find_reference(&format!("refs/heads/{}", CheckpointStore::SHADOW_BRANCH))
            .ok()
            .and_then(|r| r.peel_to_commit().ok());

        let blob = repo
            .blob(serde_json::to_string(data).unwrap().as_bytes())
            .unwrap();
        let mut cp_tb = repo.treebuilder(None).unwrap();
        cp_tb.insert("checkpoint.json", blob, 0o100644).unwrap();
        let cp_oid = cp_tb.write().unwrap();

        let mut shard_tb = repo.treebuilder(None).unwrap();
        shard_tb.insert(rest, cp_oid, 0o040000).unwrap();
        let shard_oid = shard_tb.write().unwrap();

        let mut tb = repo
            .treebuilder(parent.as_ref().and_then(|c| c.tree().ok()).as_ref())
            .unwrap();
        tb.insert(shard, shard_oid, 0o040000).unwrap();
        let tree = repo.find_tree(tb.write().unwrap()).unwrap();

        let parents: Vec<&git2::Commit> = parent.iter().collect();
        repo.commit(
            Some(&format!("refs/heads/{}", CheckpointStore::SHADOW_BRANCH)),
            &sig,
            &sig,
            "aura: a checkpoint from the flat layout",
            &tree,
            &parents,
        )
        .unwrap();
    }

    #[test]
    fn counting_the_shadow_archive_agrees_with_loading_it() {
        let (_dir, repo, _commits) = repo_with_three_commits();
        let base = now_ms();
        for i in 0..3u64 {
            let data = checkpoint(&format!("ab{i}cdef01"), base + i * 1000);
            CheckpointStore::condense_to_shadow(&repo, &data).unwrap();
        }

        let loaded = CheckpointStore::get_shadow_checkpoints(&repo).unwrap();
        assert_eq!(loaded.len(), 3, "the fixture wrote three");
        assert_eq!(
            CheckpointStore::count_shadow_checkpoints(&repo).unwrap(),
            loaded.len(),
            "the cheap count and the expensive load must never disagree"
        );
    }

    #[test]
    fn a_checkpoint_from_before_numbered_sessions_is_still_archived() {
        // The layout gained numbered session folders after some checkpoints
        // had already been written flat. Both walkers used to step straight
        // over those, so a checkpoint that is sitting right there in the
        // archive was neither counted nor readable.
        let (_dir, repo, _commits) = repo_with_three_commits();
        let data = checkpoint("ab1cdef01", now_ms());
        CheckpointStore::condense_to_shadow(&repo, &data).unwrap();
        plant_flat_shadow_entry(&repo, "cd", "2cdef01", &checkpoint("cd2cdef01", now_ms() + 1));

        assert_eq!(
            CheckpointStore::count_shadow_checkpoints(&repo).unwrap(),
            2,
            "the flat row is one of the archive's checkpoints"
        );
        let ids: Vec<String> = CheckpointStore::get_shadow_checkpoints(&repo)
            .unwrap()
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert!(
            ids.contains(&"cd2cdef01".to_string()),
            "the flat row must be readable, not just countable: got {ids:?}"
        );
    }

    #[test]
    fn counting_an_archive_that_was_never_started_is_zero() {
        let (_dir, repo, _commits) = repo_with_three_commits();
        assert_eq!(CheckpointStore::count_shadow_checkpoints(&repo).unwrap(), 0);
    }

    #[test]
    fn a_checkpoint_too_torn_to_parse_is_still_one_checkpoint() {
        // The mechanism this asserts is the whole point of the counter: it
        // walks the tree and never inflates a blob. A checkpoint whose bytes
        // will not deserialize is invisible to the loader and still counted
        // here, which is only possible because nothing was deserialized.
        let (_dir, repo, _commits) = repo_with_three_commits();
        let data = checkpoint("ab1cdef01", now_ms());
        CheckpointStore::condense_to_shadow(&repo, &data).unwrap();
        plant_unparseable_shadow_entry(&repo, "cd", "2cdef01");

        assert_eq!(
            CheckpointStore::get_shadow_checkpoints(&repo).unwrap().len(),
            1,
            "the loader can only report what it could parse"
        );
        assert_eq!(
            CheckpointStore::count_shadow_checkpoints(&repo).unwrap(),
            2,
            "the count reads the shape of the archive, not its contents"
        );
    }

    #[test]
    fn counting_does_not_depend_on_reading_them() {
        // `count` exists because callers report a total beside a bounded read,
        // and the bounded read cannot supply it — its length is the limit.
        let (_dir, repo, commits) = repo_with_three_commits();
        let base = now_ms();
        for (i, commit) in commits.iter().enumerate() {
            write_checkpoint(&repo, *commit, &format!("checkpoint-{i}"), base + i as u64 * 1000);
        }

        assert_eq!(CheckpointStore::count(&repo), 3);
        assert_eq!(CheckpointStore::latest_checkpoints(&repo, 1).unwrap().len(), 1);
    }

    #[test]
    fn counting_an_empty_store_is_zero_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();

        assert_eq!(CheckpointStore::count(&repo), 0);
    }

    #[test]
    fn a_seconds_timestamp_is_the_same_moment_as_its_milliseconds_twin() {
        let secs = checkpoint("legacy", 1_700_000_000);
        let millis = checkpoint("current", 1_700_000_000_000);
        assert_eq!(secs.written_at_ms(), millis.written_at_ms());
    }

    #[test]
    fn a_checkpoint_written_an_hour_ago_is_an_hour_old_in_either_unit() {
        // The bug this exists to stop: `aura init` stamped seconds while every
        // other writer stamped milliseconds, and the age was computed against a
        // milliseconds clock. A seconds value is ~1000x too small, the
        // subtraction saturates, and the graph reports itself as brand new
        // forever — which fed a High confidence score onto stale deletion
        // analysis and printed "0 seconds old" on every atlas.
        let hour_ago_ms = now_ms() - 3_600_000;
        let in_millis = checkpoint("millis", hour_ago_ms);
        let in_seconds = checkpoint("seconds", hour_ago_ms / 1000);

        for cp in [&in_millis, &in_seconds] {
            let age = cp.age_secs();
            assert!(
                (3_590..=3_610).contains(&age),
                "{} reported an age of {age}s, expected about 3600",
                cp.id,
            );
        }
    }

    #[test]
    fn a_checkpoint_stamped_in_the_future_reads_as_new_rather_than_wrapping() {
        let ahead = checkpoint("skewed", now_ms() + 60_000);
        assert_eq!(ahead.age_secs(), 0);
    }

    #[test]
    fn the_full_scan_orders_mixed_units_by_when_they_were_really_written() {
        let (_dir, repo, commits) = repo_with_three_commits();
        let now = now_ms();
        // Older, but stamped in milliseconds; newer, but stamped in seconds.
        write_checkpoint(&repo, commits[0], "older-millis", now - 86_400_000);
        write_checkpoint(&repo, commits[1], "newer-seconds", now / 1000);

        let all = CheckpointStore::get_all_checkpoints(&repo).unwrap();
        assert_eq!(all[0].id, "newer-seconds");
        assert_eq!(all[1].id, "older-millis");
    }

    /// The reason anchoring exists: `refs/notes/aura` is ONE store shared by
    /// every worktree and every branch, so "the newest checkpoint" is whoever
    /// committed last *anywhere*. A crew loop building three branches at once
    /// would otherwise grade one branch's goal against another branch's code —
    /// and report a confident, wrong zero that throws the work away.
    #[test]
    fn a_commit_resolves_to_its_own_snapshot_not_the_newest_one() {
        let (_dir, repo, commits) = repo_with_three_commits();
        let base = now_ms();
        write_checkpoint(&repo, commits[0], "its-own", base);
        write_checkpoint(&repo, commits[2], "somebody-elses", base + 5_000);

        let found = CheckpointStore::get_checkpoint_for_commit(&repo, &commits[0].to_string())
            .expect("the commit carries a note");
        assert_eq!(found.id, "its-own");
        // …and the unanchored path really would have handed back the other one.
        assert_eq!(CheckpointStore::latest_checkpoint(&repo).unwrap().unwrap().id, "somebody-elses");
    }

    /// A short sha is what the loop actually has to hand, and `HEAD` is what a
    /// hook has — both must resolve to the same note as the full oid.
    #[test]
    fn a_short_sha_and_a_symbolic_rev_resolve_the_same_as_the_full_oid() {
        let (_dir, repo, commits) = repo_with_three_commits();
        write_checkpoint(&repo, commits[2], "on-head", now_ms());

        let full = commits[2].to_string();
        for rev in [&full[..9], "HEAD", full.as_str()] {
            assert_eq!(
                CheckpointStore::get_checkpoint_for_commit(&repo, rev).unwrap().id,
                "on-head",
                "rev {rev} should resolve to the note on that commit",
            );
        }
    }

    /// When a commit has no note of its own — the agent committed with hooks
    /// skipped — the nearest DESCENDANT is preferred over the nearest ancestor,
    /// because a later snapshot at least contains the work, while an earlier one
    /// predates it and would read as "nothing was built".
    #[test]
    fn a_bare_commit_prefers_the_snapshot_taken_after_it_over_the_one_before() {
        let (_dir, repo, commits) = repo_with_three_commits();
        let base = now_ms();
        write_checkpoint(&repo, commits[0], "before-the-work", base);
        write_checkpoint(&repo, commits[2], "after-the-work", base + 1_000);

        // commits[1] carries no note; both neighbours do.
        let found = CheckpointStore::get_checkpoint_for_commit(&repo, &commits[1].to_string())
            .expect("a neighbour snapshot stands in");
        assert_eq!(found.id, "after-the-work");
    }

    /// Nothing to check against is `None`, which callers turn into an `unknown`
    /// verdict. `unknown` never fails a node — discarding good work over missing
    /// evidence is the failure mode this whole path exists to avoid.
    #[test]
    fn no_notes_ref_and_an_unknown_rev_are_both_none() {
        let (_dir, repo, commits) = repo_with_three_commits();
        assert!(CheckpointStore::get_checkpoint_for_commit(&repo, &commits[0].to_string()).is_none());

        write_checkpoint(&repo, commits[0], "only", now_ms());
        assert!(CheckpointStore::get_checkpoint_for_commit(&repo, "deadbeefdeadbeef").is_none());
    }
}

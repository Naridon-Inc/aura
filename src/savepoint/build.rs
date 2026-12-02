//! Writing a save point's pieces, on top of the previous save point's.
//!
//! A [`PieceSet`] starts from the previous save point's trees and records
//! only what changed: a piece for each file whose nodes changed, the source
//! id each file was parsed from, and the files that are gone. [`PieceSet::finish`]
//! writes the trees above those paths and the pieces commit that holds them.
//! Files nobody touched cost nothing: their entries are carried over by
//! tree id, never read.

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};

use git2::{FileMode, Oid, Repository, Signature};
use serde::Serialize;

use super::format::{self, Pieces};
use super::tree::{self, Edit};
use crate::checkpoint::CheckpointStore;
use crate::models::AstNode;

/// The message of a pieces commit.
pub const PIECES_MESSAGE: &str = "Aura save point pieces";

/// The tree names inside a pieces commit.
pub const NODES_DIR: &str = "nodes";
pub const SOURCES_DIR: &str = "sources";
pub const LOOSE_PIECE: &str = "loose";

/// Who a pieces commit is by, and when: always the same, so the same trees
/// always make the same commit, and two worktrees (or two machines) that
/// capture the same graph write one object between them.
pub fn signature() -> Result<Signature<'static>, git2::Error> {
    Signature::new("Aura Agent", "ai@aura.vcs", &git2::Time::new(0, 0))
}

/// A JSON error as the git error the builder returns.
fn json_error(e: serde_json::Error) -> git2::Error {
    git2::Error::from_str(&format!("a piece could not be encoded: {e}"))
}

/// What the builder starts from.
struct Base {
    /// The previous pieces commit, reused as-is when nothing changed.
    commit: Option<Oid>,
    nodes: Oid,
    sources: Oid,
    loose: Option<Oid>,
    node_count: usize,
    bytes: u64,
}

/// The loose piece: nodes that cannot live under a tree path.
enum Loose {
    /// Unchanged from the base.
    Kept,
    /// Read and being edited.
    Open(Vec<AstNode>),
}

/// The edits that turn the previous save point's pieces into this one's.
pub struct PieceSet<'r> {
    repo: &'r Repository,
    base: Base,
    /// Whether `base` is a previous save point (rather than nothing).
    has_base: bool,
    nodes: BTreeMap<String, Edit>,
    /// Node count and size of each piece written here, so finishing need not
    /// read back what it just wrote.
    written: BTreeMap<Oid, (usize, u64)>,
    sources: BTreeMap<String, Edit>,
    secret: BTreeSet<String>,
    loose: Loose,
}

impl<'r> PieceSet<'r> {
    /// A set with no previous save point under it.
    pub fn new(repo: &'r Repository) -> Result<Self, git2::Error> {
        let empty = tree::empty(repo)?;
        Ok(PieceSet {
            repo,
            base: Base { commit: None, nodes: empty, sources: empty, loose: None, node_count: 0, bytes: 0 },
            has_base: false,
            nodes: BTreeMap::new(),
            written: BTreeMap::new(),
            sources: BTreeMap::new(),
            secret: BTreeSet::new(),
            loose: Loose::Kept,
        })
    }

    /// A set built on `previous`: everything it holds stays unless changed.
    pub fn on(repo: &'r Repository, previous: &Pieces) -> Result<Self, git2::Error> {
        let mut set = Self::new(repo)?;
        let commit = Oid::from_str(&previous.commit)?;
        let nodes = Oid::from_str(&previous.nodes)?;
        let sources = Oid::from_str(&previous.sources)?;
        // Fail now, not at finish, if the previous save point's trees are gone.
        repo.find_tree(nodes)?;
        repo.find_tree(sources)?;
        set.base = Base {
            commit: Some(commit),
            nodes,
            sources,
            loose: previous.loose.as_deref().map(Oid::from_str).transpose()?,
            node_count: previous.node_count,
            bytes: previous.bytes,
        };
        set.has_base = true;
        set.secret = previous.secret_files.iter().cloned().collect();
        Ok(set)
    }

    /// Build on the previous pieces but name no base in the result. For
    /// pieces that nothing will keep — those converted from a legacy note
    /// live only until gc — a base would name a tree that later disappears,
    /// so what changed reads as "not known" from the start instead.
    pub fn forget_base(&mut self) {
        self.has_base = false;
    }

    /// Record `path`'s nodes, parsed from the source blob `source`. `None`
    /// records no source, so the next capture parses the file again.
    pub fn put<N>(&mut self, path: &str, source: Option<Oid>, nodes: &[N]) -> Result<(), git2::Error>
    where
        N: Borrow<AstNode> + Serialize,
    {
        self.mark_secret(path, nodes);
        if !tree::tree_safe(path) {
            let loose = self.open_loose()?;
            loose.retain(|n| n.file_path.as_deref() != Some(path));
            loose.extend(nodes.iter().map(|n| n.borrow().clone()));
            return Ok(());
        }
        let edit = if nodes.is_empty() {
            Edit::Drop
        } else {
            let bytes = format::encode_piece(nodes).map_err(json_error)?;
            let piece = self.repo.blob(&bytes)?;
            self.written.insert(piece, (nodes.len(), bytes.len() as u64));
            Edit::Put(piece, FileMode::Blob)
        };
        self.nodes.insert(path.to_string(), edit);
        let source = match source {
            // A gitlink: git records the id without needing the object.
            Some(id) => Edit::Put(id, FileMode::Commit),
            None => Edit::Drop,
        };
        self.sources.insert(path.to_string(), source);
        Ok(())
    }

    /// Add more nodes to a file already put in this set — a legacy note that
    /// lists one file's nodes in two places. A file not yet put is put.
    pub fn append<N>(&mut self, path: &str, source: Option<Oid>, nodes: &[N]) -> Result<(), git2::Error>
    where
        N: Borrow<AstNode> + Serialize,
    {
        if !tree::tree_safe(path) {
            if nodes.iter().any(|n| n.borrow().contains_secret) {
                self.secret.insert(path.to_string());
            }
            self.open_loose()?.extend(nodes.iter().map(|n| n.borrow().clone()));
            return Ok(());
        }
        let mut all: Vec<AstNode> = match self.nodes.get(path) {
            Some(Edit::Put(piece, _)) => {
                let blob = self.repo.find_blob(*piece)?;
                format::decode_piece::<AstNode>(blob.content()).map_err(json_error)?
            }
            _ => Vec::new(),
        };
        all.extend(nodes.iter().map(|n| n.borrow().clone()));
        self.put(path, source, &all)
    }

    /// Record nodes that carry no file, as a legacy checkpoint may hold.
    pub fn put_loose(&mut self, nodes: Vec<AstNode>) -> Result<(), git2::Error> {
        if nodes.iter().any(|n| n.contains_secret) {
            self.secret.insert(String::new());
        }
        self.open_loose()?.extend(nodes);
        Ok(())
    }

    /// Take `path` out of the save point.
    pub fn remove(&mut self, path: &str) -> Result<(), git2::Error> {
        self.secret.remove(path);
        if !tree::tree_safe(path) {
            if self.base.loose.is_some() || matches!(self.loose, Loose::Open(_)) {
                self.open_loose()?.retain(|n| n.file_path.as_deref() != Some(path));
            }
            return Ok(());
        }
        self.nodes.insert(path.to_string(), Edit::Drop);
        self.sources.insert(path.to_string(), Edit::Drop);
        Ok(())
    }

    /// Empty the loose piece, so only what is put from here on is in it.
    /// A capture re-derives every loose file each time, and nodes with no
    /// file at all are never captured again.
    pub fn clear_loose(&mut self) {
        self.secret.remove("");
        self.secret.retain(|p| tree::tree_safe(p));
        self.loose = Loose::Open(Vec::new());
    }

    fn mark_secret<N: Borrow<AstNode>>(&mut self, path: &str, nodes: &[N]) {
        if nodes.iter().any(|n| n.borrow().contains_secret) {
            self.secret.insert(path.to_string());
        } else {
            self.secret.remove(path);
        }
    }

    fn open_loose(&mut self) -> Result<&mut Vec<AstNode>, git2::Error> {
        if let Loose::Kept = self.loose {
            let nodes = match self.base.loose {
                Some(id) => {
                    let blob = self.repo.find_blob(id)?;
                    format::decode_piece::<AstNode>(blob.content()).map_err(json_error)?
                }
                None => Vec::new(),
            };
            self.loose = Loose::Open(nodes);
        }
        match &mut self.loose {
            Loose::Open(nodes) => Ok(nodes),
            Loose::Kept => unreachable!("opened above"),
        }
    }

    /// Node count and size of a piece already in the store.
    fn measure(&self, piece: Oid) -> Result<(usize, u64), git2::Error> {
        if let Some(known) = self.written.get(&piece) {
            return Ok(*known);
        }
        let blob = self.repo.find_blob(piece)?;
        let count = format::count_piece(blob.content()).map_err(json_error)?;
        Ok((count, blob.size() as u64))
    }

    /// Write the trees and the pieces commit.
    pub fn finish(self) -> Result<Pieces, git2::Error> {
        let repo = self.repo;
        let sig = signature()?;
        let base_nodes = repo.find_tree(self.base.nodes)?;
        let base_sources = repo.find_tree(self.base.sources)?;
        let nodes = tree::apply(repo, &base_nodes, &self.nodes)?;
        let sources = tree::apply(repo, &base_sources, &self.sources)?;

        // Counts move by exactly what the nodes tree gained and lost.
        let mut node_count = self.base.node_count as i128;
        let mut bytes = self.base.bytes as i128;
        if nodes != self.base.nodes {
            let new_tree = repo.find_tree(nodes)?;
            for change in tree::diff(repo, Some(&base_nodes), Some(&new_tree))? {
                if let Some(old) = change.old {
                    let (c, b) = self.measure(old)?;
                    node_count -= c as i128;
                    bytes -= b as i128;
                }
                if let Some(new) = change.new {
                    let (c, b) = self.measure(new)?;
                    node_count += c as i128;
                    bytes += b as i128;
                }
            }
        }

        let loose = match &self.loose {
            Loose::Kept => self.base.loose,
            Loose::Open(list) => {
                if let Some(old) = self.base.loose {
                    let (c, b) = self.measure(old)?;
                    node_count -= c as i128;
                    bytes -= b as i128;
                }
                if list.is_empty() {
                    None
                } else {
                    let encoded = format::encode_piece(list).map_err(json_error)?;
                    node_count += list.len() as i128;
                    bytes += encoded.len() as i128;
                    Some(repo.blob(&encoded)?)
                }
            }
        };

        let unchanged = nodes == self.base.nodes && sources == self.base.sources && loose == self.base.loose;
        let commit = match self.base.commit {
            Some(previous) if unchanged => previous,
            _ => {
                let mut top = repo.treebuilder(None)?;
                top.insert(NODES_DIR, nodes, FileMode::Tree.into())?;
                top.insert(SOURCES_DIR, sources, FileMode::Tree.into())?;
                if let Some(id) = loose {
                    top.insert(LOOSE_PIECE, id, FileMode::Blob.into())?;
                }
                let top = repo.find_tree(top.write()?)?;
                repo.commit(None, &sig, &sig, PIECES_MESSAGE, &top, &[])?
            }
        };

        Ok(Pieces {
            commit: commit.to_string(),
            nodes: nodes.to_string(),
            sources: sources.to_string(),
            parser: CheckpointStore::AST_CACHE_VERSION,
            node_count: node_count.max(0) as usize,
            bytes: bytes.max(0) as u64,
            base: self.has_base.then(|| self.base.nodes.to_string()),
            secret_files: self.secret.into_iter().collect(),
            loose: loose.map(|id| id.to_string()),
        })
    }
}

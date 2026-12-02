//! Whole-graph checkpoints, turned into pieces.
//!
//! Every note written before save points holds the whole graph as one JSON
//! blob, and so does a checkpoint built in memory by a caller that has every
//! node in hand. Both become pieces here: nodes are grouped by the file they
//! came from, each group becomes that file's piece, and the content keys the
//! checkpoint stored become the `sources` entries that let the next capture
//! skip unchanged files. Pieces are content-addressed, so converting a graph
//! whose files are already stored writes nothing new for them.
//!
//! A legacy note is never rewritten: converting one only builds pieces to
//! capture on top of, and the note stays as it was, readable as before.

use std::borrow::Borrow;
use std::collections::{BTreeSet, HashMap};

use git2::{Oid, Repository};
use serde::{Deserialize, Serialize};

use super::build::PieceSet;
use super::format::{Pieces, SaveMeta};
use super::read::{Budget, ReadError, SavePoint, WholeBytes};
use crate::checkpoint::{CheckpointData, CheckpointStore};
use crate::checkpoint_stream::{nodes_from_slice, NodeFlow};
use crate::models::AstNode;

/// The source blob a content key names, when the key was made by this
/// parser version. A key from another version names nodes this build would
/// not produce, so that file is parsed again rather than reused.
pub fn source_of_key(key: &str) -> Option<Oid> {
    let rest = key.strip_prefix(&format!("v{}:", CheckpointStore::AST_CACHE_VERSION))?;
    Oid::from_str(rest).ok()
}

/// Everything in a legacy note but its nodes. Deserializing this skips the
/// `ast_nodes` array without building it.
#[derive(Deserialize)]
struct LegacyMeta {
    id: String,
    agent_id: String,
    intent: String,
    timestamp: u64,
    #[serde(default)]
    intent_vector: Option<Vec<f32>>,
    #[serde(default)]
    intent_vector_model: Option<String>,
    #[serde(default)]
    env_fingerprint: Option<String>,
    #[serde(default)]
    file_oids: HashMap<String, String>,
    #[serde(default)]
    scope: Option<serde_json::Value>,
}

impl LegacyMeta {
    fn into_meta(self) -> (SaveMeta, HashMap<String, String>) {
        let meta = SaveMeta {
            id: self.id,
            agent_id: self.agent_id,
            intent: self.intent,
            timestamp: self.timestamp,
            intent_vector: self.intent_vector,
            intent_vector_model: self.intent_vector_model,
            env_fingerprint: self.env_fingerprint,
            scope: self.scope,
        };
        (meta, self.file_oids)
    }
}

/// Collects consecutive nodes of one file and writes them as its piece.
///
/// A checkpoint lists each file's nodes together, so holding one run at a
/// time is enough. A file that turns up again later — only an imported or
/// hand-merged note does that — has the later run added to its piece.
struct Grouper<'s, 'r, N> {
    set: &'s mut PieceSet<'r>,
    keys: &'s HashMap<String, String>,
    seen: BTreeSet<String>,
    path: Option<String>,
    run: Vec<N>,
    loose: Vec<AstNode>,
}

impl<'s, 'r, N: Borrow<AstNode> + Serialize> Grouper<'s, 'r, N> {
    fn new(set: &'s mut PieceSet<'r>, keys: &'s HashMap<String, String>) -> Self {
        Grouper { set, keys, seen: BTreeSet::new(), path: None, run: Vec::new(), loose: Vec::new() }
    }

    fn push(&mut self, node: N) -> Result<(), git2::Error> {
        let Some(path) = node.borrow().file_path.as_deref() else {
            self.loose.push(node.borrow().clone());
            return Ok(());
        };
        if self.path.as_deref() != Some(path) {
            let path = path.to_string();
            self.flush()?;
            self.path = Some(path);
        }
        self.run.push(node);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), git2::Error> {
        let Some(path) = self.path.take() else { return Ok(()) };
        let run = std::mem::take(&mut self.run);
        let source = self.keys.get(&path).and_then(|key| source_of_key(key));
        if self.seen.insert(path.clone()) {
            self.set.put(&path, source, &run)
        } else {
            self.set.append(&path, source, &run)
        }
    }

    fn finish(mut self) -> Result<(), git2::Error> {
        self.flush()?;
        // A file that parsed to no nodes still recorded its key, so the next
        // capture knows it need not parse it again. Keep that.
        for (path, key) in self.keys {
            if self.seen.contains(path) {
                continue;
            }
            if let Some(source) = source_of_key(key) {
                self.set.put::<AstNode>(path, Some(source), &[])?;
            }
        }
        if !self.loose.is_empty() {
            self.set.put_loose(std::mem::take(&mut self.loose))?;
        }
        Ok(())
    }
}

/// The pieces of a checkpoint held in memory.
pub fn pieces_of(repo: &Repository, data: &CheckpointData) -> Result<Pieces, git2::Error> {
    let mut set = PieceSet::new(repo)?;
    let mut grouper: Grouper<'_, '_, &AstNode> = Grouper::new(&mut set, &data.file_oids);
    for node in &data.ast_nodes {
        grouper.push(node)?;
    }
    grouper.finish()?;
    set.finish()
}

/// The pieces of a legacy note, streamed from its bytes: one file's nodes
/// are held at a time, never the whole graph.
pub fn pieces_of_note(repo: &Repository, bytes: &[u8]) -> Result<(SaveMeta, Pieces), ReadError> {
    let (meta, keys) = serde_json::from_slice::<LegacyMeta>(bytes)?.into_meta();
    let pieces = group(repo, &keys, &mut |push| {
        nodes_from_slice::<AstNode>(bytes, push)?;
        Ok(())
    })?;
    Ok((meta, pieces))
}

/// The pieces of the legacy note `point` opened. The note is read twice —
/// its content keys first, then its nodes — and when it is a loose object
/// both reads stream it from the object store, so converting even a
/// whole-graph note of hundreds of megabytes holds one file's nodes at a
/// time and never the note itself.
pub fn pieces_of_point(repo: &Repository, point: &SavePoint<'_>) -> Result<(SaveMeta, Pieces), ReadError> {
    let budget = Budget::unlimited();
    let (meta, keys) = point
        .read_whole(&budget, |bytes| match bytes {
            WholeBytes::Slice(b) => serde_json::from_slice::<LegacyMeta>(b),
            WholeBytes::Stream(r) => serde_json::from_reader::<_, LegacyMeta>(r),
        })?
        .into_meta();
    let pieces = group(repo, &keys, &mut |push| {
        point.nodes::<AstNode>(&budget, push)?;
        Ok(())
    })?;
    Ok((meta, pieces))
}

/// Group the nodes `feed` delivers into pieces, keyed by `keys`.
fn group(
    repo: &Repository,
    keys: &HashMap<String, String>,
    feed: &mut dyn FnMut(&mut dyn FnMut(AstNode) -> NodeFlow) -> Result<(), ReadError>,
) -> Result<Pieces, ReadError> {
    let mut set = PieceSet::new(repo)?;
    let mut failed: Option<git2::Error> = None;
    {
        let mut grouper: Grouper<'_, '_, AstNode> = Grouper::new(&mut set, keys);
        feed(&mut |node| match grouper.push(node) {
            Ok(()) => NodeFlow::More,
            Err(e) => {
                failed = Some(e);
                NodeFlow::Done
            }
        })?;
        if let Some(e) = failed {
            return Err(e.into());
        }
        grouper.finish()?;
    }
    Ok(set.finish()?)
}

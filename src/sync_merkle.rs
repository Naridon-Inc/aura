//! Choosing the graph rows a cloud sync sends, one checkpoint at a time.
//!
//! The rows are the newest version of each node, the most recently written
//! first, capped — the rule [`super::GlobalSync`] has always applied. It used
//! to apply it to every checkpoint in the store at once, parsed whole and held
//! together: two gigabytes inside a post-commit hook on a twelve-note store.
//! [`MerkleSelector`] applies the same rule as checkpoints arrive newest
//! first, keeping only the rows it will send, so a sync holds one checkpoint's
//! node ids at a time and stops reading as soon as the batch is full.

use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet};
use std::io::{self, BufReader};

use git2::{Oid, Repository};
use serde::Deserialize;
use serde_json::json;

use crate::checkpoint_stream::{nodes_from_reader, CheckpointHeader, NodeFlow};
use crate::checkpoint_walk::human_bytes;
use crate::savepoint::read::{Budget, NodePath};
use crate::savepoint::{Limits, ReadError, SavePoint};

/// The parts of an AST node a graph row is made from. Everything else in the
/// node — signatures, doc comments, dependencies — is never built.
#[derive(Deserialize)]
pub(super) struct MerkleNode {
    node_id: String,
    kind: String,
    #[serde(default)]
    identifier: Option<String>,
    content_hash: String,
    children: Vec<String>,
    #[serde(default)]
    file_path: Option<String>,
}

impl NodePath for MerkleNode {
    fn node_path(&self) -> Option<&str> {
        self.file_path.as_deref()
    }
}

impl MerkleNode {
    pub(super) fn of(node: &crate::models::AstNode) -> Self {
        MerkleNode {
            node_id: node.node_id.clone(),
            kind: node.kind.clone(),
            identifier: node.identifier.clone(),
            content_hash: node.content_hash.clone(),
            children: node.children.clone(),
            file_path: node.file_path.clone(),
        }
    }
}

/// A node chosen for the batch. Ordered by `node_id` first, which is the
/// tiebreak among nodes from the same checkpoint.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Pick {
    node_id: String,
    content_hash: String,
    identifier: Option<String>,
    kind: String,
    file_path: Option<String>,
}

/// One graph row, exactly as the cloud upserts it. The single definition of
/// the wire shape — the worktree scan builds its rows here too.
pub(super) fn wire_row(
    node_id: &str,
    content_hash: &str,
    identifier: Option<&str>,
    kind: &str,
    file_path: Option<&str>,
    parent_hash: Option<&str>,
) -> serde_json::Value {
    json!({
        "node_id": node_id,
        "content_hash": content_hash,
        "identifier": identifier,
        "node_type": kind,
        "file_path": file_path,
        "parent_hash": parent_hash,
    })
}

/// Builds the capped graph batch from checkpoints fed newest first.
///
///   * **One row per node id, newest wins.** A node id already taken from a
///     newer checkpoint is passed over in every older one.
///   * **Newest first, then by node id.** Every node in a checkpoint carries
///     that checkpoint's time, so filling the batch checkpoint by checkpoint
///     — the smallest node ids first within each — is the same cut as sorting
///     every node by `(time desc, node_id)` and keeping the top of the list.
///   * **A fill continues where the last one stopped.** The nodes that did
///     not change only fill the room left over. Taken from the smallest id
///     every time they would be the same nodes every sync, so the first fill
///     starts after the id it is given and wraps round.
///   * **`parent_hash` runs the other way from `children`**, read from the
///     same checkpoint the row was taken from, so a row and its parent link
///     describe the same snapshot of the tree.
pub(super) struct MerkleSelector {
    cap: usize,
    seen: HashSet<String>,
    rows: Vec<(Pick, Option<String>)>,
    dropped: usize,
    /// The node id the first fill starts after; taken by that fill.
    fill_after: Option<String>,
    /// Where that fill stopped, when it left nodes behind.
    fill_stopped: Option<String>,
    filled: bool,
}

impl MerkleSelector {
    pub(super) fn new(cap: usize) -> Self {
        MerkleSelector {
            cap,
            seen: HashSet::new(),
            rows: Vec::new(),
            dropped: 0,
            fill_after: None,
            fill_stopped: None,
            filled: false,
        }
    }

    /// Start the fill after `node_id`, where the last synced one stopped.
    pub(super) fn filling_after(mut self, node_id: Option<String>) -> Self {
        self.fill_after = node_id;
        self
    }

    /// Where the next sync's fill should start, when this one's did not
    /// reach every node.
    pub(super) fn fill_stopped(&self) -> Option<String> {
        self.fill_stopped.clone()
    }

    /// Feed nodes that only fill the room left: the unchanged part of a save
    /// point, or a whole graph that does not say what changed. The first
    /// fill is the one that continues from the last sync; later ones, from
    /// older checkpoints, are cut like any other.
    pub(super) fn feed_fill<T, E>(
        &mut self,
        pass: impl FnMut(Option<&BTreeSet<String>>, &mut dyn FnMut(MerkleNode) -> NodeFlow) -> Result<T, E>,
    ) -> Result<T, E> {
        if self.filled {
            return self.feed(pass);
        }
        let (out, stopped) = self.feed_after(self.fill_after.clone(), pass)?;
        self.filled = true;
        self.fill_stopped = stopped;
        Ok(out)
    }

    pub(super) fn is_full(&self) -> bool {
        self.rows.len() >= self.cap
    }

    pub(super) fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Feed the next-older checkpoint. `pass` calls the sink once per node, in
    /// the checkpoint's order; it runs once, and a second time to find parent
    /// links when any of its nodes made the batch. A node's parent is in its
    /// own file, so the second run is handed the files the chosen nodes came
    /// from, and a pass that can read files one at a time need read only
    /// those; `None` means every file. A checkpoint whose pass fails changes
    /// nothing.
    pub(super) fn feed<T, E>(
        &mut self,
        pass: impl FnMut(Option<&BTreeSet<String>>, &mut dyn FnMut(MerkleNode) -> NodeFlow) -> Result<T, E>,
    ) -> Result<T, E> {
        self.feed_after(None, pass).map(|(out, _)| out)
    }

    /// [`Self::feed`], choosing the ids that follow `after`, wrapping round
    /// past the last. Also returns the furthest id chosen, when some were
    /// left behind.
    fn feed_after<T, E>(
        &mut self,
        after: Option<String>,
        mut pass: impl FnMut(Option<&BTreeSet<String>>, &mut dyn FnMut(MerkleNode) -> NodeFlow) -> Result<T, E>,
    ) -> Result<(T, Option<String>), E> {
        let room = self.cap.saturating_sub(self.rows.len());
        let seen = &self.seen;
        let mut fresh: HashSet<String> = HashSet::new();
        // A max-heap holding the first `room` new node ids met so far,
        // counting from `after`: `true` marks an id that comes round again
        // after the wrap, so sorts behind every id that follows `after`.
        let mut heap: BinaryHeap<(bool, Pick)> = BinaryHeap::with_capacity(room.min(4096) + 1);

        let out = pass(None, &mut |node: MerkleNode| {
            if seen.contains(&node.node_id) || fresh.contains(&node.node_id) {
                return NodeFlow::More;
            }
            fresh.insert(node.node_id.clone());
            if room == 0 {
                return NodeFlow::More;
            }
            let wrapped = after.as_deref().is_some_and(|after| node.node_id.as_str() <= after);
            let keep = heap.len() < room
                || heap
                    .peek()
                    .is_some_and(|(w, last)| (wrapped, &node.node_id) < (*w, &last.node_id));
            if keep {
                heap.push((wrapped, Pick {
                    node_id: node.node_id,
                    content_hash: node.content_hash,
                    identifier: node.identifier,
                    kind: node.kind,
                    file_path: node.file_path,
                }));
                if heap.len() > room {
                    heap.pop();
                }
            }
            NodeFlow::More
        })?;

        let stopped = if fresh.len() > heap.len() { heap.peek().map(|(_, p)| p.node_id.clone()) } else { None };
        let picked: Vec<Pick> = heap.into_vec().into_iter().map(|(_, pick)| pick).collect();
        let mut parent_of: HashMap<String, Option<String>> =
            picked.iter().map(|p| (p.content_hash.clone(), None)).collect();
        if !picked.is_empty() {
            let files: Option<BTreeSet<String>> = picked.iter().map(|p| p.file_path.clone()).collect();
            pass(files.as_ref(), &mut |node: MerkleNode| {
                if let (Some(files), Some(file)) = (&files, node.file_path.as_deref()) {
                    if !files.contains(file) {
                        return NodeFlow::More;
                    }
                }
                for child in &node.children {
                    if let Some(slot) = parent_of.get_mut(child) {
                        *slot = Some(node.content_hash.clone());
                    }
                }
                NodeFlow::More
            })?;
        }

        self.dropped += fresh.len() - picked.len();
        self.seen.extend(fresh);
        for pick in picked {
            let parent = parent_of.get(&pick.content_hash).cloned().flatten();
            self.rows.push((pick, parent));
        }
        Ok((out, stopped))
    }

    /// The batch, ordered by node id so a retry is byte-identical, and how
    /// many nodes the fed checkpoints held beyond the cap.
    pub(super) fn finish(self) -> (Vec<serde_json::Value>, usize) {
        let mut rows = self.rows;
        rows.sort_by(|a, b| a.0.node_id.cmp(&b.0.node_id));
        let rows = rows
            .into_iter()
            .map(|(p, parent)| {
                wire_row(
                    &p.node_id,
                    &p.content_hash,
                    p.identifier.as_deref(),
                    &p.kind,
                    p.file_path.as_deref(),
                    parent.as_deref(),
                )
            })
            .collect();
        (rows, self.dropped)
    }
}

/// Feed one checkpoint as the store walk opened it.
///
/// A save point built on an earlier one is fed in two groups: the files it
/// changed, then the rest, the second only while the batch has room. A
/// node's parent link is in its own file, so splitting a checkpoint by file
/// leaves every link whole; what it changes is that the nodes that changed
/// are chosen before the ones that did not — newest-changed first, which is
/// what the cap is for. The second group, like anything fed whole, is a
/// fill ([`MerkleSelector::feed_fill`]). When the second group
/// cannot be read, what the first chose stays chosen and the error is
/// returned, so nothing older is fed in place of the rest.
pub(super) fn feed_point(
    point: &SavePoint<'_>,
    budget: &Budget,
    select: &mut MerkleSelector,
) -> Result<CheckpointHeader, ReadError> {
    let pass = |only: Option<&BTreeSet<String>>,
                keep: &dyn Fn(&str) -> bool,
                sink: &mut dyn FnMut(MerkleNode) -> NodeFlow| match only {
        Some(files) => {
            let paths: Vec<&str> = files.iter().map(String::as_str).filter(|f| keep(f)).collect();
            point.nodes_in(budget, &paths, sink)
        }
        None => point.nodes_where(budget, keep, sink),
    };
    let changed: Vec<String> = match point.changes()? {
        Some(changes) => changes.into_iter().filter(|c| c.new.is_some()).map(|c| c.path).collect(),
        None => Vec::new(),
    };
    if changed.is_empty() {
        return select.feed_fill(|only, sink| pass(only, &|_| true, sink));
    }
    let changed_set: HashSet<&str> = changed.iter().map(String::as_str).collect();
    let header = select.feed(|only, sink| match only {
        Some(_) => pass(only, &|p| changed_set.contains(p), sink),
        None => point.nodes_in(budget, &changed.iter().map(String::as_str).collect::<Vec<_>>(), sink),
    })?;
    if select.is_full() {
        return Ok(header);
    }
    select.feed_fill(|only, sink| pass(only, &|p| !changed_set.contains(p), sink))
}

/// Feed the checkpoint in blob `oid` — the one this run just wrote.
///
/// A save point is read piece by piece, each held to `max_note_bytes`. A
/// legacy note under `max_note_bytes` is read like any other note. Over it,
/// it is streamed from the object store instead of inflated, which a freshly
/// written (loose) object always allows; a packed one does not, and that is
/// reported rather than worked around. `Err` is the sentence to show.
pub(super) fn feed_object(
    repo: &Repository,
    oid: Oid,
    max_note_bytes: u64,
    select: &mut MerkleSelector,
) -> Result<(), String> {
    let odb = repo.odb().map_err(|e| format!("the object store could not be opened ({e})"))?;
    let (size, _) = odb
        .read_header(oid)
        .map_err(|e| format!("the newest checkpoint could not be found ({e})"))?;
    let size = size as u64;
    let point = SavePoint::open(repo, oid).map_err(|e| format!("the newest checkpoint could not be read ({e})"))?;
    if !point.is_legacy() || size <= max_note_bytes {
        let budget = Budget::new(Limits { max_piece_bytes: max_note_bytes, ..Limits::NONE });
        return feed_point(&point, &budget, select)
            .map(|_| ())
            .map_err(|e| format!("the newest checkpoint could not be read ({e})"));
    }
    drop(point);
    select
        .feed_fill(|_, sink| {
            let (reader, _, _) = odb.reader(oid).map_err(|e| serde_json::Error::io(io::Error::other(e)))?;
            nodes_from_reader(BufReader::with_capacity(256 * 1024, reader), sink)
        })
        .map(|_| ())
        .map_err(|e| {
            format!(
                "the newest checkpoint is a {} note, over the {} read limit, and could not be streamed ({e})",
                human_bytes(size),
                human_bytes(max_note_bytes)
            )
        })
}

#[cfg(test)]
#[path = "sync_merkle_fill_tests.rs"]
mod fill_tests;

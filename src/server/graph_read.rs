//! What the dashboard reads from the checkpoint store, within limits.
//!
//! The dashboard used to load every checkpoint whole on each page load —
//! on a repo this old, 4.7 GB of notes held in memory to draw a list. Each
//! read here takes only what its page shows: headers for the list, the
//! newest graph up to a size a browser can draw, and for churn the files
//! each save point changed.

use std::time::{Duration, Instant};

use git2::Repository;

use crate::checkpoint::CheckpointStore;
use crate::checkpoint_stream::{CheckpointHeader, NodeFlow};
use crate::checkpoint_walk::{self, Oversized, ReadBudget, Visit};
use crate::models::AstNode;
use crate::savepoint::read::Budget;
use crate::savepoint::{Limits, ReadError};

/// Most graph a dashboard read inflates. A bigger graph would not draw, and
/// reading it would hold the server for minutes.
const GRAPH_BYTES: u64 = CheckpointStore::GRAPH_NOTE_MAX_BYTES;

/// How long the churn walk may take before it answers with what it has.
const CHURN_DEADLINE: Duration = Duration::from_secs(20);

/// Every checkpoint's header, newest first. One note is open at a time.
pub(super) fn all_headers(repo: &Repository) -> Vec<CheckpointHeader> {
    let mut out: Vec<CheckpointHeader> = Vec::new();
    if let Ok(notes) = repo.notes(Some(CheckpointStore::NOTES_REF)) {
        for (blob, _) in notes.flatten() {
            let Ok(point) = crate::savepoint::SavePoint::open(repo, blob) else { continue };
            if let Ok(header) = point.header() {
                out.push(header);
            }
        }
    }
    out.sort_by(|a, b| b.written_at_ms().cmp(&a.written_at_ms()));
    out
}

/// The newest checkpoint's nodes, as far as [`GRAPH_BYTES`] reaches.
pub(super) struct Newest {
    pub header: CheckpointHeader,
    pub nodes: Vec<AstNode>,
    /// Some files were left out to stay within the limit.
    pub partial: bool,
}

pub(super) fn newest_graph(repo: &Repository) -> Option<Newest> {
    let point = CheckpointStore::latest_save_point(repo)?;
    let budget = Budget::new(Limits {
        max_piece_bytes: GRAPH_BYTES,
        max_bytes: GRAPH_BYTES,
        deadline: None,
        skip_oversized: true,
    });
    let mut nodes: Vec<AstNode> = Vec::new();
    let header = match point.nodes::<AstNode>(&budget, &mut |n| {
        nodes.push(n);
        NodeFlow::More
    }) {
        Ok(header) => header,
        Err(ReadError::Budget(_)) => point.header().ok()?,
        Err(_) => return None,
    };
    let partial = budget.stopped().is_some() || budget.skipped() > 0;
    Some(Newest { header, nodes, partial })
}

/// What the churn walk saw.
pub(super) struct Churn {
    /// Checkpoints read.
    pub checkpoints: usize,
    /// The walk stopped at a limit before the oldest checkpoint.
    pub partial: bool,
}

/// Hand `seen` every node a checkpoint changed, newest checkpoint first.
///
/// A save point knows which files it changed, and only those files' nodes
/// are handed over: they are what that checkpoint churned. A checkpoint that
/// does not know — a legacy note, or the first save point — hands over every
/// node it holds, as every checkpoint did before.
pub(super) fn churn(repo: &Repository, mut seen: impl FnMut(AstNode)) -> Churn {
    let budget = ReadBudget {
        max_checkpoints: usize::MAX,
        max_note_bytes: GRAPH_BYTES,
        max_total_bytes: 8 * GRAPH_BYTES,
        deadline: Some(Instant::now() + CHURN_DEADLINE),
        oversized: Oversized::Skip,
    };
    let report = checkpoint_walk::walk_recent(repo, CheckpointStore::NOTES_REF, &budget, |note| {
        let changed = match note.point.changes() {
            Ok(changed) => changed,
            Err(_) => return Visit::Unreadable,
        };
        let read = match changed {
            Some(changes) => changes.iter().filter_map(|c| c.new).try_for_each(|piece| {
                for node in note.point.piece_nodes::<AstNode>(note.budget, piece)? {
                    seen(node);
                }
                Ok::<(), ReadError>(())
            }),
            None => note
                .nodes::<AstNode>(&mut |node| {
                    seen(node);
                    NodeFlow::More
                })
                .map(|_| ()),
        };
        match read {
            Ok(()) => Visit::Used,
            Err(_) => Visit::Unreadable,
        }
    });
    Churn { checkpoints: report.used, partial: !report.is_whole() }
}

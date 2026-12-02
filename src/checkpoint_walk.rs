//! A newest-first walk over the checkpoint store that knows when to stop.
//!
//! `CheckpointStore::get_all_checkpoints` inflates and parses every note and
//! keeps all of them: 4.7 GB on this repository, two gigabytes resident on a
//! twelve-note copy of another. Readers that answer a question — a graph
//! query, an `aura ask`, a cloud sync from the post-commit hook — never needed
//! all of that at once; they needed the newest notes, one at a time, until
//! they had an answer or ran out of budget.
//!
//! [`walk_recent`] gives them exactly that. It visits notes newest *write*
//! first (the order `refs/notes/aura`'s own history records), one note in
//! memory at a time, and stops at whichever limit in [`ReadBudget`] it meets
//! first. The [`WalkReport`] says which one, so a caller that got a partial
//! answer can say so instead of passing a smaller answer off as the whole.
//!
//! It visits exactly the notes `get_all_checkpoints` would read — the ones
//! the notes tree currently holds. A note that was later overwritten still
//! appears further back in the write log; it is recognised by its blob id
//! and skipped, so an old version is never mistaken for a second checkpoint.
//!
//! A note is handed over opened, not read: a save point's nodes are in its
//! pieces, and the visitor reads the ones it wants through the note's own
//! [`Budget`], which holds every piece to the per-note limit and the walk's
//! remaining total. A legacy note is the whole graph in one blob and is held
//! to the per-note limit before it is opened, as it always was.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use git2::{Oid, Repository};
use serde::de::DeserializeOwned;

use crate::checkpoint_stream::{CheckpointHeader, NodeFlow};
use crate::savepoint::read::{Budget, NodePath};
use crate::savepoint::{Limits, ReadError, SavePoint};

/// What to do with a note larger than [`ReadBudget::max_note_bytes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Oversized {
    /// Stop the walk there. For readers whose answer depends on order — the
    /// newest checkpoint per file is the authority, the newest version of a
    /// node wins — skipping one note would let an older one speak for it.
    Stop,
    /// Leave it out and carry on, counting it in the report.
    Skip,
    /// Read a legacy note over the limit as a stream, which never holds its
    /// bytes, and otherwise behave as [`Oversized::Stop`]. For a reader whose
    /// cost is the nodes it keeps — the same for a legacy note as for a save
    /// point of that tree, whose pieces each fit the limit.
    Stream,
}

/// How much of the store a walk may read.
#[derive(Debug, Clone)]
pub struct ReadBudget {
    /// Notes the visitor reports as used. Unreadable notes don't count.
    pub max_checkpoints: usize,
    /// The largest single note that will be inflated.
    pub max_note_bytes: u64,
    /// Inflated bytes across the whole walk.
    pub max_total_bytes: u64,
    /// Checked before each note is read.
    pub deadline: Option<Instant>,
    pub oversized: Oversized,
}

/// Why a walk ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalkStop {
    /// Every note in the store was visited (or skipped as oversized).
    Complete,
    /// The visitor said it had what it needed.
    Satisfied,
    /// `max_checkpoints` notes were used.
    Count,
    /// A note over `max_note_bytes` under [`Oversized::Stop`].
    NoteTooLarge { bytes: u64 },
    /// The next note would have gone past `max_total_bytes`.
    TotalBytes,
    /// The deadline passed.
    Deadline,
    /// The write log ran out before every note in the store was met — the
    /// notes ref was rebuilt by other tooling, or is not a write log at all.
    LogEnded,
}

/// What a walk did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalkReport {
    /// Notes the visitor used.
    pub used: usize,
    /// Notes in the store.
    pub total: usize,
    /// Oversized notes left out under [`Oversized::Skip`].
    pub skipped_oversized: usize,
    /// Files of save points whose piece was over the per-note limit, left
    /// out under [`Oversized::Skip`].
    pub skipped_pieces: usize,
    /// Notes the visitor could not use (not a checkpoint it could parse).
    pub unreadable: usize,
    pub bytes_read: u64,
    pub stop: WalkStop,
}

impl WalkReport {
    /// True when the visitor saw everything it would have seen with no budget
    /// at all: the whole store, or as much as it asked for.
    pub fn is_whole(&self) -> bool {
        self.skipped_oversized == 0
            && self.skipped_pieces == 0
            && matches!(self.stop, WalkStop::Complete | WalkStop::Satisfied)
    }

    /// True when the walk stopped at the very first note because it was too
    /// large to read — nothing was read at all.
    #[cfg(test)]
    pub fn newest_too_large(&self) -> Option<u64> {
        match self.stop {
            WalkStop::NoteTooLarge { bytes } if self.used == 0 && self.unreadable == 0 => Some(bytes),
            _ => None,
        }
    }

    /// One plain sentence on what was left unread, or `None` when nothing was.
    /// `count_is_whole` says whether stopping at the checkpoint limit is a
    /// complete answer for this caller (a fixed window) or a partial one.
    pub fn shortfall(&self, count_is_whole: bool) -> Option<String> {
        let read = format!(
            "{} of {} checkpoint{}",
            self.used,
            self.total,
            if self.total == 1 { "" } else { "s" }
        );
        let reason = match self.stop {
            WalkStop::Complete | WalkStop::Satisfied => None,
            WalkStop::Count if count_is_whole => None,
            WalkStop::Count => Some("the read limit was reached".to_string()),
            WalkStop::NoteTooLarge { bytes } => Some(format!(
                "the next one is a {} note, over the per-note read limit",
                human_bytes(bytes)
            )),
            WalkStop::TotalBytes => Some("the total read limit was reached".to_string()),
            WalkStop::Deadline => Some("the time limit was reached".to_string()),
            WalkStop::LogEnded => {
                Some("the rest are not in the notes ref's write history".to_string())
            }
        };
        let notes = (self.skipped_oversized > 0).then(|| {
            format!(
                "{} note{} over the per-note limit {} skipped",
                self.skipped_oversized,
                if self.skipped_oversized == 1 { "" } else { "s" },
                if self.skipped_oversized == 1 { "was" } else { "were" }
            )
        });
        let pieces = (self.skipped_pieces > 0).then(|| {
            format!(
                "{} file{} over the per-note limit {} left out",
                self.skipped_pieces,
                if self.skipped_pieces == 1 { "" } else { "s" },
                if self.skipped_pieces == 1 { "was" } else { "were" }
            )
        });
        let skipped = match (notes, pieces) {
            (Some(n), Some(p)) => Some(format!("{n}; {p}")),
            (n, p) => n.or(p),
        };
        match (reason, skipped) {
            (None, None) => None,
            (Some(r), None) => Some(format!("Read the newest {read}; stopped because {r}.")),
            (None, Some(s)) => Some(format!("Read {read}; {s}.")),
            (Some(r), Some(s)) => Some(format!("Read the newest {read}; {s}; stopped because {r}.")),
        }
    }
}

/// `137 MB`, `64 MiB`-style sizes for the sentences above.
pub fn human_bytes(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    let mb = bytes as f64 / MB;
    if mb >= 10.0 {
        format!("{:.0} MB", mb)
    } else if mb >= 1.0 {
        format!("{:.1} MB", mb)
    } else {
        format!("{} KB", (bytes / 1024).max(1))
    }
}

/// What the visitor made of one note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visit {
    /// Used it; counts toward `max_checkpoints`.
    Used,
    /// Could not use it (did not parse); does not count.
    Unreadable,
    /// Used it, and needs nothing more.
    Enough,
}

/// One note, as the walk hands it over: opened, with what reading it may
/// spend.
pub struct Note<'a, 'r> {
    pub point: &'a SavePoint<'r>,
    /// Every read of this note's nodes goes through this.
    pub budget: &'a Budget,
    /// Newer notes (or files of newer save points) this walk has already
    /// left out as oversized. A reader whose answer depends on order stops
    /// using notes once this is non-zero.
    pub skipped_before: usize,
}

impl Note<'_, '_> {
    /// Id, agent, intent, time and node count.
    pub fn header(&self) -> Result<CheckpointHeader, ReadError> {
        self.point.header()
    }

    /// Every node, one file in memory at a time.
    pub fn nodes<N: DeserializeOwned>(
        &self,
        sink: &mut dyn FnMut(N) -> NodeFlow,
    ) -> Result<CheckpointHeader, ReadError> {
        self.point.nodes(self.budget, sink)
    }

    /// The nodes of the files `keep` accepts; a save point's other files are
    /// never read.
    pub fn nodes_where<N: DeserializeOwned + NodePath>(
        &self,
        keep: &dyn Fn(&str) -> bool,
        sink: &mut dyn FnMut(N) -> NodeFlow,
    ) -> Result<CheckpointHeader, ReadError> {
        self.point.nodes_where(self.budget, keep, sink)
    }
}

/// Consecutive write-log commits that may pass without yielding a current
/// note before the walk gives up. Overwrites and deletions produce such
/// commits; a long run of them means the log is not telling us anything.
const BARREN_LIMIT: usize = 4096;

/// Walk `notes_ref` newest write first, within `budget`.
pub fn walk_recent(
    repo: &Repository,
    notes_ref: &str,
    budget: &ReadBudget,
    visit: impl FnMut(&Note<'_, '_>) -> Visit,
) -> WalkReport {
    walk_recent_except(repo, notes_ref, budget, &[], visit)
}

/// [`walk_recent`], with the notes whose blobs are in `already_read` taken as
/// read by the caller: they count as used, in their place in the order, and
/// are never inflated again.
pub fn walk_recent_except(
    repo: &Repository,
    notes_ref: &str,
    budget: &ReadBudget,
    already_read: &[Oid],
    mut visit: impl FnMut(&Note<'_, '_>) -> Visit,
) -> WalkReport {
    let mut report = WalkReport {
        used: 0,
        total: 0,
        skipped_oversized: 0,
        skipped_pieces: 0,
        unreadable: 0,
        bytes_read: 0,
        stop: WalkStop::Complete,
    };

    // annotated commit (hex, as the notes tree names it, fanout removed) →
    // the blob currently attached. Listing it reads tree entries only.
    let mut current: HashMap<String, Oid> = HashMap::new();
    if let Ok(notes) = repo.notes(Some(notes_ref)) {
        for (blob, annotated) in notes.flatten() {
            current.insert(annotated.to_string(), blob);
        }
    }
    report.total = current.len();
    if current.is_empty() {
        return report;
    }

    let Some(mut commit) = repo
        .find_reference(notes_ref)
        .ok()
        .and_then(|r| r.peel_to_commit().ok())
    else {
        report.stop = WalkStop::LogEnded;
        return report;
    };
    let Ok(odb) = repo.odb() else {
        report.stop = WalkStop::LogEnded;
        return report;
    };

    let mut met: HashSet<String> = HashSet::new();
    let mut barren = 0usize;

    loop {
        let Ok(tree) = commit.tree() else { break };
        let parent_tree = commit.parent(0).ok().and_then(|p| p.tree().ok());
        let Ok(diff) = repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), None) else {
            break;
        };

        // The notes this commit wrote that are still the current note for
        // their commit. Normally exactly one.
        let mut fresh: Vec<(Oid, u64)> = Vec::new();
        for delta in diff.deltas() {
            if !matches!(delta.status(), git2::Delta::Added | git2::Delta::Modified) {
                continue;
            }
            let Some(path) = delta.new_file().path().and_then(|p| p.to_str()) else {
                continue;
            };
            let key: String = path.chars().filter(|c| *c != '/').collect();
            let blob = delta.new_file().id();
            if current.get(&key) != Some(&blob) || met.contains(&key) {
                continue;
            }
            // Only a commit id names a note; anything else in the tree is not one.
            if Oid::from_str(&key).is_err() {
                continue;
            }
            met.insert(key);
            let size = odb.read_header(blob).map(|(s, _)| s as u64).unwrap_or(0);
            fresh.push((blob, size));
        }

        // More than one means a merge or an import; order the batch by the
        // checkpoints' own timestamps, reading only notes that fit.
        if fresh.len() > 1 {
            let mut keyed: Vec<(u64, (Oid, u64))> = fresh
                .into_iter()
                .map(|entry| {
                    let at = if entry.1 <= budget.max_note_bytes {
                        SavePoint::open(repo, entry.0)
                            .ok()
                            .and_then(|p| p.header().ok())
                            .map(|h| h.written_at_ms())
                            .unwrap_or(0)
                    } else {
                        0
                    };
                    (at, entry)
                })
                .collect();
            keyed.sort_by(|a, b| b.0.cmp(&a.0));
            fresh = keyed.into_iter().map(|(_, e)| e).collect();
        }

        barren = if fresh.is_empty() { barren + 1 } else { 0 };

        for (blob, size) in fresh {
            if budget.deadline.is_some_and(|d| Instant::now() >= d) {
                report.stop = WalkStop::Deadline;
                return report;
            }
            if report.used >= budget.max_checkpoints {
                report.stop = WalkStop::Count;
                return report;
            }
            if already_read.contains(&blob) {
                report.used += 1;
                continue;
            }
            // Only a legacy note is this large (a manifest never is), and
            // under `Stream` it is read without being held.
            let streamed = size > budget.max_note_bytes && budget.oversized == Oversized::Stream;
            if size > budget.max_note_bytes && !streamed {
                match budget.oversized {
                    Oversized::Stop | Oversized::Stream => {
                        report.stop = WalkStop::NoteTooLarge { bytes: size };
                        return report;
                    }
                    Oversized::Skip => {
                        report.skipped_oversized += 1;
                        continue;
                    }
                }
            }
            if report.bytes_read.saturating_add(size) > budget.max_total_bytes {
                report.stop = WalkStop::TotalBytes;
                return report;
            }
            let Ok(point) = SavePoint::open(repo, blob) else {
                report.unreadable += 1;
                continue;
            };
            if streamed && !point.is_legacy() {
                report.stop = WalkStop::NoteTooLarge { bytes: size };
                return report;
            }
            // A legacy note's one read is the note itself, admitted above; a
            // save point's are its pieces, each held to the per-note limit and
            // all of them to what is left of the total.
            let legacy = point.is_legacy();
            let left = budget.max_total_bytes.saturating_sub(report.bytes_read);
            let note_budget = Budget::new(Limits {
                max_piece_bytes: budget.max_note_bytes,
                max_bytes: if legacy { left } else { left.saturating_sub(size) },
                deadline: budget.deadline,
                skip_oversized: budget.oversized == Oversized::Skip,
            });
            let note_budget = if budget.oversized == Oversized::Stream { note_budget.streaming_whole() } else { note_budget };
            let outcome = visit(&Note {
                point: &point,
                budget: &note_budget,
                skipped_before: report.skipped_oversized + report.skipped_pieces,
            });
            drop(point);
            report.bytes_read += if legacy { size } else { size + note_budget.read() };
            report.skipped_pieces += note_budget.skipped();
            if let Some(stop) = note_budget.stopped() {
                // Stopped partway through a save point. What the visitor took
                // from it still counts; nothing older is read.
                if matches!(outcome, Visit::Used | Visit::Enough) {
                    report.used += 1;
                }
                report.stop = stop;
                return report;
            }
            match outcome {
                Visit::Used => report.used += 1,
                Visit::Unreadable => report.unreadable += 1,
                Visit::Enough => {
                    report.used += 1;
                    report.stop = WalkStop::Satisfied;
                    return report;
                }
            }
        }

        if met.len() >= report.total {
            report.stop = WalkStop::Complete;
            return report;
        }
        if barren >= BARREN_LIMIT {
            break;
        }
        match commit.parent(0) {
            Ok(parent) => commit = parent,
            Err(_) => break,
        }
    }

    report.stop = WalkStop::LogEnded;
    report
}

#[cfg(test)]
#[path = "checkpoint_walk_tests.rs"]
mod tests;

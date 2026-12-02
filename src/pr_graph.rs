//! What a review reads from the newest save point.
//!
//! A review needs three things from it: the intent it was written with, who
//! calls the changed symbols (blast radius), and what each symbol calls (for
//! layer rules). None of that needs a node's body, so nodes are read as just
//! their name and the names they call, file by file, within a size limit and
//! a deadline. A save point too big to read whole used to switch the intent
//! and blast-radius checks off; now each file is read on its own and only an
//! oversized one is left out — and the review says so.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use git2::Repository;
use serde::Deserialize;

use crate::checkpoint::CheckpointStore;
use crate::checkpoint_stream::{CheckpointHeader, NodeFlow};
use crate::models::DependencyUri;
use crate::savepoint::read::Budget;
use crate::savepoint::Limits;

/// How long the review may spend reading the graph.
const GRAPH_DEADLINE: Duration = Duration::from_secs(30);

/// A node as the review reads it.
#[derive(Deserialize)]
struct Slim {
    #[serde(default)]
    identifier: Option<String>,
    #[serde(default)]
    dependencies: Vec<DependencyUri>,
}

/// What the review learned from the newest save point.
pub(super) struct ReviewGraph {
    pub header: CheckpointHeader,
    /// Symbols, not themselves changed, that call one of the changed ones.
    pub tainted: HashSet<String>,
    /// What each symbol calls, by name — kept only when a layer rule needs
    /// to follow calls. The first node with a name wins, as a search of the
    /// node list in order would find it.
    pub calls: HashMap<String, Vec<DependencyUri>>,
    /// Why some of the graph was not read, when some was not.
    pub shortfall: Option<String>,
}

/// Read the newest save point for a review of `changed` symbols. `None` when
/// there is no save point, or it is a legacy note too large to read.
pub(super) fn read(repo: &Repository, changed: &[String], keep_calls: bool) -> Result<Option<ReviewGraph>, String> {
    let Some(point) = CheckpointStore::latest_save_point(repo) else { return Ok(None) };
    let cap = CheckpointStore::GRAPH_NOTE_MAX_BYTES;
    if point.is_legacy() && point.full_bytes() > cap {
        return Err(format!(
            "the newest checkpoint is {} MB, over the {} MB read limit; \
             intent and blast-radius checks ran without it",
            point.full_bytes() / (1024 * 1024),
            cap / (1024 * 1024),
        ));
    }
    let header = point.header().map_err(|e| format!("the newest checkpoint could not be read ({e})"))?;
    let budget = Budget::new(Limits {
        max_piece_bytes: cap,
        max_bytes: u64::MAX,
        deadline: Some(Instant::now() + GRAPH_DEADLINE),
        skip_oversized: true,
    });

    let changed_set: HashSet<&str> = changed.iter().map(String::as_str).collect();
    let mut tainted: HashSet<String> = HashSet::new();
    let mut calls: HashMap<String, Vec<DependencyUri>> = HashMap::new();
    let read = point.nodes::<Slim>(&budget, &mut |node| {
        if let Some(ident) = node.identifier {
            if !changed_set.contains(ident.as_str())
                && node.dependencies.iter().any(|d| changed_set.contains(d.name.as_str()))
            {
                tainted.insert(ident.clone());
            }
            if keep_calls {
                calls.entry(ident).or_insert(node.dependencies);
            }
        }
        NodeFlow::More
    });

    let shortfall = match read {
        Ok(_) if budget.skipped() == 0 => None,
        Ok(_) => Some(format!(
            "{} file{} of the newest save point {} over the {} MB read limit and {} left out of the blast radius",
            budget.skipped(),
            if budget.skipped() == 1 { "" } else { "s" },
            if budget.skipped() == 1 { "was" } else { "were" },
            cap / (1024 * 1024),
            if budget.skipped() == 1 { "was" } else { "were" },
        )),
        Err(e) => Some(format!(
            "reading the newest save point stopped early ({e}); the blast radius counts what was read"
        )),
    };
    Ok(Some(ReviewGraph { header, tainted, calls, shortfall }))
}

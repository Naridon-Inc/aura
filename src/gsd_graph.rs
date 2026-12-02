//! What planning and goal proving read from a save point.
//!
//! A proof asks after a handful of names, a symbol catalog after every name
//! and its kind, a plan after the first few nodes. None of them needs the
//! whole graph in memory, so each reads the save point a file at a time and
//! keeps only its answer. Nothing is left out: a node that was not read
//! would prove as "isn't in the code yet", so these reads have no size limit
//! — one piece (or one legacy note) is in memory at a time.

use std::collections::HashSet;

use serde::Deserialize;

use crate::checkpoint_stream::NodeFlow;
use crate::models::AstNode;
use crate::savepoint::read::Budget;
use crate::savepoint::{ReadError, SavePoint};

/// A node read for its name and kind only.
#[derive(Deserialize)]
struct Named {
    #[serde(default)]
    identifier: Option<String>,
    #[serde(default)]
    kind: String,
}

/// Every distinct name in the save point with the kind of its first node,
/// in the order the nodes are stored.
pub(super) fn symbols(point: &SavePoint<'_>) -> Result<Vec<(String, String)>, ReadError> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<(String, String)> = Vec::new();
    point.nodes::<Named>(&Budget::unlimited(), &mut |node| {
        if let Some(ident) = node.identifier.filter(|i| !i.is_empty()) {
            if seen.insert(ident.clone()) {
                out.push((ident, node.kind));
            }
        }
        NodeFlow::More
    })?;
    Ok(out)
}

/// The first node carrying each of `names`, as a search of the node list in
/// order would find it.
pub(super) fn nodes_named(point: &SavePoint<'_>, names: &HashSet<&str>) -> Result<Vec<AstNode>, ReadError> {
    let mut found: HashSet<String> = HashSet::new();
    let mut out: Vec<AstNode> = Vec::new();
    point.nodes::<AstNode>(&Budget::unlimited(), &mut |node| {
        if let Some(ident) = node.identifier.as_deref() {
            if names.contains(ident) && found.insert(ident.to_string()) {
                out.push(node);
            }
        }
        if found.len() == names.len() {
            NodeFlow::Done
        } else {
            NodeFlow::More
        }
    })?;
    Ok(out)
}

/// The first `count` nodes.
pub(super) fn first_nodes(point: &SavePoint<'_>, count: usize) -> Result<Vec<AstNode>, ReadError> {
    let mut out: Vec<AstNode> = Vec::new();
    if count == 0 {
        return Ok(out);
    }
    point.nodes::<AstNode>(&Budget::unlimited(), &mut |node| {
        out.push(node);
        if out.len() >= count {
            NodeFlow::Done
        } else {
            NodeFlow::More
        }
    })?;
    Ok(out)
}

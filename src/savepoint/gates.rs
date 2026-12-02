//! What the commit gates ask of a capture, answered from what changed.
//!
//! The gates were written against two whole graphs in memory — the previous
//! checkpoint's and the new one's — and each of their answers depends on the
//! whole of both. Every answer here is the same one, computed from the files
//! that changed plus the unchanged files that could make a difference. An
//! unchanged file's nodes are the same on both sides, so it can only matter
//! through a name it shares with a changed one, and [`super::search`] finds
//! those files by searching their source for the name.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde::Deserialize;

use super::capture::{Captured, State};
use super::read::{Budget, ReadError};
use super::search::Mentions;
use crate::checkpoint_stream::NodeFlow;
use crate::deletion_guard;
use crate::edge_delta::{self, EdgeDelta};
use crate::intent_alignment::{self, Alignment, Stated};
use crate::models::{AstNode, DependencyUri};

/// The three judgements that compare this save point with the previous one.
#[derive(Debug, Default)]
pub struct Review {
    /// Named nodes the previous save point had and this one has nowhere —
    /// the deletion guard's list, in the previous save point's order.
    pub deleted: Vec<String>,
    /// Dependency edges that changed on nodes both sides have, within the
    /// files this commit writes.
    pub edges: EdgeDelta,
    /// Previous nodes that depend on a node this commit changed.
    pub tainted: Vec<String>,
}

impl<'r> Captured<'r> {
    /// Compare with the previous save point. `None` when there is none, and
    /// so nothing to compare with.
    pub fn review(&self) -> Result<Option<Review>, ReadError> {
        let Some(prior) = &self.prior else { return Ok(None) };
        let budget = Budget::unlimited();

        // The previous nodes of every file parsed again or gone, in path
        // order, then the previous loose nodes — the part of the previous
        // graph this capture did not carry over unchanged.
        let compared = |piece| -> Result<Vec<AstNode>, ReadError> {
            Ok(prior.point.piece_nodes::<Compared>(&budget, piece)?.into_iter().map(AstNode::from).collect())
        };
        let mut old: BTreeMap<&str, Vec<AstNode>> = BTreeMap::new();
        for file in &self.files {
            if let State::Parsed { old: Some(piece) } = file.state {
                old.insert(file.path.as_str(), compared(piece)?);
            }
        }
        for (path, piece) in &self.removed {
            old.insert(path.as_str(), compared(*piece)?);
        }
        // The previous loose piece: nodes that cannot live under a tree path.
        let old_loose: Vec<AstNode> = match prior.pieces.loose.as_deref() {
            Some(id) => compared(git2::Oid::from_str(id)?)?,
            None => Vec::new(),
        };
        let changed_old = || old.values().flatten().chain(old_loose.iter());

        let fresh_names: HashSet<&str> = self.fresh.iter().filter_map(|n| n.identifier.as_deref()).collect();

        // Deletion guard: a previous name is gone if no new node has it. New
        // nodes are the fresh ones plus the unchanged files' — so a name not
        // among the fresh ones is looked for in unchanged files.
        let candidates: Vec<Option<&str>> = changed_old().map(|n| n.identifier.as_deref()).collect();
        let deletion_names: HashSet<&str> = candidates
            .iter()
            .flatten()
            .copied()
            .filter(|name| !deletion_guard::is_ignorable_identifier(name) && !fresh_names.contains(name))
            .collect();

        // Edge delta: each commit node is matched to the first previous node
        // with its file and name, else the first with its name anywhere. A
        // name the file's own previous piece does not have is looked for in
        // unchanged files.
        let reused_touched: BTreeSet<&str> = self
            .files
            .iter()
            .filter(|f| matches!(f.state, State::Reused { .. }) && self.touched.contains(&f.path))
            .map(|f| f.path.as_str())
            .collect();
        let old_keys: HashSet<(&str, &str)> = changed_old()
            .filter_map(|n| Some((n.file_path.as_deref().unwrap_or(""), n.identifier.as_deref()?)))
            .collect();
        let edge_names: HashSet<&str> = self
            .commit_nodes
            .iter()
            .filter(|n| !n.file_path.as_deref().is_some_and(|p| reused_touched.contains(p)))
            .filter_map(|n| {
                let name = n.identifier.as_deref()?;
                let key = (n.file_path.as_deref().unwrap_or(""), name);
                (!old_keys.contains(&key)).then_some(name)
            })
            .collect();

        // Blast radius: a fresh node is modified unless some previous node has
        // its name and hash. Previous nodes with its name live in the changed
        // files or in unchanged files whose source holds the name.
        let old_pairs: HashSet<(&str, &str)> = changed_old()
            .filter_map(|n| Some((n.identifier.as_deref()?, n.content_hash.as_str())))
            .collect();
        let blast_names: HashSet<&str> = self
            .fresh
            .iter()
            .filter_map(|n| {
                let name = n.identifier.as_deref()?;
                (!old_pairs.contains(&(name, n.content_hash.as_str()))).then_some(name)
            })
            .collect();

        let needles: BTreeSet<&str> =
            deletion_names.iter().chain(edge_names.iter()).chain(blast_names.iter()).copied().collect();
        let mentions = Mentions::find(self.repo, &self.workdir, &self.files, &needles);
        let mut unchanged: BTreeMap<usize, Vec<AstNode>> = BTreeMap::new();
        for i in mentions.all_files() {
            if let State::Reused { piece: Some(piece), .. } = self.files[i].state {
                unchanged.insert(i, compared(piece)?);
            }
        }
        let unchanged_with = |names: &HashSet<&str>| -> Vec<usize> {
            mentions.files_with_any(names).into_iter().filter(|i| unchanged.contains_key(i)).collect()
        };

        // Deletion guard.
        let mut still_there: HashSet<&str> = HashSet::new();
        for i in unchanged_with(&deletion_names) {
            for node in &unchanged[&i] {
                if let Some(name) = node.identifier.as_deref().filter(|n| deletion_names.contains(n)) {
                    still_there.insert(name);
                }
            }
        }
        let staged: HashSet<String> = candidates
            .iter()
            .flatten()
            .filter(|name| fresh_names.contains(*name) || still_there.contains(*name))
            .map(|name| name.to_string())
            .collect();
        let deleted = deletion_guard::detect_deleted_nodes(candidates.iter().copied(), &staged);

        // Edge delta, over the previous graph narrowed to what can match.
        let mut old_side: BTreeMap<&str, Vec<&AstNode>> = BTreeMap::new();
        for (path, nodes) in &old {
            old_side.insert(path, nodes.iter().collect());
        }
        for node in &self.commit_nodes {
            if let Some(path) = node.file_path.as_deref().filter(|p| reused_touched.contains(p)) {
                old_side.entry(path).or_default().push(node);
            }
        }
        for i in unchanged_with(&edge_names) {
            let path = self.files[i].path.as_str();
            if !old_side.contains_key(path) {
                old_side.insert(path, unchanged[&i].iter().collect());
            }
        }
        let edges = edge_delta::diff_edges(
            old_side.values().flatten().copied().chain(old_loose.iter()),
            &self.commit_nodes,
        )
        .within_files(&self.touched);

        // Blast radius.
        let mut pairs = old_pairs;
        for i in unchanged_with(&blast_names) {
            for node in &unchanged[&i] {
                if let Some(name) = node.identifier.as_deref() {
                    pairs.insert((name, node.content_hash.as_str()));
                }
            }
        }
        let modified: HashSet<&str> = self
            .fresh
            .iter()
            .filter_map(|n| {
                let name = n.identifier.as_deref()?;
                (!pairs.contains(&(name, n.content_hash.as_str()))).then_some(name)
            })
            .collect();
        let mut dependents: BTreeMap<&str, &[AstNode]> =
            old.iter().map(|(path, nodes)| (*path, nodes.as_slice())).collect();
        for i in unchanged_with(&modified) {
            dependents.insert(self.files[i].path.as_str(), unchanged[&i].as_slice());
        }
        let mut tainted: Vec<String> = Vec::new();
        if !modified.is_empty() {
            for node in dependents.values().copied().flatten().chain(old_loose.iter()) {
                let Some(name) = node.identifier.as_deref() else { continue };
                if node.dependencies.iter().any(|d| modified.contains(d.name.as_str()))
                    && !tainted.iter().any(|t| t == name)
                {
                    tainted.push(name.to_string());
                }
            }
        }

        Ok(Some(Review { deleted, edges, tainted }))
    }

    /// The names of the commit's own nodes, in index order.
    pub fn commit_symbols(&self) -> Vec<String> {
        self.commit_nodes.iter().filter_map(|n| n.identifier.clone()).collect()
    }

    /// The files the commit's own nodes are in, in index order; the files it
    /// writes when none of them has nodes.
    pub fn commit_files(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for path in self.commit_nodes.iter().filter_map(|n| n.file_path.as_ref()) {
            if !out.contains(path) {
                out.push(path.clone());
            }
        }
        if out.is_empty() {
            out = self.touched.iter().cloned().collect();
        }
        out
    }

    /// Does the stated reason connect to the change?
    ///
    /// The same verdict as asking it of the whole save point — every name
    /// and every file in it — but the cheap connections are tried first: the
    /// commit's own names, then file names, which are free to list. Only a
    /// reason that matches neither has every name in the save point read, and
    /// then only the names. When a name does connect, the one reported may
    /// be the commit's own rather than the first in the repository.
    pub fn alignment(&self, stated: &Stated) -> Result<Alignment, ReadError> {
        let symbols = self.commit_symbols();
        let found = intent_alignment::align(stated, &symbols, &[]);
        if found.is_aligned() {
            return Ok(found);
        }
        let budget = Budget::unlimited();
        let point = self.point();
        let files = point.files(&budget)?;
        let found = intent_alignment::align(stated, &[], &files);
        if found.is_aligned() {
            return Ok(found);
        }

        let haystack = stated.searchable();
        let words = Words::of(&haystack);
        let mut seen: HashSet<String> = HashSet::new();
        let mut named: Option<String> = None;
        point.nodes::<Named>(&budget, &mut |node| {
            let Some(name) = node.identifier else { return NodeFlow::More };
            if seen.contains(&name) {
                return NodeFlow::More;
            }
            if words.mention(&haystack, &name) {
                named = Some(name);
                return NodeFlow::Done;
            }
            seen.insert(name);
            NodeFlow::More
        })?;
        Ok(named.map(Alignment::NamesTheSymbol).unwrap_or(Alignment::Unrelated))
    }

    /// The first `limit` distinct top-level definitions in the save point, in
    /// path order, with their files — what the awareness feed announces as
    /// landed. Reads pieces only until it has them.
    pub fn first_definitions(&self, limit: usize) -> Result<Vec<(Option<String>, String)>, ReadError> {
        let mut out: Vec<(Option<String>, String)> = Vec::new();
        if limit == 0 {
            return Ok(out);
        }
        let mut seen: HashSet<String> = HashSet::new();
        self.point().nodes::<Definition>(&Budget::unlimited(), &mut |node| {
            let Some(name) = node.identifier else { return NodeFlow::More };
            if name.is_empty() || name.eq_ignore_ascii_case("anonymous") || name.starts_with("__") || !node.top_level {
                return NodeFlow::More;
            }
            // Definitions only — not call sites, locals or expressions.
            let k = node.kind.as_str();
            let is_definition = ["function", "method", "class", "struct", "interface", "enum", "trait"]
                .iter()
                .any(|d| k.contains(d));
            if is_definition && seen.insert(name.clone()) {
                out.push((node.file_path, name));
                if out.len() >= limit {
                    return NodeFlow::Done;
                }
            }
            NodeFlow::More
        })?;
        Ok(out)
    }
}

/// A previous node, read for what the gates compare: its name, file, hash
/// and dependencies. Its children, signature and docs are never built, so
/// the previous side of a commit that re-parses everything costs a fraction
/// of the graph it was read from.
#[derive(Deserialize)]
struct Compared {
    #[serde(default)]
    identifier: Option<String>,
    #[serde(default)]
    file_path: Option<String>,
    #[serde(default)]
    content_hash: String,
    #[serde(default)]
    dependencies: Vec<DependencyUri>,
}

impl From<Compared> for AstNode {
    fn from(n: Compared) -> Self {
        AstNode {
            node_id: String::new(),
            kind: String::new(),
            identifier: n.identifier,
            content_hash: n.content_hash,
            children: Vec::new(),
            // Whether a dependency's location is known is all an edge
            // compares, so the location itself is not kept.
            dependencies: n
                .dependencies
                .into_iter()
                .map(|d| DependencyUri { name: d.name, uri: d.uri.map(|_| String::new()) })
                .collect(),
            contains_secret: false,
            is_stub: false,
            derived_from: None,
            confidence: 0.0,
            file_path: n.file_path,
            start_line: None,
            end_line: None,
            signature: None,
            doc_comment: None,
            top_level: true,
        }
    }
}

/// A node read for its name alone.
#[derive(Deserialize)]
struct Named {
    #[serde(default)]
    identifier: Option<String>,
}

fn visible() -> bool {
    true
}

/// A node read for what the awareness feed needs.
#[derive(Deserialize)]
struct Definition {
    #[serde(default)]
    identifier: Option<String>,
    kind: String,
    #[serde(default)]
    file_path: Option<String>,
    #[serde(default = "visible")]
    top_level: bool,
}

/// The words of a reason, for checking a name against it quickly.
///
/// [`intent_alignment::mentions`] asks for the name between word boundaries.
/// For a name made only of word characters that holds exactly when the name
/// is one of the reason's whole words, so those names are a set lookup; any
/// other name is asked the regular way.
struct Words {
    words: HashSet<String>,
    word_only: regex::Regex,
}

impl Words {
    fn of(haystack_lower: &str) -> Self {
        let word = regex::Regex::new(r"\w+").expect("a constant pattern");
        let words = word.find_iter(haystack_lower).map(|m| m.as_str().to_string()).collect();
        Words { words, word_only: regex::Regex::new(r"^\w+$").expect("a constant pattern") }
    }

    fn mention(&self, haystack_lower: &str, name: &str) -> bool {
        let needle = name.trim().to_lowercase();
        if needle.is_empty() {
            return false;
        }
        if self.word_only.is_match(&needle) {
            return self.words.contains(&needle);
        }
        intent_alignment::mentions(haystack_lower, name)
    }
}

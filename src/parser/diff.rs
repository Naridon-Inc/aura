//! Which symbols an edit added, deleted, modified or renamed.
//!
//! Each new symbol is paired with an old one in two passes: first the oldest
//! unpaired old symbol of the same name and kind, then, for what is left, the
//! oldest unpaired old symbol with the same structural identity (a rename).
//! What stays unpaired was added or deleted.
//!
//! This used to scan every old symbol for every new one, twice: on main.rs,
//! with about ten thousand symbols a side, that was a hundred million string
//! comparisons on the edit gate's critical path. Looking candidates up by key
//! instead pairs the same symbols in the same order, so the result is
//! identical, in time that grows with the file rather than its square.

use std::collections::{HashMap, VecDeque};

use crate::models::AstNode;

/// The four things the diff compares a symbol by.
#[derive(Clone, Copy, Debug)]
pub struct DiffKey<'a> {
    pub node_id: &'a str,
    pub kind: &'a str,
    pub identifier: Option<&'a str>,
    pub content_hash: &'a str,
}

impl<'a> DiffKey<'a> {
    pub fn of(node: &'a AstNode) -> Self {
        DiffKey {
            node_id: &node.node_id,
            kind: &node.kind,
            identifier: node.identifier.as_deref(),
            content_hash: &node.content_hash,
        }
    }

    fn name(&self) -> String {
        self.identifier.unwrap_or("anonymous").to_string()
    }
}

/// `(name, action)` for every change from `old` to `new`: modified and
/// renamed in the order of `new`, then added in the order of `new`, then
/// deleted in the order of `old`.
pub fn diff_keys(old: &[DiffKey], new: &[DiffKey]) -> Vec<(String, String)> {
    let mut changes = Vec::new();
    let mut old_paired = vec![false; old.len()];
    let mut new_paired = vec![false; new.len()];

    // Pass 1: same name and kind. A queue per key, oldest first, holds
    // exactly the old symbols the scan would still find unpaired.
    let mut by_name: HashMap<(Option<&str>, &str), VecDeque<usize>> = HashMap::new();
    for (i, k) in old.iter().enumerate() {
        by_name.entry((k.identifier, k.kind)).or_default().push_back(i);
    }
    for (ni, nk) in new.iter().enumerate() {
        if let Some(oi) = by_name.get_mut(&(nk.identifier, nk.kind)).and_then(VecDeque::pop_front) {
            old_paired[oi] = true;
            new_paired[ni] = true;
            if old[oi].content_hash != nk.content_hash {
                changes.push((nk.name(), "modified".to_string()));
            }
        }
    }

    // Pass 2: same structural identity, among what pass 1 left.
    let mut by_identity: HashMap<&str, VecDeque<usize>> = HashMap::new();
    for (i, k) in old.iter().enumerate() {
        if !old_paired[i] {
            by_identity.entry(k.node_id).or_default().push_back(i);
        }
    }
    for (ni, nk) in new.iter().enumerate() {
        if new_paired[ni] {
            continue;
        }
        if let Some(oi) = by_identity.get_mut(nk.node_id).and_then(VecDeque::pop_front) {
            old_paired[oi] = true;
            new_paired[ni] = true;
            changes.push((format!("{} -> {}", old[oi].name(), nk.name()), "renamed".to_string()));
        }
    }

    // Pass 3: whatever is still unpaired.
    for (ni, nk) in new.iter().enumerate() {
        if !new_paired[ni] {
            changes.push((nk.name(), "added".to_string()));
        }
    }
    for (oi, ok) in old.iter().enumerate() {
        if !old_paired[oi] {
            changes.push((ok.name(), "deleted".to_string()));
        }
    }
    changes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::SemanticParser;
    use std::collections::HashSet;

    /// The scan this module replaced, kept verbatim as the definition the
    /// keyed version must agree with.
    fn scan(old_nodes: &[DiffKey], new_nodes: &[DiffKey]) -> Vec<(String, String)> {
        let mut changes = Vec::new();
        let mut matched_old_indices = HashSet::new();
        let mut matched_new_indices = HashSet::new();
        for (new_idx, new_node) in new_nodes.iter().enumerate() {
            for (old_idx, old_node) in old_nodes.iter().enumerate() {
                if !matched_old_indices.contains(&old_idx) && old_node.identifier == new_node.identifier && old_node.kind == new_node.kind {
                    matched_old_indices.insert(old_idx);
                    matched_new_indices.insert(new_idx);
                    if old_node.content_hash != new_node.content_hash {
                        changes.push((new_node.identifier.unwrap_or("anonymous").to_string(), "modified".to_string()));
                    }
                    break;
                }
            }
        }
        for (new_idx, new_node) in new_nodes.iter().enumerate() {
            if matched_new_indices.contains(&new_idx) { continue; }
            for (old_idx, old_node) in old_nodes.iter().enumerate() {
                if !matched_old_indices.contains(&old_idx) && old_node.node_id == new_node.node_id {
                    matched_old_indices.insert(old_idx);
                    matched_new_indices.insert(new_idx);
                    let old_name = old_node.identifier.unwrap_or("anonymous").to_string();
                    let new_name = new_node.identifier.unwrap_or("anonymous").to_string();
                    changes.push((format!("{} -> {}", old_name, new_name), "renamed".to_string()));
                    break;
                }
            }
        }
        for (new_idx, new_node) in new_nodes.iter().enumerate() {
            if !matched_new_indices.contains(&new_idx) {
                changes.push((new_node.identifier.unwrap_or("anonymous").to_string(), "added".to_string()));
            }
        }
        for (old_idx, old_node) in old_nodes.iter().enumerate() {
            if !matched_old_indices.contains(&old_idx) {
                changes.push((old_node.identifier.unwrap_or("anonymous").to_string(), "deleted".to_string()));
            }
        }
        changes
    }

    /// Small fixed alphabets, so names, kinds, identities and hashes collide
    /// often: duplicates, anonymous symbols and renames all show up.
    const NAMES: [Option<&str>; 4] = [Some("a"), Some("b"), Some("c"), None];
    const KINDS: [&str; 2] = ["function_item", "struct_item"];
    const IDS: [&str; 4] = ["i0", "i1", "i2", "i3"];
    const HASHES: [&str; 3] = ["h0", "h1", "h2"];

    fn generated(seed: &mut u64, len: usize) -> Vec<DiffKey<'static>> {
        let mut next = |n: usize| {
            *seed ^= *seed << 13;
            *seed ^= *seed >> 7;
            *seed ^= *seed << 17;
            (*seed % n as u64) as usize
        };
        (0..len)
            .map(|_| DiffKey {
                identifier: NAMES[next(NAMES.len())],
                kind: KINDS[next(KINDS.len())],
                node_id: IDS[next(IDS.len())],
                content_hash: HASHES[next(HASHES.len())],
            })
            .collect()
    }

    #[test]
    fn pairs_exactly_as_the_scan_did_on_colliding_symbols() {
        let mut seed = 0x9e37_79b9_7f4a_7c15;
        for round in 0..3000 {
            let old = generated(&mut seed, round % 13);
            let new = generated(&mut seed, (round / 13) % 11);
            assert_eq!(diff_keys(&old, &new), scan(&old, &new), "round {round}");
        }
    }

    #[test]
    fn pairs_exactly_as_the_scan_did_on_real_edits_of_real_files() {
        let sources = [
            (include_str!("../parser.rs"), "rs"),
            (include_str!("../validate_tool.rs"), "rs"),
            (include_str!("../resident/server.rs"), "rs"),
        ];
        let mut parser = SemanticParser::new().unwrap();
        for (source, ext) in sources {
            let old = parser.parse_file(source, ext).unwrap();
            let lines: Vec<&str> = source.lines().collect();
            // Edits: drop a stretch of lines, rename a function, swap halves.
            let dropped = [&lines[..lines.len() / 3], &lines[lines.len() / 2..]].concat().join("\n");
            let renamed = source.replacen("fn ", "fn renamed_", 3);
            let swapped = [&lines[lines.len() / 2..], &lines[..lines.len() / 2]].concat().join("\n");
            for edited in [dropped, renamed, swapped, source.to_string()] {
                let new = parser.parse_file(&edited, ext).unwrap();
                let old_keys: Vec<DiffKey> = old.iter().map(DiffKey::of).collect();
                let new_keys: Vec<DiffKey> = new.iter().map(DiffKey::of).collect();
                assert_eq!(diff_keys(&old_keys, &new_keys), scan(&old_keys, &new_keys));
                assert_eq!(SemanticParser::diff_nodes(&old, &new), scan(&old_keys, &new_keys));
            }
        }
    }
}

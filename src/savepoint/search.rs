//! Which unchanged files might hold a name, found by searching their source.
//!
//! Every identifier and dependency name the parser records is a slice of the
//! source it parsed. So a file whose source does not contain a name as plain
//! text holds no node with that name and no dependency on it — and for a
//! file the capture reused, the source is exactly the bytes its piece was
//! parsed from. Searching those bytes is how the commit gates find the few
//! unchanged files that matter to them without reading every piece.
//!
//! A file whose bytes cannot be had, or a search too large to build, counts
//! as holding every name: the gates then read its piece, which is never
//! wrong, only slower.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use git2::Repository;
use regex::bytes::{RegexSet, RegexSetBuilder};

use super::capture::{indexed_bytes, Recorded, State};

/// Past this many names one search is not built; every file is read instead.
const MAX_NEEDLES: usize = 4096;

/// What a search found.
pub(super) struct Mentions {
    position: HashMap<String, usize>,
    /// File (by index into the capture's list) → the names its source holds;
    /// `None` when it could not be searched and so may hold any of them.
    hits: BTreeMap<usize, Option<Vec<usize>>>,
}

impl Mentions {
    /// Search the source of every reused file that has nodes for `needles`.
    pub(super) fn find(repo: &Repository, workdir: &Path, files: &[Recorded], needles: &BTreeSet<&str>) -> Mentions {
        let position: HashMap<String, usize> =
            needles.iter().enumerate().map(|(i, n)| (n.to_string(), i)).collect();
        let mut hits = BTreeMap::new();
        if needles.is_empty() {
            return Mentions { position, hits };
        }
        let set = build(needles);
        for (i, file) in files.iter().enumerate() {
            let State::Reused { piece: Some(_), source } = file.state else { continue };
            let matched = set.as_ref().and_then(|set| {
                let bytes = indexed_bytes(repo, workdir, &file.path, source)?;
                Some(set.matches(&bytes).into_iter().collect::<Vec<usize>>())
            });
            if matched.as_ref().is_some_and(Vec::is_empty) {
                continue;
            }
            let found = matched;
            hits.insert(i, found);
        }
        Mentions { position, hits }
    }

    /// The files that may hold any of `wanted`, in path order.
    pub(super) fn files_with_any(&self, wanted: &HashSet<&str>) -> Vec<usize> {
        if wanted.is_empty() {
            return Vec::new();
        }
        let mut indices: HashSet<usize> = HashSet::new();
        for name in wanted {
            match self.position.get(*name) {
                Some(i) => {
                    indices.insert(*i);
                }
                // Not searched for, so not ruled out anywhere.
                None => return self.hits.keys().copied().collect(),
            }
        }
        self.hits
            .iter()
            .filter(|(_, found)| match found {
                None => true,
                Some(matched) => matched.iter().any(|i| indices.contains(i)),
            })
            .map(|(file, _)| *file)
            .collect()
    }

    /// Every file that may hold any name searched for.
    pub(super) fn all_files(&self) -> Vec<usize> {
        self.hits.keys().copied().collect()
    }
}

fn build(needles: &BTreeSet<&str>) -> Option<RegexSet> {
    if needles.len() > MAX_NEEDLES {
        return None;
    }
    RegexSetBuilder::new(needles.iter().map(|n| regex::escape(n)))
        .size_limit(64 * 1024 * 1024)
        .dfa_size_limit(64 * 1024 * 1024)
        .build()
        .ok()
}

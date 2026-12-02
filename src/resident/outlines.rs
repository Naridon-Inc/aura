//! Symbol outlines of recently gated sources.
//!
//! Before an Edit lands, `aura validate-tool` parses the file as it is on
//! disk and as it would be after the edit, and compares the two to see which
//! functions the edit would delete. On a large file that was most of the
//! gate's time (main.rs: two parses of 0.6 MB, about 230 ms), and half of it
//! repeated work: the "after" of one edit is the "before" of the next.
//!
//! An outline is what that comparison reads from a parse: each symbol's
//! identity, kind, name and content hash. It is a pure function of the source
//! text, its language and this build's parser, so it is kept under a hash of
//! the first two and only ever shared within one build. A different byte
//! anywhere in the file is a different key, so a cached outline can never
//! describe text other than the text being gated.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::report::{self, Report};
use crate::models::AstNode;
use crate::parser::{DiffKey, SemanticParser};

/// At most this many outlines are kept.
const MAX_ENTRIES: usize = 16;
/// And at most this much memory for all of them.
const MAX_BYTES: usize = 16 << 20;

/// One symbol, as a semantic diff compares it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct Symbol {
    pub node_id: String,
    pub kind: String,
    pub identifier: Option<String>,
    pub content_hash: String,
}

impl Symbol {
    fn of(node: &AstNode) -> Self {
        Symbol {
            node_id: node.node_id.clone(),
            kind: node.kind.clone(),
            identifier: node.identifier.clone(),
            content_hash: node.content_hash.clone(),
        }
    }

    pub(crate) fn key(&self) -> DiffKey<'_> {
        DiffKey {
            node_id: &self.node_id,
            kind: &self.kind,
            identifier: self.identifier.as_deref(),
            content_hash: &self.content_hash,
        }
    }

    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.node_id.len()
            + self.kind.len()
            + self.identifier.as_ref().map_or(0, String::len)
            + self.content_hash.len()
    }
}

/// Outlines sources, from the resident's memory when it already has them.
/// Holds one parser for every miss, created on the first.
#[derive(Default)]
pub(crate) struct Outliner {
    parser: Option<SemanticParser>,
}

impl Outliner {
    /// The outline of `source` in the language `ext`, or `None` when it does
    /// not parse.
    pub(crate) fn outline(&mut self, source: &str, ext: &str) -> Option<Arc<Vec<Symbol>>> {
        let key = report::is_open().then(|| key_for(source, ext));
        if let Some(key) = &key {
            let hit = CACHE.lock().ok().and_then(|c| c.as_ref().and_then(|c| c.get(key)));
            if let Some(symbols) = hit {
                report::queue(Report::OutlineUsed { key: key.clone() });
                return Some(symbols);
            }
        }
        if self.parser.is_none() {
            self.parser = Some(SemanticParser::new().ok()?);
        }
        let nodes = self.parser.as_mut()?.parse_file(source, ext).ok()?;
        let symbols = Arc::new(nodes.iter().map(Symbol::of).collect::<Vec<_>>());
        if let Some(key) = key {
            report::queue(Report::Outlined { key, symbols: Arc::clone(&symbols) });
        }
        Some(symbols)
    }
}

fn key_for(source: &str, ext: &str) -> String {
    let mut h = Sha256::new();
    h.update(ext.as_bytes());
    h.update([0]);
    h.update(source.as_bytes());
    hex::encode(h.finalize())
}

struct Entry {
    symbols: Arc<Vec<Symbol>>,
    bytes: usize,
    last_used: u64,
}

/// The resident's outlines, least recently used first out.
#[derive(Default)]
pub(super) struct Cache {
    entries: HashMap<String, Entry>,
    bytes: usize,
    clock: u64,
}

static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

/// Give the resident (and so every child it forks) a cache.
pub(super) fn init() {
    if let Ok(mut cache) = CACHE.lock() {
        *cache = Some(Cache::default());
    }
}

/// Run `f` on the resident's cache.
pub(super) fn with_cache<T>(f: impl FnOnce(&mut Cache) -> T) -> Option<T> {
    CACHE.lock().ok()?.as_mut().map(f)
}

impl Cache {
    fn get(&self, key: &str) -> Option<Arc<Vec<Symbol>>> {
        self.entries.get(key).map(|e| Arc::clone(&e.symbols))
    }

    pub(super) fn used(&mut self, key: &str) {
        self.clock += 1;
        if let Some(entry) = self.entries.get_mut(key) {
            entry.last_used = self.clock;
        }
    }

    pub(super) fn insert(&mut self, key: String, symbols: Arc<Vec<Symbol>>) {
        let bytes = symbols.iter().map(Symbol::bytes).sum::<usize>() + key.len();
        if bytes > MAX_BYTES {
            return;
        }
        self.clock += 1;
        if let Some(old) = self.entries.remove(&key) {
            self.bytes -= old.bytes;
        }
        while !self.entries.is_empty() && (self.entries.len() >= MAX_ENTRIES || self.bytes + bytes > MAX_BYTES) {
            let oldest = self.entries.iter().min_by_key(|(_, e)| e.last_used).map(|(k, _)| k.clone());
            if let Some(old) = oldest.and_then(|k| self.entries.remove(&k)) {
                self.bytes -= old.bytes;
            }
        }
        self.bytes += bytes;
        self.entries.insert(key, Entry { symbols, bytes, last_used: self.clock });
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn symbols(n: usize, name_len: usize) -> Arc<Vec<Symbol>> {
        Arc::new(
            (0..n)
                .map(|i| Symbol {
                    node_id: format!("{i:064}"),
                    kind: "function_item".into(),
                    identifier: Some("x".repeat(name_len)),
                    content_hash: format!("{i:064}"),
                })
                .collect(),
        )
    }

    #[test]
    fn an_outline_is_the_four_fields_the_diff_compares() {
        let src = "fn one() { 1 }\nfn two() { 2 }\n";
        let mut parser = SemanticParser::new().unwrap();
        let nodes = parser.parse_file(src, "rs").unwrap();
        let outline = Outliner::default().outline(src, "rs").unwrap();
        assert_eq!(outline.len(), nodes.len());
        for (s, n) in outline.iter().zip(&nodes) {
            assert_eq!(s.node_id, n.node_id);
            assert_eq!(s.kind, n.kind);
            assert_eq!(s.identifier, n.identifier);
            assert_eq!(s.content_hash, n.content_hash);
        }
    }

    #[test]
    fn a_key_names_the_exact_text_and_language() {
        assert_eq!(key_for("fn a() {}", "rs"), key_for("fn a() {}", "rs"));
        assert_ne!(key_for("fn a() {}", "rs"), key_for("fn a() { }", "rs"));
        assert_ne!(key_for("fn a() {}", "rs"), key_for("fn a() {}", "ts"));
        assert_ne!(key_for("ab", "c"), key_for("b", "ca"), "language and text cannot run together");
    }

    #[test]
    fn the_cache_keeps_its_count_bound_dropping_the_least_recently_used() {
        let mut cache = Cache::default();
        for i in 0..MAX_ENTRIES {
            cache.insert(format!("k{i}"), symbols(3, 4));
        }
        cache.used("k0");
        cache.insert("new".into(), symbols(3, 4));
        assert_eq!(cache.len(), MAX_ENTRIES);
        assert!(cache.get("k0").is_some(), "recently used stays");
        assert!(cache.get("k1").is_none(), "least recently used goes");
        assert!(cache.get("new").is_some());
    }

    #[test]
    fn the_cache_keeps_its_memory_bound() {
        let mut cache = Cache::default();
        let big = symbols(1000, 4000); // about 4 MB
        for i in 0..6 {
            cache.insert(format!("k{i}"), Arc::clone(&big));
            assert!(cache.bytes <= MAX_BYTES);
        }
        assert!(cache.len() < 6);
        cache.insert("too-big".into(), symbols(5000, 4000));
        assert!(cache.get("too-big").is_none(), "one outline past the bound is never kept");
        assert!(cache.bytes <= MAX_BYTES);
    }
}

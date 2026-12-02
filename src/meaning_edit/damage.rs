//! Where a syntax error leaves the parser's reading of a file in doubt.
//!
//! tree-sitter keeps going past a syntax error, so a file with one is still
//! read correctly almost everywhere — and real files have them: a file
//! mid-edit, or code the grammar reads differently from the compiler
//! (tree-sitter-rust before 0.24.2 read `f(&raw)` as the start of a raw
//! borrow, in 44 files of this repository). Refusing every such file would
//! make a rename useless exactly where it is needed.
//!
//! What error recovery can get wrong is confined to the top-level item the
//! error sits in: a function body that swallowed a stray brace, an impl whose
//! members shifted. So each error casts doubt over that item (the whole file,
//! when the error is itself at top level), and a name used inside a doubtful
//! stretch is never classified — the file is left alone instead.

use std::ops::Range;

use tree_sitter::{Node, Tree};

use super::edit;

pub(crate) struct Doubt {
    pub range: Range<usize>,
    /// The error that casts it, as `line N col M: …`.
    pub what: String,
}

/// The stretches of `src` the parser may have misread.
pub(crate) fn doubts(tree: &Tree, src: &str) -> Vec<Doubt> {
    let root = tree.root_node();
    if !root.has_error() {
        return Vec::new();
    }
    let mut out: Vec<Doubt> = Vec::new();
    for (at, what) in edit::errors(tree, src, usize::MAX) {
        let range = top_level_item(root, at).map_or(0..src.len(), |n| n.byte_range());
        if !out.iter().any(|d| d.range == range) {
            out.push(Doubt { range, what });
        }
    }
    out
}

/// The child of the root holding byte `at`, unless that is the error itself.
fn top_level_item(root: Node, at: usize) -> Option<Node> {
    let mut node = root.descendant_for_byte_range(at, at)?;
    while let Some(parent) = node.parent() {
        if parent.id() == root.id() {
            return (!node.is_error() && !node.is_missing()).then_some(node);
        }
        node = parent;
    }
    None
}

/// Byte offsets where `name` appears as a whole word — in code, strings or
/// comments alike, since inside a misread stretch the parser can't say which.
pub(crate) fn mentions(src: &str, name: &str) -> Vec<usize> {
    let word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    src.match_indices(name)
        .map(|(at, _)| at)
        .filter(|&at| {
            !src[..at].chars().next_back().is_some_and(word) && !src[at + name.len()..].chars().next().is_some_and(word)
        })
        .collect()
}

/// The first doubt covering one of `offsets`, as `line N` plus its error.
pub(crate) fn first_covering(doubts: &[Doubt], src: &str, offsets: &[usize]) -> Option<String> {
    offsets.iter().find_map(|&at| {
        doubts.iter().find(|d| d.range.contains(&at)).map(|d| {
            format!("line {} sits where the parser can't read the code reliably ({})", super::defs::line_of(src, at), d.what)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::SemanticParser;

    #[test]
    fn an_error_casts_doubt_over_its_own_item_only() {
        let src = "fn a(raw: &str) {\n    f(raw +);\n}\n\nfn b() {\n    target();\n}\n";
        let tree = SemanticParser::new().unwrap().parse_tree(src, "rs").unwrap();
        let d = doubts(&tree, src);
        assert!(!d.is_empty(), "`f(raw +)` is a syntax error");
        assert!(d.iter().all(|d| d.range.end <= src.find("fn b").unwrap()), "only fn a is in doubt");
        assert!(first_covering(&d, src, &mentions(src, "target")).is_none());
        assert!(first_covering(&d, src, &mentions(src, "f")).is_some());
    }

    #[test]
    fn mentions_are_whole_words() {
        assert_eq!(mentions("login login_x xlogin $login (login)", "login"), vec![0, 29]);
    }
}

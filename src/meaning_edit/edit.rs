//! Replace one definition with new source, or say exactly why not.
//!
//! Everything here is a pure function of the file's current text: the file
//! is parsed as it is now, the symbol found by name, the new source fitted to
//! the definition's indentation and line endings, and the result parsed again.
//! Nothing touches the disk; the caller writes what [`plan`] returns.

use std::collections::BTreeSet;
use std::ops::Range;

use tree_sitter::{Node, Tree};

use super::defs::{self, Def};
use super::resolve::{self, Found};
use crate::parser::SemanticParser;

/// A replacement ready to write.
#[derive(Debug)]
pub(crate) struct EditPlan {
    pub new_text: String,
    /// The definition's qualified name: `Auth::login`.
    pub qualified: String,
    pub name: String,
    pub old_hash: String,
    pub new_hash: String,
    /// 1-based lines of the definition before and after.
    pub old_lines: (usize, usize),
    pub new_lines: (usize, usize),
    /// Members the old definition held that the new one does not.
    pub removed: Vec<String>,
    pub added: Vec<String>,
    pub notes: Vec<String>,
}

#[derive(Debug)]
pub(crate) enum Refusal {
    /// The file (or the definition) doesn't parse cleanly; a meaning edit
    /// can't be trusted to find the right bytes.
    Unparsable(String),
    NotFound { near: Vec<String> },
    Ambiguous(Vec<String>),
    /// The definition changed since the caller read it.
    Drifted { current_hash: String, current_source: String, lines: (usize, usize) },
    /// The new source would leave the file unparsable.
    BreaksParse(Vec<String>),
    /// What the caller sent can't be used as a definition.
    BadSource(String),
}

/// A found definition with its current text and hash, and every definition
/// in the file it was found among.
pub(crate) struct Located {
    pub def: Def,
    pub source: String,
    pub hash: String,
    pub all: Vec<Def>,
}

/// Find `symbol` in `src`.
pub(crate) fn locate(parser: &mut SemanticParser, src: &str, ext: &str, symbol: &str) -> Result<(Tree, Located), Refusal> {
    let tree = parser.parse_tree(src, ext).map_err(|e| Refusal::Unparsable(e.to_string()))?;
    let all = defs::collect(&tree, src, ext);
    let def = match resolve::resolve(&all, symbol) {
        Found::One(d) => d.clone(),
        Found::Many(list) => {
            return Err(Refusal::Ambiguous(
                list.iter().map(|d| format!("{} (line {})", d.label(ext), d.start_line)).collect(),
            ))
        }
        Found::None(near) => {
            if tree.root_node().has_error() {
                return Err(Refusal::Unparsable(format!(
                    "`{symbol}` was not found, and the file has syntax errors (first at {}), so it may be there \
                     but unreadable",
                    first_error(&tree, src).unwrap_or_else(|| "unknown".into())
                )));
            }
            return Err(Refusal::NotFound {
                near: near.iter().map(|d| format!("{} (line {})", d.label(ext), d.start_line)).collect(),
            });
        }
    };
    if defs::damaged(&tree, &def) {
        return Err(Refusal::Unparsable(format!(
            "{} (line {}) contains a syntax error ({}), so its extent can't be trusted",
            def.label(ext),
            def.start_line,
            first_error(&tree, src).unwrap_or_else(|| "unknown".into())
        )));
    }
    let hash = defs::hash(&tree, src, &def);
    let start = defs::line_start(src, def.outer.start);
    let source = src[start..def.outer.end].to_string();
    Ok((tree, Located { def, source, hash, all }))
}

/// Error and missing nodes, at most `limit`, as `line N col M: …`.
pub(crate) fn errors(tree: &Tree, src: &str, limit: usize) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    collect_errors(tree.root_node(), src, limit, &mut out);
    out
}

fn collect_errors(node: Node, src: &str, limit: usize, out: &mut Vec<(usize, String)>) {
    if out.len() >= limit || !node.has_error() {
        return;
    }
    if node.is_error() || node.is_missing() {
        let pos = node.start_position();
        let text: String = src[node.byte_range()].chars().take(40).collect();
        let what = if node.is_missing() {
            format!("missing `{}`", node.kind())
        } else {
            format!("can't parse `{}`", text.lines().next().unwrap_or("").trim())
        };
        out.push((node.start_byte(), format!("line {} col {}: {what}", pos.row + 1, pos.column + 1)));
        if node.is_error() {
            return;
        }
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_errors(child, src, limit, out);
    }
}

fn first_error(tree: &Tree, src: &str) -> Option<String> {
    errors(tree, src, 1).into_iter().next().map(|(_, e)| e)
}

fn count_errors(tree: &Tree, src: &str) -> usize {
    errors(tree, src, usize::MAX).len()
}

/// Whether the file writes `\r\n`: most of its line breaks are.
pub(crate) fn uses_crlf(src: &str) -> bool {
    let crlf = src.matches("\r\n").count();
    crlf > 0 && crlf * 2 >= src.matches('\n').count()
}

/// The new source starts with something that belongs to a definition but
/// sits before it: an attribute, decorator, doc comment or export.
fn brings_decorations(text: &str, ext: &str) -> bool {
    let t = text.trim_start();
    let common = t.starts_with("//") || t.starts_with("/*");
    match ext {
        "rs" => common || t.starts_with("#["),
        "ts" | "tsx" | "js" | "jsx" => common || t.starts_with('@') || t.starts_with("export ") || t.starts_with("export\n"),
        "py" => t.starts_with('@') || t.starts_with('#'),
        "rb" => t.starts_with('#'),
        "cs" => common || t.starts_with('['),
        "cpp" | "cc" | "cxx" | "hpp" => common || t.starts_with("template"),
        _ => common || t.starts_with('@'),
    }
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches([' ', '\t']).len()
}

/// The ways to fit `text` under `indent`, most likely first.
///
/// The common case is source written flush-left (or at any one uniform
/// depth): remove the shared indentation, then indent every line to the
/// definition's depth. The other is a definition copied straight out of the
/// file — first line flush, the rest already carrying the file's own
/// indentation — which re-indenting would push one level too deep.
fn reindent_candidates(text: &str, indent: &str, indent_first: bool) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    let nonblank = |l: &&&str| !l.trim().is_empty();
    let common = lines.iter().filter(nonblank).map(|l| indent_of(l)).min().unwrap_or(0);
    let put = |out: &mut String, i: usize, body: &str| {
        if i > 0 {
            out.push('\n');
        }
        if !body.trim().is_empty() && (i > 0 || indent_first) {
            out.push_str(indent);
        }
        out.push_str(if body.trim().is_empty() { "" } else { body });
    };
    let mut dedented = String::new();
    for (i, l) in lines.iter().enumerate() {
        put(&mut dedented, i, l.get(common.min(indent_of(l))..).unwrap_or(""));
    }
    let mut out = Vec::new();
    let rest_min = lines.iter().skip(1).filter(nonblank).map(|l| indent_of(l)).min();
    if let Some(rest_min) = rest_min {
        if !indent.is_empty() && indent_of(lines[0]) == 0 && rest_min >= indent.len() {
            let mut verbatim = String::new();
            for (i, l) in lines.iter().enumerate() {
                if i == 0 {
                    put(&mut verbatim, 0, l);
                } else {
                    verbatim.push('\n');
                    verbatim.push_str(if l.trim().is_empty() { "" } else { l });
                }
            }
            if rest_min == indent.len() {
                out.push(verbatim);
                out.push(dedented);
                return out;
            }
            out.push(dedented);
            out.push(verbatim);
            return out;
        }
    }
    out.push(dedented);
    out
}

/// Plan replacing `symbol`'s definition in `src` with `new_source`.
pub(crate) fn plan(
    parser: &mut SemanticParser,
    src: &str,
    ext: &str,
    symbol: &str,
    new_source: &str,
    expect_hash: Option<&str>,
) -> Result<EditPlan, Refusal> {
    let (tree, found) = locate(parser, src, ext, symbol)?;
    let def = &found.def;
    let qualified = def.qualified(ext);
    let old_lines = (def.start_line, def.end_line);
    if let Some(want) = expect_hash.map(str::trim).filter(|h| !h.is_empty()) {
        if want != found.hash {
            return Err(Refusal::Drifted { current_hash: found.hash, current_source: found.source, lines: old_lines });
        }
    }

    let normalized = new_source.replace("\r\n", "\n");
    let trimmed = normalized.trim_end();
    let body: String = trimmed.lines().skip_while(|l| l.trim().is_empty()).collect::<Vec<_>>().join("\n");
    if body.trim().is_empty() {
        return Err(Refusal::BadSource(
            "new_source is empty. Removing a definition is a deletion, not a replacement — use a normal text edit \
             (and state why) if that is what you mean."
                .into(),
        ));
    }

    let range: Range<usize> = if brings_decorations(&body, ext) { def.outer.clone() } else { def.core.clone() };
    let ls = defs::line_start(src, range.start);
    let prefix = &src[ls..range.start];
    let (from, indent, indent_first) = if prefix.trim().is_empty() {
        (ls, prefix.to_string(), true)
    } else {
        (range.start, src[ls..].chars().take_while(|c| *c == ' ' || *c == '\t').collect::<String>(), false)
    };
    let crlf = uses_crlf(src);
    let old_errors = if tree.root_node().has_error() { count_errors(&tree, src) } else { 0 };

    let mut first_failure: Option<Vec<String>> = None;
    let mut first_misfit: Option<Refusal> = None;
    for candidate in reindent_candidates(&body, &indent, indent_first) {
        let text = if crlf { candidate.replace('\n', "\r\n") } else { candidate };
        let mut new_text = String::with_capacity(src.len() + text.len());
        new_text.push_str(&src[..from]);
        new_text.push_str(&text);
        new_text.push_str(&src[range.end..]);
        let region = from..from + text.len();
        let new_tree = parser.parse_tree(&new_text, ext).map_err(|e| Refusal::Unparsable(e.to_string()))?;
        let found_errors = if new_tree.root_node().has_error() { errors(&new_tree, &new_text, usize::MAX) } else { Vec::new() };
        let in_region = found_errors.iter().any(|(at, _)| region.contains(at) || *at == region.end);
        if found_errors.len() > old_errors || in_region {
            if first_failure.is_none() {
                first_failure = Some(found_errors.into_iter().take(5).map(|(_, e)| e).collect());
            }
            continue;
        }
        match finish(def, &found.all, &qualified, ext, src, &found.hash, old_lines, new_text, &new_tree, region) {
            Ok(plan) => return Ok(plan),
            // Fitted this way the source parses, but not as one definition
            // (in Python, a body at the header's depth falls out of it).
            Err(misfit) => {
                first_misfit.get_or_insert(misfit);
            }
        }
    }
    Err(first_misfit.unwrap_or_else(|| Refusal::BreaksParse(first_failure.unwrap_or_default())))
}

#[allow(clippy::too_many_arguments)]
fn finish(
    old: &Def,
    old_all: &[Def],
    qualified: &str,
    ext: &str,
    src: &str,
    old_hash: &str,
    old_lines: (usize, usize),
    new_text: String,
    new_tree: &Tree,
    region: Range<usize>,
) -> Result<EditPlan, Refusal> {
    let new_defs = defs::collect(new_tree, &new_text, ext);
    // The definition now standing where the old one stood: the outermost one
    // that starts inside the inserted text.
    let Some(new_def) = new_defs
        .iter()
        .filter(|d| region.contains(&d.core.start))
        .min_by_key(|d| (d.container.len(), d.core.start))
    else {
        return Err(Refusal::BadSource(
            "new_source parses but defines nothing — this tool replaces a definition with a definition. Use a \
             normal text edit to replace it with other code."
                .into(),
        ));
    };
    if let Some(extra) = stray(new_tree, &new_text, &region, &new_def.outer) {
        return Err(Refusal::BadSource(format!(
            "new_source is more than the one definition — {extra} is outside `{}`. This tool replaces one \
             definition with one definition; add other code with a normal text edit.",
            new_def.name
        )));
    }
    let old_tree_members = members_inside(old_all, old);
    let new_members = members_inside(&new_defs, new_def);
    let removed: Vec<String> = old_tree_members.difference(&new_members).cloned().collect();
    let added: Vec<String> = new_members.difference(&old_tree_members).cloned().collect();
    let new_hash = defs::hash(new_tree, &new_text, new_def);
    let renamed_to = (new_def.name != old.name).then(|| new_def.name.clone());
    let mut notes = Vec::new();
    if let Some(to) = &renamed_to {
        notes.push(format!(
            "The new source names it `{to}`, not `{}`. References elsewhere still say `{}` — use \
             aura_rename_symbol to rename across the repo.",
            old.name, old.name
        ));
    }
    if src[old.outer.clone()].trim_start().starts_with("export") && !new_text[new_def.outer.clone()].trim_start().starts_with("export") {
        notes.push("The old definition was exported and the new one is not.".into());
    }
    Ok(EditPlan {
        new_lines: (new_def.start_line, new_def.end_line),
        new_text,
        qualified: qualified.to_string(),
        name: old.name.clone(),
        old_hash: old_hash.to_string(),
        new_hash,
        old_lines,
        removed,
        added,
        notes,
    })
}

/// Code in the inserted text that is not part of the new definition: a
/// second definition, or statements the indentation pushed out of it.
fn stray(tree: &Tree, src: &str, region: &Range<usize>, def: &Range<usize>) -> Option<String> {
    fn walk(node: Node, src: &str, region: &Range<usize>, def: &Range<usize>) -> Option<String> {
        let r = node.byte_range();
        if r.end <= region.start || r.start >= region.end || node.kind().contains("comment") {
            return None;
        }
        if node.is_named() && region.contains(&r.start) && (r.end <= def.start || r.start >= def.end) {
            let text: String = src[r].lines().next().unwrap_or("").trim().chars().take(60).collect();
            return Some(format!("line {} (`{text}`)", node.start_position().row + 1));
        }
        let mut cursor = node.walk();
        let found = node.children(&mut cursor).find_map(|c| walk(c, src, region, def));
        found
    }
    walk(tree.root_node(), src, region, def)
}

/// Members nested in `def` — methods of a class or impl, not locals — as
/// paths relative to it.
fn members_inside(all: &[Def], def: &Def) -> BTreeSet<String> {
    let depth = def.container.len() + 1;
    all.iter()
        .filter(|d| !d.same_as(def) && d.core.start >= def.core.start && d.core.end <= def.core.end)
        .filter(|d| d.container.len() >= depth && d.container[depth - 1..].iter().all(|s| s.scope != defs::Scope::Callable))
        .map(|d| format!("{} {}", d.kind_word(), d.path()[depth - 1..].join("::")))
        .collect()
}

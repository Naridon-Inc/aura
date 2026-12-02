//! Rename a definition and the references the parser can attribute to it.
//!
//! The files to look at come from the same whole-word search `aura impact`
//! uses (tracked and untracked-but-not-ignored sources), so a rename never
//! misses a file just because nothing indexed it yet. Each is parsed, and
//! every identifier token spelled like the target is sorted by
//! [`rename_rules`](super::rename_rules) into changed or left as is. Whether
//! a whole file refers to the target at all is decided first: a file with its
//! own definition of the name, or that imports the name from somewhere else,
//! is left alone; when several files define the name, a file must import it
//! from the target's file, or the call graph must resolve its calls there.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::time::Duration;

use tree_sitter::Tree;

use super::damage;
use super::defs::{self, Def};
use super::edit::{self, Refusal};
use super::rename_rules::{self as rules, Target};
use super::roles::{self, Role, Token};
use super::write::FileWrite;
use crate::callgraph::{self, EdgeConfidence, ReverseGraph};
use crate::parser::SemanticParser;

pub(crate) struct Parsed {
    pub rel: String,
    pub ext: &'static str,
    pub src: String,
    pub tree: Tree,
    pub defs: Vec<Def>,
    pub toks: Vec<Token>,
    /// Syntax errors the file had before the rename.
    pub errors: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct Occurrence {
    pub rel: String,
    pub line: usize,
    pub col: usize,
    pub what: String,
    pub text: String,
}

pub(crate) struct RenamePlan {
    pub label: String,
    pub old: String,
    pub new: String,
    pub changes: Vec<Occurrence>,
    pub left: Vec<Occurrence>,
    /// Files that mention the name but were not changed at all, and why.
    pub skipped_files: Vec<(String, String)>,
    /// Files in other languages that mention the name.
    pub other_languages: usize,
    pub writes: Vec<(String, FileWrite)>,
    /// Every file that could mention the name was searched.
    pub complete: bool,
    pub generic: bool,
    pub ext: &'static str,
    /// The target is a method or other member of a type.
    pub member: bool,
}

fn family(ext: &str) -> &str {
    match ext {
        "ts" | "tsx" | "js" | "jsx" => "js",
        "c" | "h" | "cpp" | "cc" | "cxx" | "hpp" => "c",
        "kt" | "kts" => "kt",
        other => other,
    }
}

const RUST_KW: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern", "false", "fn",
    "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return", "self", "Self",
    "static", "struct", "super", "trait", "true", "type", "unsafe", "use", "where", "while", "abstract", "become",
    "box", "do", "final", "gen", "macro", "override", "priv", "try", "typeof", "unsized", "virtual", "yield",
];
const PY_KW: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del",
    "elif", "else", "except", "finally", "for", "from", "global", "if", "import", "in", "is", "lambda", "nonlocal",
    "not", "or", "pass", "raise", "return", "try", "while", "with", "yield",
];
const JS_KW: &[&str] = &[
    "break", "case", "catch", "class", "const", "continue", "debugger", "default", "delete", "do", "else", "enum",
    "export", "extends", "false", "finally", "for", "function", "if", "import", "in", "instanceof", "new", "null",
    "return", "super", "switch", "this", "throw", "true", "try", "typeof", "var", "void", "while", "with", "yield",
    "let", "static", "implements", "interface", "package", "private", "protected", "public", "await",
];

fn validate_name(new: &str, old: &str, ext: &str) -> Result<(), String> {
    let js = family(ext) == "js";
    let mut chars = new.chars();
    let first_ok = chars.next().is_some_and(|c| c == '_' || c.is_alphabetic() || (js && c == '$'));
    if !first_ok || !chars.all(|c| c == '_' || c.is_alphanumeric() || (js && c == '$')) {
        return Err(format!("`{new}` is not a valid name"));
    }
    if new == old {
        return Err(format!("it is already called `{old}`"));
    }
    let kw = match family(ext) {
        "rs" => RUST_KW,
        "py" => PY_KW,
        "js" => JS_KW,
        _ => &[],
    };
    if kw.contains(&new) {
        return Err(format!("`{new}` is a keyword"));
    }
    Ok(())
}

/// Targets this tool won't rename, and what to do instead.
fn unsupported(def: &Def, all: &[Def], ext: &str) -> Option<String> {
    let name = &def.name;
    let said = match def.kind.as_str() {
        "impl_item" => Some("an impl block has no name of its own — rename the type it implements".to_string()),
        "mod_item" => Some("renaming a module also means renaming its file — not supported; rename by hand".into()),
        "macro_definition" => {
            Some("macro names are used inside other macros, where the parser can't see them — rename by hand".into())
        }
        _ => None,
    };
    if said.is_some() {
        return said;
    }
    if def.is_local() {
        return Some(format!(
            "`{name}` is local to a function — use a normal edit; this tool renames what other code can name"
        ));
    }
    if ext == "py" && name.starts_with("__") && name.ends_with("__") {
        return Some(format!("`{name}` is a special method; Python fixes its name"));
    }
    if name == "constructor" && family(ext) == "js" {
        return Some("a constructor's name is fixed by the language".into());
    }
    if let Some(seg) = def.container.last().filter(|_| def.is_member()) {
        if let Some(tr) = &seg.trait_name {
            return Some(format!("this `{name}` implements `{tr}`; its name comes from the trait — rename it there"));
        }
        let owner: Vec<&str> = def.container.iter().map(|s| s.name.as_str()).collect();
        if all.iter().any(|d| d.kind == "trait_item" && d.path() == owner) {
            return Some(format!(
                "`{name}` is a trait method; every impl of it would need the same rename — not supported, rename by hand"
            ));
        }
    }
    None
}

/// The import statement a token sits in, if any.
fn import_of<'t>(tree: &'t Tree, tok: &Token) -> Option<tree_sitter::Node<'t>> {
    let mut node = tree.root_node().descendant_for_byte_range(tok.range.start, tok.range.end)?;
    loop {
        if matches!(node.kind(), "use_declaration" | "import_statement" | "import_from_statement" | "import_declaration") {
            return Some(node);
        }
        node = node.parent()?;
    }
}

/// How an import statement's module points at a file: `None` when it is
/// written relatively (`super::x`, `self::x`) and can't be placed by path.
fn module_score(import_text: &str, file_rel: &str) -> Option<(String, usize)> {
    let module = callgraph::import_module(import_text)?;
    let placed = module
        .split(['/', '.', ':'])
        .any(|s| !s.is_empty() && !matches!(s, "crate" | "super" | "self" | "mod" | "src"));
    placed.then(|| (module.clone(), callgraph::module_points_at(&module, file_rel)))
}

/// Whether a file (other than the def file) refers to a free target, and the
/// names it imports the def file's module under.
fn file_refers(p: &Parsed, target: &Target, other_def_files: &[String], graph_files: &HashSet<String>) -> Result<Vec<String>, String> {
    let old = target.old;
    if let Some(d) = p.defs.iter().find(|d| d.name == old && !d.is_member() && !d.is_local()) {
        return Err(format!("defines its own `{old}` (line {})", d.start_line));
    }
    let mut imports_it = false;
    let mut aliases = Vec::new();
    for tok in &p.toks {
        let Some(stmt) = import_of(&p.tree, tok) else { continue };
        let text = &p.src[stmt.byte_range()];
        let Some((module, score)) = module_score(text, target.def_rel) else { continue };
        if score == 0 {
            return Err(format!("imports `{old}` from `{module}`, not from {}", target.def_rel));
        }
        let rival = other_def_files.iter().map(|f| callgraph::module_points_at(&module, f)).max().unwrap_or(0);
        if rival >= score {
            return Err(format!("imports `{old}` from `{module}`, which could also be {}", other_def_files.join(", ")));
        }
        imports_it = true;
    }
    // Module aliases: `import * as a from "./auth"`, `import auth as a`.
    let mut cursor = p.tree.root_node().walk();
    for stmt in p.tree.root_node().children(&mut cursor) {
        if !matches!(stmt.kind(), "use_declaration" | "import_statement" | "import_from_statement" | "import_declaration") {
            continue;
        }
        let text = &p.src[stmt.byte_range()];
        let points = module_score(text, target.def_rel).is_some_and(|(_, s)| s > 0)
            || text.split(|c: char| !c.is_alphanumeric() && c != '_').any(|w| w == target.stem);
        if points {
            if let Some((_, alias)) = text.rsplit_once(" as ") {
                let alias: String = alias.chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$').collect();
                if !alias.is_empty() {
                    aliases.push(alias);
                }
            }
        }
    }
    if !other_def_files.is_empty() && !imports_it && !graph_files.contains(&p.rel) {
        return Err(format!(
            "can't tell which `{old}` it means: {} also define{} one",
            other_def_files.join(", "),
            if other_def_files.len() == 1 { "s" } else { "" }
        ));
    }
    Ok(aliases)
}

/// Files whose calls the call graph resolves to the target with an import
/// or a qualified path behind them.
fn graph_callers(parser: &mut SemanticParser, parsed: &[Parsed], target: &Target) -> HashSet<String> {
    let mut nodes = Vec::new();
    for p in parsed {
        if let Ok(ns) = parser.parse_file_with_path(&p.src, p.ext, &p.rel) {
            nodes.extend(ns);
        }
    }
    let lines = target.def.start_line as u32..=target.def.end_line as u32;
    let Some(id) = nodes
        .iter()
        .find(|n| {
            n.file_path.as_deref() == Some(target.def_rel)
                && n.identifier.as_deref() == Some(target.old)
                && n.start_line.is_some_and(|l| lines.contains(&l))
        })
        .map(|n| n.node_id.clone())
    else {
        return HashSet::new();
    };
    let graph = ReverseGraph::build_owned(nodes);
    graph
        .callers_of_node(&id)
        .into_iter()
        .filter(|e| matches!(e.confidence, EdgeConfidence::Exact | EdgeConfidence::ImportResolved))
        .filter_map(|e| graph.node(&e.caller_node_id).and_then(|n| n.file_path.clone()))
        .collect()
}

fn refusal_text(r: Refusal, symbol: &str, ext: &str) -> String {
    super::tools::refusal_text(r, symbol, ext)
}

fn occurrence(p: &Parsed, tok: &Token, what: String) -> Occurrence {
    Occurrence { rel: p.rel.clone(), line: tok.line, col: tok.col, what, text: rules::line_text(&p.src, tok.range.start) }
}

/// Plan the rename of `symbol` in `def_rel` (relative to `top`). Reads, never
/// writes. `Err` is a refusal, worded for the caller.
pub(crate) fn plan(
    parser: &mut SemanticParser,
    top: &Path,
    def_rel: &str,
    symbol: &str,
    new: &str,
    budget: Duration,
) -> Result<RenamePlan, String> {
    let ext = super::lang_of(def_rel).ok_or_else(|| format!("Aura has no parser for {def_rel}"))?;
    let def_src = fs::read_to_string(top.join(def_rel)).map_err(|e| format!("can't read {def_rel}: {e}"))?;
    let (def_tree, found) = edit::locate(parser, &def_src, ext, symbol).map_err(|r| refusal_text(r, symbol, ext))?;
    let def = found.def.clone();
    let old = def.name.clone();
    let def_doubts = damage::doubts(&def_tree, &def_src);
    if let Some(why) = damage::first_covering(&def_doubts, &def_src, &damage::mentions(&def_src, &old)) {
        return Err(format!(
            "{def_rel} uses `{old}` where it has a syntax error: {why}. Fix that first, or rename with a normal text edit"
        ));
    }
    validate_name(new, &old, ext)?;
    if let Some(why) = unsupported(&def, &found.all, ext) {
        return Err(why);
    }
    if let Some(twin) = found.all.iter().find(|d| d.name == old && !d.same_as(&def) && !d.is_member() && !d.is_local() && !def.is_member()) {
        return Err(format!(
            "{def_rel} defines `{old}` twice (lines {} and {}); the parser can't tell which uses mean which — rename by hand",
            def.start_line, twin.start_line
        ));
    }

    let (mut rels, complete) = crate::impact::scoped::files_naming(top, &old, budget).unwrap_or((Vec::new(), false));
    rels.retain(|r| r != def_rel);
    rels.insert(0, def_rel.to_string());
    let mut skipped_files = Vec::new();
    let mut other_languages = 0;
    let mut parsed: Vec<Parsed> = Vec::new();
    for rel in rels {
        let Some(fext) = super::lang_of(&rel).filter(|e| family(e) == family(ext)) else {
            other_languages += 1;
            continue;
        };
        let (src, tree) = if rel == def_rel {
            (def_src.clone(), def_tree.clone())
        } else {
            let Ok(src) = fs::read_to_string(top.join(&rel)) else {
                skipped_files.push((rel, "could not be read".into()));
                continue;
            };
            match parser.parse_tree(&src, fext) {
                Ok(t) => (src, t),
                Err(e) => {
                    skipped_files.push((rel, format!("could not be parsed: {e}")));
                    continue;
                }
            }
        };
        let doubts = damage::doubts(&tree, &src);
        if let Some(why) = damage::first_covering(&doubts, &src, &damage::mentions(&src, &old)) {
            skipped_files.push((rel, format!("{why}; nothing in it was changed")));
            continue;
        }
        let defs = defs::collect(&tree, &src, fext);
        let toks = roles::tokens(&tree, &src, fext, &old);
        let errors = if doubts.is_empty() { 0 } else { edit::errors(&tree, &src, usize::MAX).len() };
        parsed.push(Parsed { rel, ext: fext, src, tree, defs, toks, errors });
    }

    let member = def.is_member();
    let container = def.container.last().map(|s| s.name.clone());
    let generic = !matches!(family(ext), "rs" | "js" | "py");
    let mut target = Target {
        def: &def,
        def_rel,
        old: &old,
        stem: rules::module_stem(def_rel),
        container: container.clone(),
        type_like: matches!(def.kind_word(), "struct" | "enum" | "trait" | "type" | "class" | "union" | "interface"),
        unique_member: false,
        generic,
    };

    let mut changes = Vec::new();
    let mut left = Vec::new();
    let mut edits_by_file: Vec<(usize, Vec<(std::ops::Range<usize>, String)>)> = Vec::new();
    if member {
        let others = parsed.iter().any(|p| {
            p.defs.iter().any(|d| d.is_member() && d.name == old && !(p.rel == def_rel && d.same_as(&def)))
                || p.toks.iter().any(|t| match &t.role {
                    Role::MemberDef => !(p.rel == def_rel && t.range == def.name_range),
                    Role::Member { assigned: true, object: Some(o), .. } => {
                        matches!(o.as_str(), "self" | "this") && t.enclosing_type != container
                    }
                    _ => false,
                })
        });
        target.unique_member = !others && !callgraph::is_builtin(&old);
    }
    let other_def_files: Vec<String> = if member {
        Vec::new()
    } else {
        parsed
            .iter()
            .filter(|p| p.rel != def_rel && p.defs.iter().any(|d| d.name == old && !d.is_member() && !d.is_local()))
            .map(|p| p.rel.clone())
            .collect()
    };
    let graph_files = if other_def_files.is_empty() { HashSet::new() } else { graph_callers(parser, &parsed, &target) };

    for (i, p) in parsed.iter().enumerate() {
        let is_def_file = p.rel == def_rel;
        let aliases = if member || is_def_file {
            Vec::new()
        } else {
            match file_refers(p, &target, &other_def_files, &graph_files) {
                Ok(a) => a,
                Err(why) => {
                    skipped_files.push((p.rel.clone(), why));
                    continue;
                }
            }
        };
        let sh = rules::shadows(&p.tree, &p.src, &p.defs, &p.toks, &target, is_def_file);
        if !member {
            if let Some(line) = sh.file_level {
                if is_def_file {
                    return Err(format!(
                        "`{old}` is also assigned at file level in {def_rel} (line {line}); the parser can't tell \
                         which uses mean which — rename by hand"
                    ));
                }
                skipped_files.push((p.rel.clone(), format!("has its own `{old}` (line {line})")));
                continue;
            }
        }
        let mut edits = Vec::new();
        for tok in &p.toks {
            let decision = if member {
                rules::member(tok, &p.defs, &target, is_def_file, p.ext)
            } else {
                rules::free(tok, &p.defs, &target, is_def_file, p.ext, &aliases, &sh)
            };
            match decision {
                Ok(what) => {
                    let text = if tok.role == Role::Shorthand { format!("{old}: {new}") } else { new.to_string() };
                    edits.push((tok.range.clone(), text));
                    changes.push(occurrence(p, tok, what.to_string()));
                }
                Err(why) => left.push(occurrence(p, tok, why)),
            }
        }
        if !edits.is_empty() {
            edits_by_file.push((i, edits));
        }
    }

    // Would the new name collide with something already there?
    for (i, _) in &edits_by_file {
        let p = &parsed[*i];
        if member {
            continue;
        }
        let toks_new = roles::tokens(&p.tree, &p.src, p.ext, new);
        if let Some(t) = rules::captures(&toks_new) {
            return Err(format!(
                "`{new}` already names something in {} (line {}: {}); renaming would make the two collide",
                p.rel,
                t.line,
                rules::line_text(&p.src, t.range.start)
            ));
        }
    }
    if member {
        let p = &parsed[0];
        let clash = p.defs.iter().find(|d| d.is_member() && d.name == new && d.container.last().map(|s| &s.name) == container.as_ref());
        let clash_line = clash.map(|d| d.start_line).or_else(|| {
            roles::tokens(&p.tree, &p.src, p.ext, new)
                .into_iter()
                .find(|t| {
                    t.enclosing_type == container
                        && match &t.role {
                            Role::MemberDef => true,
                            Role::Member { assigned: true, object: Some(o), .. } => matches!(o.as_str(), "self" | "this"),
                            _ => false,
                        }
                })
                .map(|t| t.line)
        });
        if let Some(line) = clash_line {
            return Err(format!(
                "`{}` already has a member called `{new}` (line {line} of {def_rel})",
                container.as_deref().unwrap_or("its type")
            ));
        }
    }

    let mut writes = Vec::new();
    for (i, edits) in edits_by_file {
        let p = &parsed[i];
        let moved = rules::new_offsets(&edits);
        let updated = rules::splice(&p.src, edits);
        let tree = parser.parse_tree(&updated, p.ext).map_err(|e| e.to_string())?;
        if tree.root_node().has_error() {
            let now = edit::errors(&tree, &updated, usize::MAX);
            let near = damage::first_covering(&damage::doubts(&tree, &updated), &updated, &moved);
            if now.len() > p.errors || near.is_some() {
                let errs = near.unwrap_or_else(|| now.into_iter().take(3).map(|(_, e)| e).collect::<Vec<_>>().join("; "));
                return Err(format!("renaming would break the parse of {} ({errs}); nothing was changed", p.rel));
            }
        }
        writes.push((p.rel.clone(), FileWrite { path: top.join(&p.rel), original: p.src.clone(), updated }));
    }

    Ok(RenamePlan {
        label: def.label(ext),
        old,
        new: new.to_string(),
        changes,
        left,
        skipped_files,
        other_languages,
        writes,
        complete,
        generic,
        ext,
        member,
    })
}

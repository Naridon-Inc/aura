//! Which occurrences of a name a rename changes, one token at a time.
//!
//! The rule of thumb throughout: change a token only when the syntax around
//! it says it means the target. Anything the parser can't settle — a member
//! call on a receiver whose type is unknown while other types have a member
//! of the same name, a path through some other module, a token inside a macro
//! — is left as is and listed with the reason, never guessed.

use std::ops::Range;

use tree_sitter::{Node, Tree};

use super::defs::{self, Def};
use super::roles::{Role, Token};

/// What a rename knows about its target while it looks at tokens.
pub(crate) struct Target<'a> {
    pub def: &'a Def,
    pub def_rel: &'a str,
    pub old: &'a str,
    /// The name the def file goes by as a module: `auth` for `src/auth.rs`,
    /// `src/auth/mod.rs`, `auth/__init__.py`, `auth/index.ts`.
    pub stem: String,
    /// For a method, the type it belongs to.
    pub container: Option<String>,
    /// A type (not a function or value): `Name::…` paths lead to it.
    pub type_like: bool,
    /// For a method: no other member anywhere has this name, so a member
    /// access with any receiver means this one.
    pub unique_member: bool,
    /// The language has no hand-written rules (see `roles::generic`).
    pub generic: bool,
}

pub(crate) fn module_stem(rel: &str) -> String {
    let p = std::path::Path::new(rel);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    if matches!(stem, "mod" | "index" | "__init__") {
        if let Some(dir) = p.parent().and_then(|d| d.file_name()).and_then(|d| d.to_str()) {
            return dir.to_string();
        }
    }
    stem.to_string()
}

fn is_scope(kind: &str) -> bool {
    let k = kind;
    (k.contains("function") || k.contains("method") || k.contains("lambda") || k.contains("closure")
        || k.contains("constructor") || k.contains("class")
        || matches!(k, "arrow_function" | "impl_item" | "trait_item" | "func_literal"))
        && !k.contains("call")
        && !k.contains("invocation")
        && !k.contains("type")
        && !k.contains("signature")
}

fn scope_name(node: Node, src: &str) -> String {
    node.child_by_field_name("name")
        .and_then(|n| defs::base_name(n, src))
        .map(|(n, _)| format!("`{n}`"))
        .unwrap_or_else(|| "an unnamed function".into())
}

/// The scope a binding (or a local definition) introduces its name in:
/// the innermost enclosing function or class, or `None` for the whole file.
fn binding_scope(tree: &Tree, src: &str, range: &Range<usize>) -> Option<(Range<usize>, String)> {
    let leaf = tree.root_node().descendant_for_byte_range(range.start, range.end)?;
    let mut up = leaf.parent();
    // A definition's own name sits inside the definition; its scope is the
    // one around it.
    if let Some(p) = up {
        if p.child_by_field_name("name").is_some_and(|n| n.byte_range() == *range) && is_scope(p.kind()) {
            up = p.parent();
        }
    }
    while let Some(p) = up {
        if is_scope(p.kind()) {
            return Some((p.byte_range(), scope_name(p, src)));
        }
        up = p.parent();
    }
    None
}

/// Where the file uses the name for something of its own: each local scope
/// that binds it (tokens inside are its own, not the target), and the first
/// line it is bound at file level, if it is.
pub(crate) struct Shadows {
    pub scopes: Vec<(Range<usize>, String)>,
    pub file_level: Option<usize>,
}

pub(crate) fn shadows(tree: &Tree, src: &str, defs_here: &[Def], toks: &[Token], target: &Target, is_def_file: bool) -> Shadows {
    let mut out = Shadows { scopes: Vec::new(), file_level: None };
    let mut bind = |range: &Range<usize>, line: usize| match binding_scope(tree, src, range) {
        Some(scope) => out.scopes.push(scope),
        None => {
            out.file_level.get_or_insert(line);
        }
    };
    for t in toks {
        if t.role == Role::Binding {
            bind(&t.range, t.line);
        }
    }
    for d in defs_here.iter().filter(|d| d.name == target.old && d.is_local()) {
        if !(is_def_file && d.same_as(target.def)) {
            bind(&d.name_range, d.start_line);
        }
    }
    out
}

pub(crate) type Decision = Result<&'static str, String>;

/// A free target: a function, type or value other code names directly.
pub(crate) fn free(
    tok: &Token,
    defs_here: &[Def],
    target: &Target,
    is_def_file: bool,
    ext: &str,
    aliases: &[String],
    sh: &Shadows,
) -> Decision {
    if is_def_file && tok.range == target.def.name_range {
        return Ok("definition");
    }
    if let Some((_, scope)) = sh.scopes.iter().find(|(r, _)| r.contains(&tok.range.start)) {
        return Err(format!("inside {scope}, where `{}` is also a local name", target.old));
    }
    let old = target.old;
    match &tok.role {
        Role::Def => match defs_here.iter().find(|d| d.name_range == tok.range) {
            Some(d) if d.is_member() => Err(format!("a different `{old}`: {}", d.label(ext))),
            _ => Err(format!("a different definition named `{old}`")),
        },
        Role::Binding => Err("a local of the same name".into()),
        Role::Ref { import: true } => Ok("import"),
        Role::Ref { import: false } => Ok("reference"),
        Role::Path { qualifier } => {
            if matches!(qualifier.as_str(), "crate" | "super" | "self") || *qualifier == target.stem {
                Ok("path")
            } else {
                Err(format!("`{qualifier}::{old}` — `{qualifier}` is not the module `{old}` is defined in"))
            }
        }
        Role::PathHead if target.type_like => Ok("path"),
        Role::PathHead => Err(format!("`{old}::…` names a module or type, not this")),
        Role::Member { object: Some(o), .. } if *o == target.stem || aliases.contains(o) => Ok("module member"),
        Role::Member { .. } => Err(format!("`.{old}` on another object — a member, not this")),
        Role::MemberDef => Err(format!("a member named `{old}`, not this")),
        Role::Shorthand => Ok("shorthand property (key kept)"),
        Role::Skip(why) => Err((*why).to_string()),
    }
}

/// A method or other member of `target.container`.
pub(crate) fn member(tok: &Token, defs_here: &[Def], target: &Target, is_def_file: bool, ext: &str) -> Decision {
    if is_def_file && tok.range == target.def.name_range {
        return Ok("definition");
    }
    let old = target.old;
    let container = target.container.as_deref().unwrap_or("");
    let inside = tok.enclosing_type.as_deref() == Some(container);
    match &tok.role {
        Role::Member { call, object, .. } => {
            if ext == "rs" && !call {
                return Err(format!("`.{old}` without a call is a field, not the method"));
            }
            let own = match object.as_deref() {
                Some("self" | "this" | "Self") => inside,
                Some(o) => o == container,
                None => false,
            };
            if own || target.unique_member {
                Ok(if *call { "method call" } else { "member" })
            } else {
                Err(format!(
                    "`.{old}` on a receiver whose type is not known here, and other types have a `{old}` too"
                ))
            }
        }
        Role::Path { qualifier } if qualifier == container || (qualifier == "Self" && inside) => Ok("path"),
        Role::Path { qualifier } => Err(format!("`{qualifier}::{old}` belongs to `{qualifier}`, not `{container}`")),
        Role::Def | Role::MemberDef => match defs_here.iter().find(|d| d.name_range == tok.range) {
            Some(d) => Err(format!("a different `{old}`: {}", d.label(ext))),
            None => Err(format!("a different member named `{old}`")),
        },
        Role::Ref { .. } if target.generic && inside => Ok("call on this object"),
        Role::Ref { .. } => Err(format!("a plain `{old}`, which names something else, not the method")),
        Role::Binding => Err("a local of the same name".into()),
        Role::Shorthand => Err(format!("a variable `{old}` used as a property, not the method")),
        Role::PathHead => Err(format!("`{old}::…` names a module or type, not the method")),
        Role::Skip(why) => Err((*why).to_string()),
    }
}

/// Tokens of the new name that would capture the renamed references.
pub(crate) fn captures(toks_new: &[Token]) -> Option<&Token> {
    toks_new.iter().find(|t| {
        matches!(
            t.role,
            Role::Def | Role::Binding | Role::Ref { .. } | Role::Path { .. } | Role::PathHead | Role::Shorthand
        )
    })
}

/// Apply `(range, replacement)` edits to `src`. Ranges never overlap: each is
/// one identifier token.
pub(crate) fn splice(src: &str, mut edits: Vec<(Range<usize>, String)>) -> String {
    edits.sort_by_key(|(r, _)| std::cmp::Reverse(r.start));
    let mut out = src.to_string();
    for (r, text) in edits {
        out.replace_range(r, &text);
    }
    out
}

/// Where each edit's replacement starts once all of `edits` are applied.
pub(crate) fn new_offsets(edits: &[(Range<usize>, String)]) -> Vec<usize> {
    let mut sorted: Vec<&(Range<usize>, String)> = edits.iter().collect();
    sorted.sort_by_key(|(r, _)| r.start);
    let mut delta: isize = 0;
    sorted
        .into_iter()
        .map(|(r, text)| {
            let at = (r.start as isize + delta) as usize;
            delta += text.len() as isize - r.len() as isize;
            at
        })
        .collect()
}

/// The line a token is on, trimmed and kept short, for the listing.
pub(crate) fn line_text(src: &str, at: usize) -> String {
    let start = defs::line_start(src, at);
    let end = src[at..].find('\n').map_or(src.len(), |i| at + i);
    let line = src[start..end].trim();
    if line.chars().count() > 120 {
        format!("{}…", line.chars().take(119).collect::<String>())
    } else {
        line.to_string()
    }
}

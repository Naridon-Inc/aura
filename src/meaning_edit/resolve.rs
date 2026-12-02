//! Which definition a name means.
//!
//! A caller names its target the way a person would — `login`,
//! `Auth::login`, `Session.refresh`, `impl Display for Token`,
//! `<Token as Display>::fmt` — and this turns that into one definition, or
//! says why it can't: nothing answers to the name, or more than one thing
//! does. More than one is listed, never picked.

use super::defs::Def;

/// Kinds a person might write before a name, and the kinds each covers.
/// The callable words are interchangeable, since a person writing `fn` for
/// a Python function means the same thing as one writing `def`.
fn kind_filter_matches(word: &str, def: &Def) -> bool {
    const CALLABLE: &[&str] = &["fn", "function", "def", "method", "func", "constructor"];
    let have = def.kind_word();
    if CALLABLE.contains(&word) {
        return CALLABLE.contains(&have);
    }
    match word {
        "let" | "var" | "const" => have == "const",
        _ => have == word,
    }
}

const KIND_WORDS: &[&str] = &[
    "fn", "function", "def", "method", "func", "constructor", "struct", "impl", "enum", "trait", "type",
    "const", "static", "mod", "union", "macro_rules", "class", "interface", "let", "var", "module",
    "object", "protocol",
];

pub(crate) enum Found<'a> {
    One(&'a Def),
    Many(Vec<&'a Def>),
    /// Nothing answers to the name; the closest names there are.
    None(Vec<&'a Def>),
}

struct Query {
    kind: Option<String>,
    path: Vec<String>,
    trait_name: Option<String>,
}

fn strip_generics(seg: &str) -> String {
    seg.split('<').next().unwrap_or(seg).trim().to_string()
}

fn split_path(text: &str) -> Vec<String> {
    let parts: Vec<&str> = if text.contains("::") { text.split("::").collect() } else { text.split('.').collect() };
    parts.into_iter().map(strip_generics).filter(|s| !s.is_empty()).collect()
}

fn parse_query(raw: &str) -> Query {
    let mut text = raw.trim();
    let mut kind = None;
    if let Some((word, rest)) = text.split_once(char::is_whitespace) {
        if KIND_WORDS.contains(&word) {
            kind = Some(word.to_string());
            text = rest.trim();
        }
    }
    // `<Token as Display>::fmt`
    if let Some(rest) = text.strip_prefix('<') {
        if let Some((inside, tail)) = rest.split_once(">::") {
            if let Some((ty, tr)) = inside.split_once(" as ") {
                let mut path = split_path(ty);
                path.extend(split_path(tail));
                return Query { kind, path, trait_name: Some(strip_generics(tr.rsplit("::").next().unwrap_or(tr))) };
            }
        }
    }
    // `impl Display for Token`
    if let Some((tr, ty)) = text.split_once(" for ") {
        return Query { kind, path: split_path(ty), trait_name: Some(strip_generics(tr.rsplit("::").next().unwrap_or(tr))) };
    }
    Query { kind, path: split_path(text), trait_name: None }
}

fn matches(def: &Def, q: &Query) -> bool {
    let path = def.path();
    if q.path.is_empty() || q.path.len() > path.len() {
        return false;
    }
    let tail = &path[path.len() - q.path.len()..];
    if tail.iter().zip(&q.path).any(|(a, b)| a != b) {
        return false;
    }
    if let Some(word) = &q.kind {
        if !kind_filter_matches(word, def) {
            return false;
        }
    }
    if let Some(tr) = &q.trait_name {
        let have = if def.kind == "impl_item" { def.trait_name.as_ref() } else { def.container.last().and_then(|s| s.trait_name.as_ref()) };
        if have != Some(tr) {
            return false;
        }
    }
    true
}

pub(crate) fn resolve<'a>(defs: &'a [Def], query: &str) -> Found<'a> {
    let q = parse_query(query);
    let hits: Vec<&Def> = defs.iter().filter(|d| matches(d, &q)).collect();
    match hits.len() {
        0 => {
            let last = q.path.last().map(|s| s.to_ascii_lowercase()).unwrap_or_default();
            let mut near: Vec<&Def> = defs
                .iter()
                .filter(|d| !last.is_empty() && !d.is_local() && d.name.to_ascii_lowercase().contains(&last))
                .collect();
            near.truncate(8);
            Found::None(near)
        }
        1 => Found::One(hits[0]),
        _ => {
            // A query that is some definition's whole path picks that one:
            // `login` means the top-level `login`, not `Auth::login`.
            let exact: Vec<&Def> = hits.iter().copied().filter(|d| d.path().len() == q.path.len()).collect();
            if exact.len() == 1 {
                return Found::One(exact[0]);
            }
            // `impl Token` is the inherent impl, not `impl Display for Token`.
            if q.trait_name.is_none() {
                let plain: Vec<&Def> = hits.iter().copied().filter(|d| d.kind == "impl_item" && d.trait_name.is_none()).collect();
                if plain.len() == 1 && hits.iter().all(|d| d.kind == "impl_item") {
                    return Found::One(plain[0]);
                }
            }
            Found::Many(hits)
        }
    }
}

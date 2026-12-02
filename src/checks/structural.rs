//! What an edit changed about a file's definitions, as callers see it.
//!
//! Three kinds of change can break code elsewhere without the edited file
//! itself looking wrong: a definition that's gone (removed or renamed), one
//! whose parameters changed, and one that's no longer visible from where it
//! was used. [`diff`] finds those by comparing the definitions before and
//! after; [`fits`] says whether a call passes what a definition takes.

use std::collections::{BTreeMap, HashMap};

use super::syntax::{Analysis, Call, Def, Form, Kind, Lang, Shape};

#[derive(Clone, Debug)]
pub enum Change {
    /// Gone from the file; `renamed_to` when a new definition with the very
    /// same body appeared under another name.
    Gone { def: Def, renamed_to: Option<String> },
    /// Takes different arguments now.
    Reshaped { before: Def, after: Def },
    /// Visible from fewer places now.
    Narrowed { before: Def, after: Def },
}

impl Change {
    pub fn def(&self) -> &Def {
        match self {
            Change::Gone { def, .. } => def,
            Change::Reshaped { before, .. } | Change::Narrowed { before, .. } => before,
        }
    }
}

type Key = (Option<String>, String, Kind);

/// Definitions callers can reach, one per name: overloads and repeated
/// definitions are merged into the widest shape they accept together.
fn reachable(a: &Analysis) -> BTreeMap<Key, Def> {
    let mut out: BTreeMap<Key, Def> = BTreeMap::new();
    for d in &a.defs {
        if d.test || d.local || d.name == "main" || is_dunder(&d.name) {
            continue;
        }
        let key = (d.container.clone(), d.name.clone(), d.kind);
        match out.get_mut(&key) {
            None => {
                out.insert(key, d.clone());
            }
            Some(seen) => {
                seen.shape = match (seen.shape.take(), &d.shape) {
                    (Some(a), Some(b)) => Some(widest(a, b)),
                    (a, b) => a.or_else(|| b.clone()),
                };
                seen.text ^= d.text.rotate_left(7);
                seen.masked ^= d.masked.rotate_left(7);
                if d.vis.narrowed_to(seen.vis) {
                    seen.vis = d.vis;
                    seen.vis_text = d.vis_text.clone();
                }
            }
        }
    }
    out
}

fn is_dunder(name: &str) -> bool {
    name.len() > 4 && name.starts_with("__") && name.ends_with("__")
}

fn widest(a: Shape, b: &Shape) -> Shape {
    Shape {
        required: a.required.min(b.required),
        max: match (a.max, b.max) {
            (Some(x), Some(y)) => Some(x.max(y)),
            _ => None,
        },
        has_self: a.has_self && b.has_self,
        names: if a.names.len() >= b.names.len() { a.names } else { b.names.clone() },
        kw_only: a.kw_only,
        kw_rest: a.kw_rest || b.kw_rest,
    }
}

/// The changes between two readings of one file that could break callers.
pub fn diff(before: &Analysis, after: &Analysis) -> Vec<Change> {
    let old = reachable(before);
    let new = reachable(after);
    let mut out = Vec::new();
    let added: Vec<&Def> = new.iter().filter(|(k, _)| !old.contains_key(*k)).map(|(_, d)| d).collect();
    for (key, b) in &old {
        let Some(a) = new.get(key) else {
            let renamed_to = added
                .iter()
                .find(|d| d.kind == b.kind && d.container == b.container && d.masked == b.masked)
                .map(|d| d.name.clone());
            out.push(Change::Gone { def: b.clone(), renamed_to });
            continue;
        };
        if let (Some(sb), Some(sa)) = (&b.shape, &a.shape) {
            if sb != sa {
                out.push(Change::Reshaped { before: b.clone(), after: a.clone() });
            }
        }
        if b.vis.narrowed_to(a.vis) {
            out.push(Change::Narrowed { before: b.clone(), after: a.clone() });
        }
    }
    out
}

/// A definition the edit added, removed or changed the text of: what the
/// affected tests are chosen by.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Edited {
    pub name: String,
    pub container: Option<String>,
    pub test: bool,
}

pub fn edited(before: &Analysis, after: &Analysis) -> Vec<Edited> {
    let key = |d: &Def| (d.container.clone(), d.name.clone(), d.kind, d.test);
    let mut old: HashMap<_, u64> = HashMap::new();
    for d in before.defs.iter().filter(|d| !d.local) {
        *old.entry(key(d)).or_default() ^= d.text;
    }
    let mut new: HashMap<_, u64> = HashMap::new();
    for d in after.defs.iter().filter(|d| !d.local) {
        *new.entry(key(d)).or_default() ^= d.text;
    }
    let mut out: Vec<Edited> = Vec::new();
    for (k, h) in old.iter().chain(new.iter()) {
        let other = if old.get(k) == Some(h) { new.get(k) } else { old.get(k) };
        if other != Some(h) {
            out.push(Edited { name: k.1.clone(), container: k.0.clone(), test: k.3 });
        }
    }
    // A changed method inside an unchanged-name type also changes the type's
    // own text; the method is the precise one.
    let precise: Vec<Edited> = out.iter().filter(|e| e.container.is_some()).cloned().collect();
    out.retain(|e| e.container.is_some() || !precise.iter().any(|p| p.container.as_deref() == Some(e.name.as_str())));
    out.sort();
    out.dedup();
    out
}

/// Does `call` pass what `shape` takes? `None` when it can't be judged
/// (it spreads a list or a dict into the call).
pub fn fits(shape: &Shape, call: &Call, def: &Def, lang: Lang) -> Option<bool> {
    if call.splat {
        return None;
    }
    let mut args = call.args;
    if shape.has_self && passes_receiver(call, def) {
        if args == 0 {
            return Some(false);
        }
        args -= 1;
    }
    if lang != Lang::Python {
        return Some(args >= shape.required && shape.max.is_none_or(|m| args <= m));
    }
    if shape.max.is_some_and(|m| args > m) {
        return Some(false);
    }
    for kw in &call.keywords {
        let positional = shape.names.iter().position(|n| n == kw);
        let ok = match positional {
            Some(i) => i >= args,
            None => shape.kw_only.iter().any(|(n, _)| n == kw) || shape.kw_rest,
        };
        if !ok {
            return Some(false);
        }
    }
    let named = |n: &String| call.keywords.iter().any(|k| k == n);
    let positional_ok = shape.names.iter().take(shape.required).skip(args).all(named);
    let keywords_ok = shape.kw_only.iter().filter(|(_, req)| *req).all(|(n, _)| named(n));
    Some(positional_ok && keywords_ok)
}

/// `Type::method(x, ..)` and Python's `Class.method(obj, ..)` pass the
/// receiver as the first argument.
fn passes_receiver(call: &Call, def: &Def) -> bool {
    match (&call.form, def.container.as_deref()) {
        (Form::Path(q), Some(c)) => q == c || q == "Self",
        (Form::Member(Some(r)), Some(c)) => r == c,
        _ => false,
    }
}

/// "takes 2 arguments", "takes 1 to 3 arguments", "takes at least 1 argument".
pub fn describe(shape: &Shape) -> String {
    let n = |k: usize| if k == 1 { "1 argument".to_string() } else { format!("{k} arguments") };
    let mut s = match shape.max {
        Some(0) => "takes no arguments".to_string(),
        Some(m) if m == shape.required => format!("takes {}", n(m)),
        Some(m) => format!("takes {} to {}", shape.required, n(m)),
        None => format!("takes at least {}", n(shape.required)),
    };
    let needed: Vec<String> = shape.kw_only.iter().filter(|(_, r)| *r).map(|(k, _)| format!("`{k}=`")).collect();
    if !needed.is_empty() {
        s.push_str(&format!(" and needs {}", needed.join(", ")));
    }
    s
}

/// How a definition is named in a message: `login`, `Auth::login`, `Auth.login`.
pub fn display(def: &Def, lang: Lang) -> String {
    match (&def.container, def.kind) {
        (Some(c), Kind::Method) if lang == Lang::Rust => format!("{c}::{}", def.name),
        (Some(c), Kind::Method) => format!("{c}.{}", def.name),
        _ => def.name.clone(),
    }
}

#[cfg(test)]
#[path = "structural_tests.rs"]
mod tests;

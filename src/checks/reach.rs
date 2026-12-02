//! Which call sites a change reaches.
//!
//! Text search finds every file that mentions a changed name; this decides
//! which of those mentions are really uses of the changed definition. It
//! leans towards saying nothing: a call through a receiver whose type it
//! can't see is only counted when no other definition of that name is in
//! sight, and a file must import or name the edited module before its calls
//! count. What's missed that way is said in the message, not guessed at.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

use super::callers::{self, Crate, Scanned};
use super::structural::{diff, fits, Change};
use super::syntax::{Analysis, Call, Def, Form, Kind, Lang, Vis};

/// Method names so common that a call to one says nothing about which type
/// it was meant for.
const COMMON: &[&str] = &[
    "new", "get", "set", "len", "push", "pop", "insert", "remove", "clone", "to_string", "map", "iter", "into", "from",
    "run", "call", "apply", "send", "read", "write", "open", "close", "start", "stop", "update", "add", "delete", "find",
    "filter", "join", "split", "parse", "load", "save", "init", "next", "default", "fmt", "eq", "hash", "build", "with",
    "then", "append", "extend", "keys", "values", "items", "toString", "render", "emit", "on", "off", "handle", "process",
    "execute", "contains", "has", "is_empty", "unwrap", "expect", "lock", "flush", "reset", "clear", "copy", "sort",
    "format", "replace", "trim", "connect", "list", "create", "check", "test", "validate", "value", "name", "id", "size",
];

/// The edited file, as other files reach it.
pub struct Target {
    pub rel: String,
    pub lang: Lang,
    pub stem: String,
    pub module_dir: String,
    pub krate: Option<Crate>,
    pub crate_root: bool,
    /// Directory names above the file, nearest first: a package that may
    /// re-export what the file defines.
    pub parents: Vec<String>,
}

impl Target {
    pub fn new(root: &Path, rel: &str, lang: Lang) -> Target {
        let krate = if lang == Lang::Rust { callers::crate_of(root, rel) } else { None };
        Target {
            rel: rel.to_string(),
            lang,
            stem: callers::stem(rel),
            module_dir: callers::module_dir(rel),
            krate,
            crate_root: lang == Lang::Rust && callers::is_crate_root(rel),
            parents: rel.split('/').rev().skip(1).filter(|p| !matches!(*p, "src" | "lib" | "." | "")).take(3).map(String::from).collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Site {
    pub rel: String,
    pub line: usize,
    /// Arguments the call passes, when it is a call.
    pub passes: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct Finding {
    pub change: Change,
    pub sites: Vec<Site>,
}

#[derive(Debug, Default)]
pub struct Report {
    pub findings: Vec<Finding>,
    /// The edit left the file unparseable at this line (it parsed before).
    pub broken_at: Option<usize>,
    /// Stopped early: (files read, files that mention a changed name).
    pub stopped: Option<(usize, usize)>,
}

/// Compare `before` and `after` of `rel` and find the places each change
/// breaks, reading other files until `deadline`.
pub fn check(root: &Path, rel: &str, lang: Lang, before: &str, after: &str, deadline: Instant, max_files: usize) -> Report {
    let mut report = Report::default();
    let (Some(old), Some(new)) = (super::syntax::analyze(before, lang, None), super::syntax::analyze(after, lang, None)) else {
        return report;
    };
    if new.error_line.is_some() {
        if old.error_line.is_none() && !before.is_empty() {
            report.broken_at = new.error_line;
        }
        return report;
    }
    if old.error_line.is_some() {
        return report;
    }
    let changes = diff(&old, &new);
    if changes.is_empty() {
        return report;
    }
    let target = Target::new(root, rel, lang);
    let names: HashSet<String> = changes.iter().map(|c| c.def().name.clone()).collect();
    let skip: HashSet<String> = [rel.to_string()].into();
    let scan = callers::scan(root, &names, &skip, deadline, max_files, &|_, _| true);
    if scan.truncated {
        report.stopped = Some((scan.files.len(), scan.mentioned.max(scan.files.len())));
    }
    let mut crates: HashMap<String, Option<Crate>> = HashMap::new();
    for change in changes {
        let mut sites = same_file(&change, &new, &target);
        for file in &scan.files {
            let krate = if lang == Lang::Rust {
                crates.entry(file.rel.clone()).or_insert_with(|| callers::crate_of(root, &file.rel)).clone()
            } else {
                None
            };
            sites.extend(other_file(&change, file, krate.as_ref(), &target, &scan.files));
        }
        sites.sort_by(|a, b| (&a.rel, a.line).cmp(&(&b.rel, b.line)));
        sites.dedup_by(|a, b| a.rel == b.rel && a.line == b.line);
        if !sites.is_empty() {
            report.findings.push(Finding { change, sites });
        }
    }
    report
}

/// Uses left in the edited file itself, read from its new text.
fn same_file(change: &Change, new: &Analysis, t: &Target) -> Vec<Site> {
    let def = change.def();
    let still_there = new.defs.iter().any(|d| d.name == def.name && !d.local && d.kind == def.kind && d.container == def.container);
    let imported = new.refs.iter().any(|r| r.import && r.name == def.name);
    if matches!(change, Change::Narrowed { .. }) || (matches!(change, Change::Gone { .. }) && (still_there || imported)) {
        return Vec::new();
    }
    let ambiguous = def.kind == Kind::Method
        && (common_or_unplaced(def, t) || new.defs.iter().any(|d| d.name == def.name && d.kind == Kind::Method && d.container != def.container));
    let here = Here { same_file: true, in_module: true, ambiguous };
    uses(change, new, &t.rel, t.lang, |c| aimed_here(c, def, t, new, &here))
}

fn other_file(change: &Change, file: &Scanned, krate: Option<&Crate>, t: &Target, all: &[Scanned]) -> Vec<Site> {
    let def = change.def();
    let a = &file.analysis;
    if !lang_reaches(t.lang, file.lang) || !links(a, file, krate, def, t) {
        return Vec::new();
    }
    // Its own definition of the name wins over the edited one.
    let shadows = a.defs.iter().any(|d| d.name == def.name && d.container.is_none() && !d.local && def.kind != Kind::Method);
    if shadows {
        return Vec::new();
    }
    if let Change::Narrowed { after, .. } = change {
        if still_visible(after, file, krate, t) {
            return Vec::new();
        }
    }
    let here = Here {
        same_file: false,
        in_module: in_module_dir(&file.rel, t),
        ambiguous: def.kind == Kind::Method && method_ambiguous(def, t, all),
    };
    uses(change, a, &file.rel, file.lang, |c| aimed_here(c, def, t, a, &here))
}

/// Where a call sits, relative to the edited file.
struct Here {
    same_file: bool,
    /// Inside the edited module's own directory (a submodule of it).
    in_module: bool,
    /// Other definitions of this method name are in sight.
    ambiguous: bool,
}

fn in_module_dir(rel: &str, t: &Target) -> bool {
    !t.module_dir.is_empty() && rel.starts_with(&format!("{}/", t.module_dir))
}

/// Calls (and, for a definition that's gone or hidden, other references)
/// that the change breaks.
fn uses(change: &Change, a: &Analysis, rel: &str, lang: Lang, aimed: impl Fn(&Call) -> bool) -> Vec<Site> {
    let def = change.def();
    let mut out: Vec<Site> = Vec::new();
    for c in a.calls.iter().filter(|c| c.name == def.name && aimed(c)) {
        let broken = match change {
            Change::Reshaped { before, after } => match (&before.shape, &after.shape) {
                (Some(sb), Some(sa)) => fits(sb, c, before, lang) == Some(true) && fits(sa, c, after, lang) == Some(false),
                _ => false,
            },
            _ => true,
        };
        if broken {
            out.push(Site { rel: rel.to_string(), line: c.line, passes: Some(c.args) });
        }
    }
    if matches!(change, Change::Gone { .. } | Change::Narrowed { .. }) && def.kind != Kind::Method {
        for r in a.refs.iter().filter(|r| r.name == def.name) {
            out.push(Site { rel: rel.to_string(), line: r.line, passes: None });
        }
    }
    out
}

/// Is this call meant for `def`, by the way it's written?
fn aimed_here(c: &Call, def: &Def, t: &Target, a: &Analysis, here: &Here) -> bool {
    let container = def.container.as_deref();
    match (def.kind, &c.form) {
        (Kind::Function | Kind::Type, Form::Bare) => def.container.is_none() || here.same_file,
        (Kind::Type, Form::New) => true,
        (Kind::Function | Kind::Type, Form::Member(Some(r))) => r == &t.stem || namespace_alias(a, r, &t.stem),
        (Kind::Function | Kind::Type, Form::Path(q)) => {
            q == &t.stem
                || container.is_some_and(|m| m.rsplit("::").next() == Some(q.as_str()))
                || (q == "crate" && t.crate_root)
                || (q == "self" && here.same_file)
                || (q == "super" && !here.same_file && (here.in_module || t.crate_root))
                || t.krate.as_ref().is_some_and(|k| q == &k.name && t.crate_root)
        }
        (Kind::Method, Form::Member(Some(r))) if r == "self" || r == "this" => here.same_file,
        (Kind::Method, Form::Member(Some(r))) if Some(r.as_str()) == container => true,
        (Kind::Method, Form::Member(_)) => !here.ambiguous,
        (Kind::Method, Form::Path(q)) => Some(q.as_str()) == container || (q == "Self" && here.same_file),
        _ => false,
    }
}

/// `import * as auth from './auth'` makes `auth.x()` a call into that file.
fn namespace_alias(a: &Analysis, recv: &str, stem: &str) -> bool {
    a.imports.iter().any(|i| i.contains(&format!("* as {recv}")) && callers::has_word(i, stem))
}

/// Another definition of the same method name somewhere in sight makes a
/// `x.name()` call impossible to place without types.
fn method_ambiguous(def: &Def, t: &Target, all: &[Scanned]) -> bool {
    if common_or_unplaced(def, t) {
        return true;
    }
    all.iter().any(|f| {
        f.analysis
            .defs
            .iter()
            .any(|d| d.name == def.name && d.kind == Kind::Method && (f.rel != t.rel && d.container != def.container))
    })
}

/// A name too common to place, or a Rust trait method (any type may
/// implement it).
fn common_or_unplaced(def: &Def, t: &Target) -> bool {
    COMMON.contains(&def.name.as_str()) || (t.lang == Lang::Rust && def.vis == Vis::Unknown)
}

/// Python can't call into Rust and so on; TS and JS reach each other.
fn lang_reaches(from: Lang, to: Lang) -> bool {
    from == to || (from.is_script() && to.is_script())
}

/// Does `file` reach the edited file at all: does it import the name from
/// there, import or name the module, or sit inside it?
fn links(a: &Analysis, file: &Scanned, krate: Option<&Crate>, def: &Def, t: &Target) -> bool {
    let mentions_module = |text: &str| {
        callers::has_word(text, &t.stem) || def.container.as_deref().is_some_and(|c| callers::has_word(text, c))
    };
    // An import of the name itself decides: from the edited module (or
    // something that may re-export it) or from somewhere else.
    let naming: Vec<&String> = a.imports.iter().filter(|i| callers::has_word(i, &def.name)).collect();
    if !naming.is_empty() {
        return naming.iter().any(|i| {
            mentions_module(i)
                || t.parents.iter().any(|p| callers::has_word(i, p))
                || t.krate.as_ref().is_some_and(|k| !k.name.is_empty() && callers::has_word(i, &k.name))
                || (t.lang == Lang::Rust && (callers::has_word(i, "super") || (t.crate_root && callers::has_word(i, "crate"))))
        });
    }
    if a.imports.iter().any(|i| mentions_module(i)) {
        return true;
    }
    if t.lang != Lang::Rust {
        return a.calls.iter().any(|c| matches!(&c.form, Form::Member(Some(r)) if r == &t.stem));
    }
    if in_module_dir(&file.rel, t) {
        return true;
    }
    let same_crate = krate.is_some() && krate == t.krate.as_ref();
    if same_crate {
        return t.crate_root || a.calls.iter().any(|c| matches!(&c.form, Form::Path(q) if q == &t.stem));
    }
    let crate_name = t.krate.as_ref().map(|k| k.name.as_str()).unwrap_or("");
    !crate_name.is_empty() && a.imports.iter().any(|i| callers::has_word(i, crate_name))
}

/// After a visibility change, can `file` still see the definition?
fn still_visible(after: &Def, file: &Scanned, krate: Option<&Crate>, t: &Target) -> bool {
    if t.lang != Lang::Rust {
        return after.vis == Vis::Public;
    }
    let same_crate = krate.is_some() && krate == t.krate.as_ref();
    match after.vis {
        Vis::Public | Vis::Unknown => true,
        Vis::Restricted => same_crate,
        Vis::Private => {
            same_crate && (t.crate_root || in_module_dir(&file.rel, t))
        }
    }
}

#[cfg(test)]
#[path = "reach_tests.rs"]
mod tests;

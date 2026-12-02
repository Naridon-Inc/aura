//! The three MCP tools: their schemas, argument handling and replies.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

use super::bookkeeping::{FileRef, Recorder};
use super::edit::{self, Refusal};
use super::rename::{self, Occurrence, RenamePlan};
use super::write::{self, FileWrite};
use crate::parser::SemanticParser;

/// How long a rename may spend finding the files that mention the name.
const SEARCH_BUDGET: Duration = Duration::from_secs(10);
/// Rows of each list a reply shows before saying how many more there are.
const LIST_CAP: usize = 300;

fn annotations(title: &str, read_only: bool) -> Value {
    json!({
        "title": title,
        "readOnlyHint": read_only, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false,
        "auraCapability": "auto"
    })
}

pub(crate) fn tool_definitions() -> Vec<Value> {
    let file = json!({ "type": "string", "description": "The file the definition is in: relative to the working directory, or absolute." });
    let symbol = json!({ "type": "string", "description": "The definition's name: `login`, or qualified when the name alone is ambiguous — `Auth::login`, `Session.refresh`, `impl Display for Token`, `<Token as Display>::fmt`, `struct Login`." });
    vec![
        json!({
            "name": "aura_symbol_source",
            "description": "Read one definition (function, method, class, struct, impl, type…) by name: its current text, line range and content hash. Cheaper than reading the file when you only need one symbol, and the hash is what `aura_edit_symbol` takes as `expect_hash` to refuse an edit if the definition changed since you read it.",
            "inputSchema": { "type": "object", "properties": { "file": file, "symbol": symbol }, "required": ["file", "symbol"] },
            "annotations": annotations("Read Symbol Source", true)
        }),
        json!({
            "name": "aura_edit_symbol",
            "description": "Replace a whole definition by naming it, instead of matching its text. The file is parsed as it is now, so the edit lands even if other parts of the file moved since you read it. Send the complete new definition in `new_source` (attributes, decorators and doc comment included if you want to change them; leave them out to keep the existing ones). Refuses, and writes nothing, if the result would not parse, if the name is ambiguous (it lists the candidates), or if `expect_hash` is given and the definition changed (it returns the current text). Takes a pre-edit snapshot first, so `aura_rewind` can put the old definition back. If the file doesn't parse, use a normal text edit.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "file": file,
                    "symbol": symbol,
                    "new_source": { "type": "string", "description": "The complete new definition. Indentation is fitted to where the definition sits." },
                    "why": { "type": "string", "description": "One line: what you are changing and what it is for. Recorded as the reason for this file's change." },
                    "expect_hash": { "type": "string", "description": "The hash `aura_symbol_source` returned. If the definition no longer has it, nothing is written." }
                },
                "required": ["file", "symbol", "new_source", "why"]
            },
            "annotations": annotations("Edit Symbol", false)
        }),
        json!({
            "name": "aura_rename_symbol",
            "description": "Rename a definition and the references to it across the repository, using the parser: only identifiers it can attribute to this definition change — never text inside strings or comments, never a different thing with the same name. `dry_run` (the default) lists every file:line it would change and every occurrence it would leave, with the reason. With `dry_run: false` it snapshots every file and writes all of them or none. Names built at runtime (strings, reflection) are not seen.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "file": file,
                    "symbol": symbol,
                    "new_name": { "type": "string", "description": "The new name." },
                    "why": { "type": "string", "description": "One line: why the rename. Required when applying." },
                    "dry_run": { "type": "boolean", "description": "Only list what would change. Default true." }
                },
                "required": ["file", "symbol", "new_name"]
            },
            "annotations": annotations("Rename Symbol", false)
        }),
    ]
}

pub(crate) fn error(text: impl Into<String>) -> Value {
    json!({ "isError": true, "content": [{ "type": "text", "text": text.into() }] })
}

fn ok(text: String) -> Value {
    json!({ "content": [{ "type": "text", "text": text }] })
}

fn arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, Value> {
    args[key].as_str().filter(|s| !s.trim().is_empty()).ok_or_else(|| error(format!("`{key}` is required.")))
}

/// A file argument, placed in its repository.
struct Located {
    abs: PathBuf,
    top: PathBuf,
    rel: String,
    given: String,
    ext: &'static str,
    in_repo: bool,
}

fn locate_file(given: &str) -> Result<Located, Value> {
    let given = given.trim().to_string();
    let cwd = std::env::current_dir().map_err(|e| error(format!("no working directory: {e}")))?;
    let abs = if Path::new(&given).is_absolute() { PathBuf::from(&given) } else { cwd.join(&given) };
    if !abs.is_file() {
        return Err(error(format!("There is no file at {given}.")));
    }
    let Some(ext) = super::lang_of(&given) else {
        return Err(error(format!("Aura has no parser for {given}, so it can't edit it by meaning. Use a normal text edit.")));
    };
    let parent = abs.parent().unwrap_or(Path::new("."));
    let repo_top = git2::Repository::discover(parent).ok().and_then(|r| r.workdir().map(Path::to_path_buf));
    let in_repo = repo_top.is_some();
    let top = repo_top.unwrap_or_else(|| parent.to_path_buf());
    let canon = abs.canonicalize().unwrap_or_else(|_| abs.clone());
    let top = top.canonicalize().unwrap_or(top);
    let rel = canon.strip_prefix(&top).unwrap_or(&canon).to_string_lossy().replace('\\', "/");
    Ok(Located { abs: canon, top, rel, given, ext, in_repo })
}

fn parser() -> Result<SemanticParser, Value> {
    SemanticParser::new().map_err(|e| error(format!("the parser could not start: {e}")))
}

fn fence(ext: &str, body: &str) -> String {
    let lang = match ext {
        "rs" => "rust",
        "py" => "python",
        "ts" | "tsx" => "typescript",
        "js" | "jsx" => "javascript",
        other => other,
    };
    format!("```{lang}\n{}\n```", body.trim_end())
}

pub(crate) fn refusal_text(r: Refusal, symbol: &str, ext: &str) -> String {
    match r {
        Refusal::Unparsable(why) => format!("Can't edit `{symbol}` by meaning: {why}. Use a normal text edit."),
        Refusal::NotFound { near } if near.is_empty() => format!("No definition named `{symbol}` in this file."),
        Refusal::NotFound { near } => {
            format!("No definition named `{symbol}` in this file. Closest names:\n  - {}", near.join("\n  - "))
        }
        Refusal::Ambiguous(list) => format!(
            "`{symbol}` names {} definitions — say which: qualify it (`Type::method`, `Class.method`) or put the kind first (`struct Login`, `impl Display for Token`).\n  - {}",
            list.len(),
            list.join("\n  - ")
        ),
        Refusal::Drifted { current_hash, current_source, lines } => format!(
            "`{symbol}` changed since you read it, so nothing was written.\nhash: {current_hash}\nlines: {}-{}\nIts current source:\n{}",
            lines.0,
            lines.1,
            fence(ext, &current_source)
        ),
        Refusal::BreaksParse(errs) => format!(
            "With that source the file would no longer parse, so nothing was written.\n  - {}",
            if errs.is_empty() { "the parser reported an error it could not place".into() } else { errs.join("\n  - ") }
        ),
        Refusal::BadSource(why) => why,
    }
}

pub(crate) fn symbol_source(args: &Value) -> Value {
    let (file, symbol) = match (arg(args, "file"), arg(args, "symbol")) {
        (Ok(f), Ok(s)) => (f, s),
        (Err(e), _) | (_, Err(e)) => return e,
    };
    let at = match locate_file(file) {
        Ok(at) => at,
        Err(e) => return e,
    };
    let mut parser = match parser() {
        Ok(p) => p,
        Err(e) => return e,
    };
    let src = match std::fs::read_to_string(&at.abs) {
        Ok(s) => s,
        Err(e) => return error(format!("can't read {}: {e}", at.given)),
    };
    match edit::locate(&mut parser, &src, at.ext, symbol) {
        Ok((_, found)) => ok(format!(
            "{} — {} lines {}-{}\nhash: {}\nlines: {}-{}\n{}",
            found.def.label(at.ext),
            at.rel,
            found.def.start_line,
            found.def.end_line,
            found.hash,
            found.def.start_line,
            found.def.end_line,
            fence(at.ext, &found.source)
        )),
        Err(r) => error(refusal_text(r, symbol, at.ext)),
    }
}

pub(crate) fn edit_symbol(args: &Value, recorder: &Recorder) -> Value {
    let (file, symbol, why) = match (arg(args, "file"), arg(args, "symbol"), arg(args, "why")) {
        (Ok(f), Ok(s), Ok(w)) => (f, s, w),
        (Err(e), ..) | (_, Err(e), _) | (.., Err(e)) => return e,
    };
    let Some(new_source) = args["new_source"].as_str() else { return error("`new_source` is required.") };
    let at = match locate_file(file) {
        Ok(at) => at,
        Err(e) => return e,
    };
    let mut parser = match parser() {
        Ok(p) => p,
        Err(e) => return e,
    };
    let src = match std::fs::read_to_string(&at.abs) {
        Ok(s) => s,
        Err(e) => return error(format!("can't read {}: {e}", at.given)),
    };
    let plan = match edit::plan(&mut parser, &src, at.ext, symbol, new_source, args["expect_hash"].as_str()) {
        Ok(p) => p,
        Err(r) => return error(refusal_text(r, symbol, at.ext)),
    };
    let fref = FileRef { abs: at.abs.clone(), rel: at.rel.clone(), snapshot_key: at.given.clone() };
    let snapshot = match recorder.before_write(&at.top, &fref, why) {
        Ok(id) => id,
        Err(e) => return error(e),
    };
    let w = FileWrite { path: at.abs.clone(), original: src, updated: plan.new_text.clone() };
    if let Err(e) = write::write_all_or_nothing(std::slice::from_ref(&w), None) {
        return error(e);
    }
    recorder.after_write(&at.top, &[fref], &plan.name, why, "aura_edit_symbol");

    let count = |(a, b): (usize, usize)| b + 1 - a;
    let mut out = format!(
        "replaced `{}` in {}, {} → {} lines\nold_hash: {}\nnew_hash: {}\nlines: {}-{} (was {}-{})\nsnapshot: {snapshot} — `aura_rewind` with identifier \"{}\" and file_path \"{}\" puts the old definition back",
        plan.qualified,
        at.rel,
        count(plan.old_lines),
        count(plan.new_lines),
        plan.old_hash,
        plan.new_hash,
        plan.new_lines.0,
        plan.new_lines.1,
        plan.old_lines.0,
        plan.old_lines.1,
        plan.name,
        at.given,
    );
    if !plan.removed.is_empty() {
        out.push_str(&format!("\nremoved: {}", plan.removed.join(", ")));
    }
    if !plan.added.is_empty() {
        out.push_str(&format!("\nadded: {}", plan.added.join(", ")));
    }
    for n in &plan.notes {
        out.push_str(&format!("\nnote: {n}"));
    }
    if !at.in_repo {
        out.push_str("\nnote: the file is not in a git repository");
    }
    ok(out)
}

fn list(out: &mut String, rows: &[Occurrence], label: &str) {
    if rows.is_empty() {
        return;
    }
    out.push_str(&format!("\n\n{label} ({}):", rows.len()));
    for o in rows.iter().take(LIST_CAP) {
        out.push_str(&format!("\n  {}:{}:{}  {}  │ {}", o.rel, o.line, o.col, o.what, o.text));
    }
    if rows.len() > LIST_CAP {
        out.push_str(&format!("\n  … and {} more", rows.len() - LIST_CAP));
    }
}

fn limits(plan: &RenamePlan, member: bool) -> Vec<String> {
    let mut l = vec![
        format!("Names built at runtime — strings, reflection, getattr, dynamic imports — are not seen; search for \"{}\" in strings if that matters.", plan.old),
        "Only this repository is changed; code that depends on it from elsewhere is not.".to_string(),
    ];
    if plan.ext == "rs" {
        l.push("Inside macros other than the standard expression ones (println!, format!, assert!, vec!, …) the parser sees only tokens; those are left as is and listed.".into());
    }
    if member {
        l.push(format!("A call through a trait object, a generic, or an untyped receiver changes only when nothing else in the repo has a member named `{}`.", plan.old));
    }
    if plan.generic {
        l.push(format!("`.{}` files have no hand-written rules; each occurrence's role comes from generic syntax shapes — read the list before applying.", plan.ext));
    }
    if !plan.complete {
        l.push("The search for files that mention the name stopped early, so applying is refused.".into());
    }
    l
}

fn render(plan: &RenamePlan, member: bool, applied: bool) -> String {
    let files: std::collections::BTreeSet<&str> = plan.changes.iter().map(|o| o.rel.as_str()).collect();
    let verb = if applied { "renamed" } else { "would rename" };
    let mut out = format!(
        "{verb} {} → `{}`: {} change{} in {} file{}",
        plan.label,
        plan.new,
        plan.changes.len(),
        if plan.changes.len() == 1 { "" } else { "s" },
        files.len(),
        if files.len() == 1 { "" } else { "s" }
    );
    list(&mut out, &plan.changes, if applied { "changed" } else { "will change" });
    list(&mut out, &plan.left, "left as is");
    if !plan.skipped_files.is_empty() {
        out.push_str(&format!("\n\nfiles not changed ({}):", plan.skipped_files.len()));
        for (rel, why) in plan.skipped_files.iter().take(LIST_CAP) {
            out.push_str(&format!("\n  {rel} — {why}"));
        }
    }
    if plan.other_languages > 0 {
        out.push_str(&format!(
            "\n\n{} file(s) in other languages mention `{}` and were not looked at.",
            plan.other_languages, plan.old
        ));
    }
    out.push_str("\n\nlimits:");
    for l in limits(plan, member) {
        out.push_str(&format!("\n  - {l}"));
    }
    out
}

pub(crate) fn rename_symbol(args: &Value, recorder: &Recorder) -> Value {
    let (file, symbol, new_name) = match (arg(args, "file"), arg(args, "symbol"), arg(args, "new_name")) {
        (Ok(f), Ok(s), Ok(n)) => (f, s, n.trim()),
        (Err(e), ..) | (_, Err(e), _) | (.., Err(e)) => return e,
    };
    let dry_run = args["dry_run"].as_bool().unwrap_or(true);
    let why = args["why"].as_str().map(str::trim).unwrap_or("");
    if !dry_run && why.is_empty() {
        return error("`why` is required to apply a rename.");
    }
    let at = match locate_file(file) {
        Ok(at) => at,
        Err(e) => return e,
    };
    if !at.in_repo {
        return error(format!("{} is not in a git repository; a rename needs one to find the files that use the name.", at.given));
    }
    let mut parser = match parser() {
        Ok(p) => p,
        Err(e) => return e,
    };
    let plan = match rename::plan(&mut parser, &at.top, &at.rel, symbol, new_name, SEARCH_BUDGET) {
        Ok(p) => p,
        Err(why) => return error(format!("Rename refused: {why}")),
    };
    let member = plan.member;
    if dry_run {
        return ok(format!("{}\n\nNothing was written. Run again with dry_run: false to apply.", render(&plan, member, false)));
    }
    if !plan.complete {
        return error(format!("{}\n\nNot applied: the search did not finish.", render(&plan, member, false)));
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let cwd = cwd.canonicalize().unwrap_or(cwd);
    let frefs: Vec<FileRef> = plan
        .writes
        .iter()
        .map(|(rel, w)| {
            let snapshot_key = if *rel == at.rel {
                at.given.clone()
            } else {
                w.path.strip_prefix(&cwd).unwrap_or(&w.path).to_string_lossy().to_string()
            };
            FileRef { abs: w.path.clone(), rel: rel.clone(), snapshot_key }
        })
        .collect();
    for f in &frefs {
        if let Err(e) = recorder.before_write(&at.top, f, why) {
            return error(e);
        }
    }
    let writes: Vec<FileWrite> = plan.writes.iter().map(|(_, w)| FileWrite { path: w.path.clone(), original: w.original.clone(), updated: w.updated.clone() }).collect();
    if let Err(e) = write::write_all_or_nothing(&writes, None) {
        return error(e);
    }
    recorder.after_write(&at.top, &frefs, &plan.old, why, "aura_rename_symbol");
    ok(format!(
        "{}\n\nEach file was snapshotted first; `aura_rewind` or `aura snapshot-list` can restore any of them.",
        render(&plan, member, true)
    ))
}

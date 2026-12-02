//! Meaning edits: change code by naming a symbol, not by matching its text.
//!
//! A text edit says "replace these exact bytes". An agent that read a file a
//! few turns ago and then saw it change under it — a formatter ran, another
//! function moved, a teammate's change landed — has stale bytes, and the edit
//! either fails or lands somewhere it shouldn't. A meaning edit says "replace
//! the definition of `Auth::login`": the file is parsed as it is now, the
//! symbol is found by name, and the result is parsed again before anything is
//! written. Three tools:
//!
//! - `aura_symbol_source` — a definition's current text, line range and hash.
//! - `aura_edit_symbol` — replace one definition, refusing if it drifted from
//!   the hash the caller saw or if the result no longer parses.
//! - `aura_rename_symbol` — rename a definition and the references the parser
//!   can attribute to it, across the repo, all files or none.
//!
//! Each successful write leaves the same trail a text Edit does: a pre-edit
//! snapshot `aura_rewind` can restore one function from, the stated reason
//! parked for the intent row, an editing event on the team radar, and the
//! per-file intent row the post-edit hook would have written.

mod bookkeeping;
mod damage;
mod defs;
mod edit;
mod rename;
mod rename_rules;
mod resolve;
mod roles;
mod tools;
mod write;

#[cfg(test)]
mod tests_edit;
#[cfg(test)]
mod tests_rename;

use serde_json::Value;

pub(crate) use tools::tool_definitions;

/// True for the tool names this module answers.
pub(crate) fn handles(name: &str) -> bool {
    matches!(name, "aura_symbol_source" | "aura_edit_symbol" | "aura_rename_symbol")
}

/// Run one of this module's tools. `agent` is the caller's agent id, used for
/// the snapshot, the radar event and the intent row.
pub(crate) fn call(name: &str, args: Value, agent: &str) -> Value {
    let recorder = bookkeeping::Recorder::for_mcp(agent);
    match name {
        "aura_symbol_source" => tools::symbol_source(&args),
        "aura_edit_symbol" => tools::edit_symbol(&args, &recorder),
        "aura_rename_symbol" => tools::rename_symbol(&args, &recorder),
        other => tools::error(format!("unknown meaning-edit tool `{other}`")),
    }
}

/// The grammar key for a path, or `None` for a language the parser has no
/// grammar for. Same keys `SemanticParser::parse_tree` takes.
pub(crate) fn lang_of(path: &str) -> Option<&'static str> {
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())?
        .to_ascii_lowercase();
    Some(match ext.as_str() {
        "py" | "pyi" => "py",
        "rs" => "rs",
        "ts" | "mts" | "cts" => "ts",
        "tsx" => "tsx",
        "js" | "mjs" | "cjs" => "js",
        "jsx" => "jsx",
        "go" => "go",
        "java" => "java",
        "cs" => "cs",
        "rb" => "rb",
        "cpp" => "cpp",
        "cc" => "cc",
        "cxx" => "cxx",
        "hpp" => "hpp",
        "c" => "c",
        "h" => "h",
        "php" => "php",
        "swift" => "swift",
        "kt" => "kt",
        "kts" => "kts",
        _ => return None,
    })
}

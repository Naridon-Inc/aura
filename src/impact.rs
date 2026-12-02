//! Delete-impact engine for the agent-safety gate card.
//!
//! Given a file and the symbols an agent is about to delete from it, this
//! module produces a plain-language verdict on the *user-facing* impact:
//! which features break, who calls the doomed code, and how confident we are.
//!
//! The flow is: **load → build → BFS → classify → summarize**.
//!   1. **load** — assemble the best semantic graph we can. Prefer the newest
//!      checkpoint's `ast_nodes`, if its note is small enough to read (with
//!      the target file re-parsed from disk so the caller picture is current);
//!      else a scan scoped to the files that can reach the change
//!      ([`scoped`]); else a bounded worktree walk; else nothing.
//!   2. **build** — feed the nodes to [`crate::callgraph::ReverseGraph`].
//!   3. **BFS** — reverse-walk `callers_of_node` from each removed symbol's
//!      definition, bounded by depth, node budget, and a wall-clock budget.
//!   4. **classify** — for every reached caller, ask
//!      [`crate::entrypoints::classify_with_content`] whether it is a user-facing entry
//!      point (Tauri command, HTTP route, CLI command, UI component, public API).
//!   5. **summarize** — turn the graph facts into a severity, a confidence,
//!      and a human sentence for the gate card.
//!
//! Every failure path returns a well-formed [`DeleteImpact`] (usually
//! [`ImpactSeverity::Unknown`]). This module never panics.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::callgraph::{CallerEdge, EdgeConfidence, ReverseGraph};
use crate::checkpoint::{CappedCheckpoint, CheckpointStore};
use crate::entrypoints::{self, EntryKind, EntryPoint};
use crate::models::AstNode;
use crate::parser::SemanticParser;

pub(crate) mod scoped;
use scoped::{scoped_scan, Coverage, SCOPED_MAX_FILES, SCOPED_SCAN_MS};

// ---------------------------------------------------------------------------
// Tunable budgets (kept private). Reverse-BFS over a large graph could run away
// without these; every cap that trips sets `truncated = true` so the card can
// tell the user the floor is conservative.
// ---------------------------------------------------------------------------

/// Maximum BFS depth (hop distance) we explore away from a removed symbol.
const MAX_DEPTH: usize = 8;
/// Hard ceiling on distinct caller nodes we will visit across all symbols.
const VISIT_BUDGET: usize = 4000;
/// Wall-clock budget for the analysis (graph walk + worktree scan each).
const TIME_BUDGET_MS: u128 = 1200;
/// Cap on files touched during the fallback worktree scan.
const MAX_SCAN_FILES: usize = 1500;
/// Wall-clock budget for one whole analysis — graph load plus every file's
/// walk. Past it, the files not yet walked come back truncated with no callers
/// rather than the command running on. A commit's change note should never be
/// the slow part of looking at the commit.
const ANALYSIS_DEADLINE_MS: u64 = 20_000;
/// A checkpoint older than this is "stale" and drags confidence down.
const STALE_SECS: u64 = 7 * 24 * 60 * 60; // 7 days
/// A checkpoint younger than this is "fresh" and may earn High confidence.
const FRESH_SECS: u64 = 24 * 60 * 60; // 1 day

// ---------------------------------------------------------------------------
// LOCKED public contract — see task spec. Do not change serde shapes.
// ---------------------------------------------------------------------------

/// The full verdict on deleting one or more symbols from a file.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteImpact {
    /// One human sentence for the gate card.
    pub summary: String,
    /// How bad this looks: leaf-safe, callers-only, feature-loss, or unknown.
    pub severity: ImpactSeverity,
    /// True when nothing calls the removed code (and we knew its definition).
    pub leaf: bool,
    /// Callers one hop away from the removed code (union across symbols).
    pub direct_callers: Vec<CallerInfo>,
    /// Total distinct callers reached at any depth.
    pub transitive_caller_count: usize,
    /// Distinct user-facing features reached, sorted by closeness.
    pub features: Vec<FeatureImpact>,
    /// Confidence in this verdict.
    pub confidence: Confidence,
    /// Always-present caveat about static-analysis blind spots.
    pub hedge: String,
    /// Where the graph came from: `"checkpoint" | "worktree" | "none"`.
    pub graph_source: String,
    /// Seconds since the source checkpoint was captured (checkpoint source only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub graph_staleness_secs: Option<u64>,
    /// True if any budget tripped, so counts are a floor.
    pub truncated: bool,
}

/// Severity buckets for the gate card, worst-known first in spirit.
#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImpactSeverity {
    /// No callers found and the symbol's definition was known — likely safe.
    LeafSafe,
    /// Callers exist but none reach a user-facing feature within range.
    CallersOnly,
    /// At least one user-facing feature depends on the removed code.
    FeatureLoss,
    /// We could not analyze (no graph, or symbol absent and no fallback).
    Unknown,
}

/// Confidence in the verdict.
#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    High,
    Medium,
    Low,
}

/// A single caller of the removed code.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallerInfo {
    /// The caller's identifier (function/class name) or a placeholder.
    pub symbol: String,
    /// Source file of the caller, if known.
    pub file: Option<String>,
    /// AST kind of the caller (e.g. `"function_definition"`).
    pub kind: String,
    /// Edge confidence, serialized `"exact" | "import_resolved" | "name_only"`.
    pub confidence: String,
}

/// A user-facing feature that the removed code feeds into.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FeatureImpact {
    /// Human feature name (from the entry point classifier).
    pub name: String,
    /// Entry kind, serialized snake_case (e.g. `"tauri_command"`).
    pub kind: String,
    /// The symbol that anchors the entry point.
    pub entry_symbol: String,
    /// File that declares the entry point.
    pub file: String,
    /// Minimum hop distance from a removed symbol to this entry point.
    pub hops: usize,
    /// The call chain that makes this break: from the entry point down to the
    /// removed symbol, e.g. `["sign_in_cmd", "verify_token"]` (entry first,
    /// removed symbol last). This is the "because" — *how* the deletion reaches
    /// the feature. Single-element only if reconstruction couldn't extend it.
    pub path: Vec<String>,
}

/// Neutral, multi-file blast radius for one changed file — the `change-note`
/// companion to [`DeleteImpact`]. Same reverse-BFS + entry-point classification,
/// but without the deletion framing (no severity / summary / hedge): just the
/// facts a per-file change card needs — who calls the changed symbols and which
/// user-facing features ride on them.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileImpact {
    /// The file these seeds belong to (repo-relative).
    pub file: String,
    /// Callers one hop from the changed symbols — the "re-check these" list.
    pub direct_callers: Vec<CallerInfo>,
    /// Total distinct dependents reached at any depth.
    pub transitive_caller_count: usize,
    /// User-facing features reached, closest first.
    pub features: Vec<FeatureImpact>,
    /// True when nothing in range depends on the changed symbols.
    pub leaf: bool,
    /// True if a graph-walk budget tripped, so counts are a floor.
    pub truncated: bool,
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// Blast radius for several `(file, changed-symbols)` seeds in one pass, loading
/// the semantic graph only once. Returns one [`FileImpact`] per input seed (same
/// order) plus the graph provenance (`"checkpoint" | "scoped" | "worktree" |
/// "none"`).
///
/// Used by `aura change-note`: it asks "who depends on the symbols this commit
/// touched", per file, with zero AI tokens. Symbols absent from the graph (e.g.
/// a just-added function not yet in a checkpoint) simply contribute no callers.
///
/// Bounded end to end: the graph comes from a size-capped checkpoint or a scan
/// scoped to the changed symbols (never a whole-repo parse), the reverse graph
/// is built once for all seeds, and the run stops at [`ANALYSIS_DEADLINE_MS`].
/// Anything cut short is reported `truncated` — its counts are a floor.
pub fn analyze_changes(
    repo_root: &Path,
    seeds: &[(String, Vec<String>)],
) -> (Vec<FileImpact>, String) {
    analyze_changes_within(repo_root, seeds, Duration::from_millis(ANALYSIS_DEADLINE_MS))
}

/// [`analyze_changes`] with an explicit overall budget (tests drive it to zero).
fn analyze_changes_within(
    repo_root: &Path,
    seeds: &[(String, Vec<String>)],
    budget: Duration,
) -> (Vec<FileImpact>, String) {
    let deadline = Instant::now() + budget;
    let files: Vec<&str> = seeds.iter().map(|(f, _)| f.as_str()).collect();
    let symbols: Vec<&str> = seeds
        .iter()
        .flat_map(|(_, syms)| syms.iter().map(String::as_str))
        .collect();
    let loaded = load_graph(repo_root, &files, &symbols, deadline);
    let source = loaded.source;
    let coverage = loaded.coverage;
    let graph = ReverseGraph::build_owned(loaded.nodes);

    let out = seeds
        .iter()
        .map(|(file, symbols)| {
            if past(Some(deadline)) {
                // Out of time before this file's walk began: say so rather
                // than report "no callers", which would read as a leaf.
                return FileImpact {
                    file: file.clone(),
                    direct_callers: Vec::new(),
                    transitive_caller_count: 0,
                    features: Vec::new(),
                    leaf: false,
                    truncated: true,
                };
            }
            let imp = build_impact_from_graph(&graph, file, symbols, repo_root, Some(deadline));
            let cut = coverage.cuts(symbols, !imp.direct_callers.is_empty());
            FileImpact {
                file: file.clone(),
                direct_callers: imp.direct_callers,
                transitive_caller_count: imp.transitive_caller_count,
                features: imp.features,
                // "Nothing calls this" holds only if every file naming the
                // file's symbols was read.
                leaf: imp.leaf && !coverage.misses_any(symbols),
                truncated: imp.truncated || cut,
            }
        })
        .collect();
    (out, source.as_str().to_string())
}

/// Analyze deleting `removed_symbols` from `file`. Never panics.
///
/// Loads the best available semantic graph (size-capped checkpoint → scan
/// scoped to the removed symbols → bounded worktree walk → none), with each
/// seed file re-parsed from disk, then delegates the pure graph reasoning to
/// [`build_impact_from_graph`]. All I/O lives here; the reasoning is pure and
/// unit-tested.
pub fn analyze_deletion(repo_root: &Path, file: &str, removed_symbols: &[String]) -> DeleteImpact {
    let deadline = Instant::now() + Duration::from_millis(ANALYSIS_DEADLINE_MS);
    let symbols: Vec<&str> = removed_symbols.iter().map(String::as_str).collect();
    let loaded = load_graph(repo_root, &[file], &symbols, deadline);
    let (graph_source, staleness) = (loaded.source, loaded.staleness);
    let coverage = loaded.coverage;

    if matches!(graph_source, GraphSource::None) {
        return unknown_impact("none", None);
    }

    let graph = ReverseGraph::build_owned(loaded.nodes);
    let mut impact = build_impact_from_graph(&graph, file, removed_symbols, repo_root, Some(deadline));
    impact.graph_source = graph_source.as_str().to_string();
    impact.graph_staleness_secs = staleness;
    if coverage.cuts(removed_symbols, !impact.direct_callers.is_empty()) {
        impact.truncated = true;
    }
    if impact.leaf && coverage.misses_any(removed_symbols) {
        // "Safe to delete" needs every file that names the symbol read. The
        // scan stopped before that, so the honest verdict is "can't tell".
        impact.leaf = false;
        impact.severity = ImpactSeverity::Unknown;
        impact.summary = UNKNOWN_SUMMARY.to_string();
    }

    // Re-derive confidence now that we know the real source/staleness, since
    // the pure builder assumes a worktree-grade (Medium-capped) source.
    impact.confidence = derive_confidence(
        impact.severity,
        graph_source,
        staleness,
        impact.truncated,
        impact_name_only_ratio(&impact),
        /* resolved */ !impact.leaf || matches!(impact.severity, ImpactSeverity::LeafSafe),
    );
    impact
}

/// True once `deadline` (if any) has passed.
fn past(deadline: Option<Instant>) -> bool {
    deadline.map(|d| Instant::now() >= d).unwrap_or(false)
}

/// Convert a [`DeleteImpact`] to JSON, falling back to `null` on the
/// (practically impossible) serialization failure rather than panicking.
pub fn to_json(impact: &DeleteImpact) -> serde_json::Value {
    serde_json::to_value(impact).unwrap_or(serde_json::Value::Null)
}

// ---------------------------------------------------------------------------
// Graph loading (I/O) — kept out of the pure reasoning path
// ---------------------------------------------------------------------------

/// Where the analyzed node set came from.
#[derive(Debug, Clone, Copy)]
enum GraphSource {
    Checkpoint,
    /// Parsed on demand: the seed files plus the files that name the changed
    /// symbols, hop by hop ([`scoped_scan`]).
    Scoped,
    Worktree,
    None,
}

impl GraphSource {
    fn as_str(self) -> &'static str {
        match self {
            GraphSource::Checkpoint => "checkpoint",
            GraphSource::Scoped => "scoped",
            GraphSource::Worktree => "worktree",
            GraphSource::None => "none",
        }
    }
}

/// Source-file extensions our parser understands (mirrors `SemanticParser`).
const SOURCE_EXTS: &[&str] = &[
    "py", "rs", "ts", "tsx", "js", "jsx", "go", "java", "cs", "rb", "cpp", "cc",
    "cxx", "hpp", "c", "h", "php", "swift", "kt", "kts",
];

/// Directories we never descend into during the worktree scan.
const SKIP_DIRS: &[&str] = &["node_modules", "target", ".git", "dist", ".aura"];

/// The node set an analysis runs over, and how much of the repo it covers.
struct LoadedGraph {
    nodes: Vec<AstNode>,
    source: GraphSource,
    staleness: Option<u64>,
    coverage: Coverage,
}

impl LoadedGraph {
    fn complete(nodes: Vec<AstNode>, source: GraphSource, staleness: Option<u64>) -> Self {
        LoadedGraph { nodes, source, staleness, coverage: Coverage::default() }
    }
}

/// Best-effort load of the semantic graph for analysing `files`' `symbols`.
/// Never errors; degrades step by step:
///
/// 1. the newest checkpoint, if its note fits
///    [`CheckpointStore::GRAPH_NOTE_MAX_BYTES`], with every seed file re-parsed
///    from disk so its caller picture is current;
/// 2. a scan scoped to the seed symbols ([`scoped_scan`]) — what a repo whose
///    checkpoint is too large to read, or that has none, gets instead of a
///    whole-repo parse;
/// 3. the bounded blind walk ([`scan_worktree`]) when `git grep` can't run;
/// 4. nothing.
fn load_graph(
    repo_root: &Path,
    files: &[&str],
    symbols: &[&str],
    deadline: Instant,
) -> LoadedGraph {
    load_graph_capped(repo_root, files, symbols, deadline, CheckpointStore::GRAPH_NOTE_MAX_BYTES)
}

/// [`load_graph`] with the checkpoint size cap as a parameter, so tests can
/// exercise the oversized-note path without writing 64 MiB.
fn load_graph_capped(
    repo_root: &Path,
    files: &[&str],
    symbols: &[&str],
    deadline: Instant,
    max_note_bytes: u64,
) -> LoadedGraph {
    // No symbol to ask about means every answer is "unknown" before any graph
    // is consulted; reading one would be pure cost.
    if symbols.iter().all(|s| s.trim().is_empty()) {
        return LoadedGraph::complete(Vec::new(), GraphSource::None, None);
    }

    // --- Attempt 1: newest checkpoint, size-capped, seed files re-parsed ---
    if let Ok(repo) = git2::Repository::open(repo_root) {
        if let CappedCheckpoint::Loaded(newest) =
            CheckpointStore::latest_checkpoint_capped(&repo, max_note_bytes)
        {
            let staleness = newest.age_secs();
            let mut nodes = newest.ast_nodes;
            for file in files {
                merge_current_file(&mut nodes, repo_root, file);
            }
            return LoadedGraph::complete(nodes, GraphSource::Checkpoint, Some(staleness));
        }
    }

    // --- Attempt 2: scan scoped to what changed ---
    let scan_deadline = deadline.min(Instant::now() + Duration::from_millis(SCOPED_SCAN_MS));
    if let Some(scoped) = scoped_scan(repo_root, files, symbols, scan_deadline, SCOPED_MAX_FILES) {
        if !scoped.nodes.is_empty() {
            return scoped;
        }
    }

    // --- Attempt 3: bounded worktree walk (already current on disk) ---
    let scanned = scan_worktree(repo_root);
    if !scanned.is_empty() {
        return LoadedGraph::complete(scanned, GraphSource::Worktree, None);
    }

    // --- Attempt 4: nothing ---
    LoadedGraph::complete(Vec::new(), GraphSource::None, None)
}

/// Re-parse the on-disk `file` and splice it into `nodes`, replacing any nodes
/// whose `file_path` points at the same file so the caller picture is current.
/// Failures are swallowed — we keep the checkpoint's view of the file.
fn merge_current_file(nodes: &mut Vec<AstNode>, repo_root: &Path, file: &str) {
    let abs = resolve_path(repo_root, file);
    let ext = match abs.extension().and_then(|e| e.to_str()) {
        Some(e) => e.to_string(),
        None => return,
    };
    let source = match std::fs::read_to_string(&abs) {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut parser = match SemanticParser::new() {
        Ok(p) => p,
        Err(_) => return,
    };
    let fresh = match parser.parse_file_with_path(&source, &ext, file) {
        Ok(n) => n,
        Err(_) => return,
    };

    // Drop the checkpoint's nodes for this file (match on path tail so a
    // relative checkpoint path and our normalized one still line up), then add
    // the freshly parsed ones.
    nodes.retain(|n| !same_file(n.file_path.as_deref(), file));
    nodes.extend(fresh);
}

/// A file's source, read at most once per analysis and borrowed thereafter.
///
/// `classify_with_content` wants the node's file already in hand; thousands of
/// reached nodes share a few hundred files between them, so the read belongs
/// to the file and not to the node. A file that cannot be read is remembered
/// as unreadable, so it is not retried once per node either.
fn file_source<'a>(
    cache: &'a mut HashMap<String, Option<String>>,
    repo_root: &Path,
    file: &str,
) -> Option<&'a str> {
    if !cache.contains_key(file) {
        let source = entrypoints::read_source(file, repo_root);
        cache.insert(file.to_string(), source);
    }
    cache.get(file).and_then(|v| v.as_deref())
}

/// Bounded recursive scan of `repo_root` for source files, parsing each into
/// AST nodes. Honors a file cap and a wall-clock budget; partial results are
/// fine. Never panics.
fn scan_worktree(repo_root: &Path) -> Vec<AstNode> {
    let start = Instant::now();
    let mut out: Vec<AstNode> = Vec::new();
    let mut files_seen = 0usize;
    let mut parser = match SemanticParser::new() {
        Ok(p) => p,
        Err(_) => return out,
    };

    // Manual stack walk so we can prune skip-dirs without an extra crate.
    let mut stack: Vec<std::path::PathBuf> = vec![repo_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if files_seen >= MAX_SCAN_FILES || start.elapsed().as_millis() > TIME_BUDGET_MS {
            break;
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            if files_seen >= MAX_SCAN_FILES || start.elapsed().as_millis() > TIME_BUDGET_MS {
                break;
            }
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir {
                // Skip explicit skip-dirs and any dotdir (covers .git, .aura,
                // and editor/tooling caches) cheaply.
                if name.starts_with('.') || SKIP_DIRS.iter().any(|d| *d == name) {
                    continue;
                }
                stack.push(path);
                continue;
            }
            let ext = match path.extension().and_then(|e| e.to_str()) {
                Some(e) => e,
                None => continue,
            };
            if !SOURCE_EXTS.contains(&ext) {
                continue;
            }
            files_seen += 1;
            let rel = rel_path(repo_root, &path);
            if let Ok(source) = std::fs::read_to_string(&path) {
                if let Ok(nodes) = parser.parse_file_with_path(&source, ext, &rel) {
                    out.extend(nodes);
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Pure reasoning core (no git/IO) — unit-tested directly
// ---------------------------------------------------------------------------

/// Build a [`DeleteImpact`] from an already-loaded node set. This is the pure
/// heart of the engine: it does the reverse-BFS, entry-point classification,
/// and summary/severity selection with no git or filesystem access (aside from
/// `entrypoints::classify_with_content`, which the caller controls via `repo_root`).
///
/// `analyze_deletion` delegates here after loading nodes; tests construct nodes
/// directly. The returned `graph_source` is left as `"worktree"` and
/// `graph_staleness_secs` as `None`; `analyze_deletion` overwrites both with the
/// real provenance.
#[cfg(test)]
fn build_impact_from_nodes(
    nodes: &[AstNode],
    file: &str,
    removed_symbols: &[String],
    repo_root: &Path,
) -> DeleteImpact {
    if nodes.is_empty() || removed_symbols.is_empty() {
        return unknown_impact("worktree", None);
    }
    build_impact_from_graph(&ReverseGraph::build(nodes), file, removed_symbols, repo_root, None)
}

/// [`build_impact_from_nodes`] over a graph that is already built.
///
/// Building the reverse graph is the expensive step — it indexes every node in
/// the set — and it depends only on the node set, never on which file is being
/// asked about. A change note asks about every file a commit touched, so it
/// builds the graph once and walks it once per file here. `deadline` is the
/// caller's overall clock; passing it marks the result truncated rather than
/// letting one file's walk spend the time of the files after it.
fn build_impact_from_graph(
    graph: &ReverseGraph,
    file: &str,
    removed_symbols: &[String],
    repo_root: &Path,
    deadline: Option<Instant>,
) -> DeleteImpact {
    if removed_symbols.is_empty() || graph.is_empty() {
        return unknown_impact("worktree", None);
    }

    let start = Instant::now();
    let mut truncated = false;
    let mut any_def_resolved = false;

    // node_id -> min hops from any removed symbol (0 = the removed def itself).
    let mut min_hops: HashMap<String, usize> = HashMap::new();
    // Edge confidence by which we *first* reached each caller node (for display).
    let mut reach_conf: HashMap<String, EdgeConfidence> = HashMap::new();
    // BFS predecessor on the shortest path found: caller node_id -> the
    // closer-to-removed node we expanded from. Lets us reconstruct the call
    // chain from an entry point down to the removed symbol (the "because").
    let mut came_from: HashMap<String, String> = HashMap::new();
    let mut name_only_edges = 0usize;
    let mut total_edges = 0usize;

    // Resolve every removed symbol's definition and seed it at hop 0 BEFORE
    // any BFS runs. This is what keeps the verdict independent of the order of
    // `removed_symbols`. When two co-deleted symbols call each other — a helper
    // and its only caller, a handler and the route it served: the single most
    // common multi-symbol delete — one is reached at hop 1 while walking back
    // from the other. A per-root `entry(id).or_insert(0)` could not lower that
    // already-recorded hop, so whichever symbol happened to come second in the
    // slice stayed at hop 1 and was then mis-counted as a *surviving* direct
    // caller / transitive caller / live feature of the very change deleting it,
    // and the opposite slice order produced a different severity. Seeding all
    // roots to 0 up front makes every later `hop < 0` relaxation a no-op, so a
    // removed symbol is never demoted from hop 0 whichever order the callers
    // arrive in. Roots then carry hop 0 and are excluded downstream (direct
    // callers want hop==1, transitive/feature loops skip hop==0).
    let mut roots: Vec<String> = Vec::new();
    for symbol in removed_symbols {
        // Symbol with no def in the graph contributes no callers; the
        // `any_def_resolved` / leaf logic still accounts for it.
        if let Some(id) = graph.resolve_def(symbol, Some(file)) {
            any_def_resolved = true;
            // Two names can resolve to the same node; seed and walk it once.
            if min_hops.insert(id.clone(), 0).is_none() {
                roots.push(id);
            }
        }
    }

    // Reverse-BFS from every seeded root.
    for start_id in &roots {
        // BFS frontier of (node_id, depth). The root def sits at depth 0.
        let mut frontier: Vec<(String, usize)> = vec![(start_id.clone(), 0)];

        while let Some((node_id, depth)) = frontier.pop() {
            if depth >= MAX_DEPTH {
                // At the depth wall: a node here is still a counted caller, but
                // we won't expand it. Only flag truncation if it *actually* has
                // further callers we're now suppressing (avoids false positives
                // on fully-explored shallow graphs).
                if !graph.callers_of_node(&node_id).is_empty() {
                    truncated = true;
                }
                continue;
            }
            if min_hops.len() >= VISIT_BUDGET
                || start.elapsed().as_millis() > TIME_BUDGET_MS
                || past(deadline)
            {
                truncated = true;
                break;
            }

            let callers = graph.callers_of_node(&node_id);
            for CallerEdge { caller_node_id, confidence } in callers {
                total_edges += 1;
                if matches!(confidence, EdgeConfidence::NameOnly) {
                    name_only_edges += 1;
                }
                let hop = depth + 1;
                let improved = match min_hops.get(&caller_node_id) {
                    Some(&existing) => hop < existing,
                    None => true,
                };
                if improved {
                    min_hops.insert(caller_node_id.clone(), hop);
                    reach_conf.insert(caller_node_id.clone(), confidence);
                    came_from.insert(caller_node_id.clone(), node_id.clone());
                    if min_hops.len() >= VISIT_BUDGET {
                        truncated = true;
                        break;
                    }
                    frontier.push((caller_node_id, hop));
                }
            }
        }
    }

    // ---- Direct callers (hop == 1), de-duped by node ----
    let mut direct_callers: Vec<CallerInfo> = Vec::new();
    let mut seen_direct: HashSet<String> = HashSet::new();
    for (node_id, &hops) in min_hops.iter() {
        if hops != 1 {
            continue;
        }
        if !seen_direct.insert(node_id.clone()) {
            continue;
        }
        if let Some(node) = graph.node(node_id) {
            let conf = reach_conf
                .get(node_id)
                .copied()
                .unwrap_or(EdgeConfidence::NameOnly);
            direct_callers.push(CallerInfo {
                symbol: node
                    .identifier
                    .clone()
                    .unwrap_or_else(|| "<anonymous>".to_string()),
                file: node.file_path.clone(),
                kind: node.kind.clone(),
                confidence: confidence_str(conf).to_string(),
            });
        }
    }
    // Stable, friendly ordering for the card.
    direct_callers.sort_by(|a, b| a.symbol.cmp(&b.symbol));

    // transitive count = all distinct callers reached (everything except the
    // removed defs themselves at hop 0).
    let transitive_caller_count = min_hops.values().filter(|&&h| h > 0).count();

    // ---- Entry-point classification over every reached caller node ----
    //
    // Nearest first, then by node id: the loop dedupes features by name, so
    // whichever node arrives first is the one whose call chain gets shown.
    // Taken straight off `min_hops` that was hash order, and the same delete
    // could explain itself through a different path each run.
    let mut reached: Vec<(&String, usize)> = min_hops
        .iter()
        .filter(|&(_, &hops)| hops > 0) // skip the removed defs themselves
        .map(|(id, &hops)| (id, hops))
        .collect();
    reached.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(b.0)));

    let mut features: Vec<FeatureImpact> = Vec::new();
    let mut seen_feat: HashSet<(String, String)> = HashSet::new();
    // One entry per file the reached nodes live in, not one per node.
    let mut sources: HashMap<String, Option<String>> = HashMap::new();
    // Classification reads source, so it gets the same wall-clock bound the
    // walk above has. Without one the command had a bounded search followed by
    // an unbounded explanation of it, and reported no ceiling had been hit.
    let classify_start = Instant::now();
    for (node_id, hops) in reached {
        if classify_start.elapsed().as_millis() > TIME_BUDGET_MS || past(deadline) {
            truncated = true;
            break;
        }
        let node = match graph.node(node_id) {
            Some(n) => n,
            None => continue,
        };
        // The bulk entry point: `classify` re-derives the node's source path
        // per call, and this loop runs once per reached caller rather than the
        // "handful" that API was written for.
        let content = node
            .file_path
            .as_deref()
            .and_then(|f| file_source(&mut sources, repo_root, f));
        if let Some(EntryPoint { kind, feature_name, entry_symbol, file: ef }) =
            entrypoints::classify_with_content(node, repo_root, content, true)
        {
            let key = (feature_name.clone(), ef.clone());
            if !seen_feat.insert(key) {
                continue;
            }
            features.push(FeatureImpact {
                name: feature_name,
                kind: entry_kind_str(kind).to_string(),
                entry_symbol,
                file: ef,
                hops,
                path: reconstruct_path(&graph, &came_from, &min_hops, node_id),
            });
        }
    }
    features.sort_by(|a, b| a.hops.cmp(&b.hops).then_with(|| a.name.cmp(&b.name)));

    // ---- Severity + summary ----
    let leaf = transitive_caller_count == 0 && any_def_resolved;
    let (severity, summary) = decide_severity_and_summary(
        file,
        removed_symbols,
        any_def_resolved,
        leaf,
        &direct_callers,
        transitive_caller_count,
        &features,
    );

    // The pure builder assumes worktree-grade provenance; `analyze_deletion`
    // recomputes confidence with real checkpoint freshness afterward.
    let name_only_ratio = if total_edges == 0 {
        0.0
    } else {
        name_only_edges as f64 / total_edges as f64
    };
    let confidence = derive_confidence(
        severity,
        GraphSource::Worktree,
        None,
        truncated,
        name_only_ratio,
        any_def_resolved,
    );

    DeleteImpact {
        summary,
        severity,
        leaf,
        direct_callers,
        transitive_caller_count,
        features,
        confidence,
        hedge: HEDGE.to_string(),
        graph_source: "worktree".to_string(),
        graph_staleness_secs: None,
        truncated,
    }
}

/// Pick severity and the human summary sentence from the graph facts.
fn decide_severity_and_summary(
    file: &str,
    removed_symbols: &[String],
    any_def_resolved: bool,
    leaf: bool,
    direct_callers: &[CallerInfo],
    transitive_caller_count: usize,
    features: &[FeatureImpact],
) -> (ImpactSeverity, String) {
    // No definition for any removed symbol and nothing reached → can't reason.
    if !any_def_resolved && transitive_caller_count == 0 {
        return (
            ImpactSeverity::Unknown,
            UNKNOWN_SUMMARY.to_string(),
        );
    }

    if !features.is_empty() {
        return (ImpactSeverity::FeatureLoss, feature_summary(file, removed_symbols, features));
    }

    if leaf {
        let name = primary_symbol(removed_symbols, file);
        return (
            ImpactSeverity::LeafSafe,
            format!(
                "No callers found in the graph for `{}` — likely safe to delete. \
                 Verify there are no dynamic/string/reflection references.",
                name
            ),
        );
    }

    // Callers exist but no features.
    (
        ImpactSeverity::CallersOnly,
        callers_only_summary(direct_callers, transitive_caller_count),
    )
}

/// Build the "Used by `a`, `b` (+N more)" sentence for the callers-only case.
fn callers_only_summary(direct_callers: &[CallerInfo], transitive: usize) -> String {
    let shown: Vec<String> = direct_callers
        .iter()
        .take(3)
        .map(|c| format!("`{}`", c.symbol))
        .collect();
    let extra = transitive.saturating_sub(shown.len());
    let names = if shown.is_empty() {
        // No hop-1 callers but transitive>0 (deeper-only) — keep it honest.
        format!("{} downstream caller(s)", transitive)
    } else if extra > 0 {
        format!("{} (+{} more)", shown.join(", "), extra)
    } else {
        shown.join(", ")
    };
    format!(
        "Used by {} — no user-facing feature reached within {} hops.",
        names, MAX_DEPTH
    )
}

/// Build the feature-loss sentence, scaling phrasing by feature count. Names
/// not just *which* feature breaks but *how* — the call chain that reaches it.
fn feature_summary(file: &str, removed_symbols: &[String], features: &[FeatureImpact]) -> String {
    let n = features.len();

    match n {
        1 => {
            let f = &features[0];
            // Single feature, single-ish symbol → name the symbol directly and
            // spell out the path that makes it break.
            let subject = primary_symbol(removed_symbols, file);
            format!("Deleting `{}` breaks **{}** — {}.", subject, f.name, explain_reach(f))
        }
        // A handful of features: name each with its entry symbol + nearest hop
        // so the human sees the concrete surface, not just a feature label.
        2 | 3 => {
            let list: Vec<String> = features
                .iter()
                .map(|f| format!("**{}** (via `{}`)", f.name, f.entry_symbol))
                .collect();
            format!("At least {} features depend on this: {}.", n, list.join(", "))
        }
        _ => {
            let lead: Vec<String> = features
                .iter()
                .take(3)
                .map(|f| format!("**{}**", f.name))
                .collect();
            format!(
                "At least {} features depend on this, including {}.",
                n,
                lead.join(", ")
            )
        }
    }
}

/// Spell out *how* a removed symbol reaches one entry point, using the call
/// chain: a direct call reads "the `x` command calls it directly"; a deeper
/// reach reads "… reaches it through `a` → `b`".
fn explain_reach(f: &FeatureImpact) -> String {
    let noun = entry_noun(&f.kind);
    // `path` is [entry, …, removed]. A direct call is length 2 (or hops == 1).
    if f.hops <= 1 || f.path.len() <= 2 {
        format!("the `{}` {} calls it directly", f.entry_symbol, noun)
    } else {
        // Skip the entry symbol itself (already named) and show the rest of the
        // chain down to the removed symbol.
        let chain: Vec<String> = f.path.iter().skip(1).map(|s| format!("`{}`", s)).collect();
        format!(
            "the `{}` {} reaches it through {}",
            f.entry_symbol,
            noun,
            chain.join(" → ")
        )
    }
}

/// Human noun for an entry kind, for prose.
fn entry_noun(kind: &str) -> &'static str {
    match kind {
        "tauri_command" => "command",
        "http_route" => "route",
        "cli_command" => "command",
        "ui_component" => "component",
        "public_api" => "API",
        _ => "entry point",
    }
}

/// Reconstruct the call chain from an entry-point node down to the removed
/// symbol that reached it: `[entry_symbol, …, removed_symbol]`. Walks the BFS
/// predecessor map back to a hop-0 root (a removed def). Falls back to just the
/// entry symbol if the chain can't be extended. Identifiers, not node ids.
fn reconstruct_path(
    graph: &ReverseGraph,
    came_from: &HashMap<String, String>,
    min_hops: &HashMap<String, usize>,
    entry_node_id: &str,
) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let mut cur = entry_node_id.to_string();
    let mut guard = 0usize;
    loop {
        ids.push(cur.clone());
        if min_hops.get(&cur).copied() == Some(0) {
            break; // reached a removed-symbol def (a BFS root)
        }
        match came_from.get(&cur) {
            Some(prev) => cur = prev.clone(),
            None => break,
        }
        guard += 1;
        if guard > MAX_DEPTH + 2 {
            break; // defensive: never loop on a malformed predecessor map
        }
    }
    ids.iter()
        .map(|id| {
            graph
                .node(id)
                .and_then(|n| n.identifier.clone())
                .unwrap_or_else(|| "<anonymous>".to_string())
        })
        .collect()
}

/// Choose the symbol name to feature in a sentence: the lone removed symbol if
/// there is exactly one, otherwise the file (so multi-symbol deletes read
/// naturally around the file).
fn primary_symbol(removed_symbols: &[String], file: &str) -> String {
    match removed_symbols {
        [one] => one.clone(),
        _ => format!("symbols in {}", short_file(file)),
    }
}

/// Derive confidence from provenance, staleness, truncation, and ambiguity.
fn derive_confidence(
    severity: ImpactSeverity,
    source: GraphSource,
    staleness: Option<u64>,
    truncated: bool,
    name_only_ratio: f64,
    resolved: bool,
) -> Confidence {
    // Unknown verdicts are inherently low-confidence.
    if matches!(severity, ImpactSeverity::Unknown) {
        return Confidence::Low;
    }

    // Start from a provenance ceiling.
    let mut conf = match source {
        GraphSource::Checkpoint => {
            let fresh = staleness.map(|s| s < FRESH_SECS).unwrap_or(false);
            if fresh && resolved {
                Confidence::High
            } else {
                Confidence::Medium
            }
        }
        GraphSource::Scoped | GraphSource::Worktree => Confidence::Medium,
        GraphSource::None => Confidence::Low,
    };

    // Drag down on ambiguity / staleness / truncation.
    let stale = staleness.map(|s| s > STALE_SECS).unwrap_or(false);
    let ambiguous = name_only_ratio > 0.5;
    if conf_rank(conf) > conf_rank(Confidence::Medium) && (ambiguous || stale || truncated) {
        conf = Confidence::Medium;
    }
    if ambiguous && (stale || truncated) {
        conf = Confidence::Low;
    }
    conf
}

/// Estimate the share of NameOnly edges from a finished impact, used by
/// `analyze_deletion`'s confidence recompute. Direct-caller confidences are the
/// observable proxy we have post-hoc.
fn impact_name_only_ratio(impact: &DeleteImpact) -> f64 {
    if impact.direct_callers.is_empty() {
        return 0.0;
    }
    let name_only = impact
        .direct_callers
        .iter()
        .filter(|c| c.confidence == "name_only")
        .count();
    name_only as f64 / impact.direct_callers.len() as f64
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

/// The always-present hedge line for the gate card.
const HEDGE: &str = "Static analysis only — dynamic dispatch, string-keyed lookups, \
reflection, and network/FFI calls are invisible, so real impact may be wider. \
Counts are a floor (\"at least\").";

/// Summary used whenever we genuinely cannot analyze.
const UNKNOWN_SUMMARY: &str =
    "Couldn't analyze impact (no semantic graph captured yet). Treat as potentially breaking.";

/// Construct an `Unknown` impact with the given provenance.
fn unknown_impact(graph_source: &str, staleness: Option<u64>) -> DeleteImpact {
    DeleteImpact {
        summary: UNKNOWN_SUMMARY.to_string(),
        severity: ImpactSeverity::Unknown,
        leaf: false,
        direct_callers: Vec::new(),
        transitive_caller_count: 0,
        features: Vec::new(),
        confidence: Confidence::Low,
        hedge: HEDGE.to_string(),
        graph_source: graph_source.to_string(),
        graph_staleness_secs: staleness,
        truncated: false,
    }
}

/// Serialize an [`EdgeConfidence`] to the card's string form.
fn confidence_str(c: EdgeConfidence) -> &'static str {
    match c {
        EdgeConfidence::Exact => "exact",
        EdgeConfidence::ImportResolved => "import_resolved",
        EdgeConfidence::NameOnly => "name_only",
    }
}

/// Serialize an [`EntryKind`] to snake_case (matching its serde rename).
fn entry_kind_str(k: EntryKind) -> &'static str {
    match k {
        EntryKind::TauriCommand => "tauri_command",
        EntryKind::HttpRoute => "http_route",
        EntryKind::CliCommand => "cli_command",
        EntryKind::UiComponent => "ui_component",
        EntryKind::PublicApi => "public_api",
    }
}

/// Total order over confidence for monotone comparisons (High > Medium > Low).
fn conf_rank(c: Confidence) -> u8 {
    match c {
        Confidence::Low => 0,
        Confidence::Medium => 1,
        Confidence::High => 2,
    }
}

/// True if `path` (possibly relative, possibly normalized) refers to `file`.
/// Equality after separator normalization, or an absolute path whose tail is
/// the relative one. The caller feeds this to `retain`, so a false positive
/// *deletes* another file's nodes: two differing relative paths are genuinely
/// different files (`src/auth.rs` is not `crates/api/src/auth.rs`), and the
/// tail match must be '/'-segment-aligned or `foo_src/auth.rs` swallows
/// `src/auth.rs`.
fn same_file(path: Option<&str>, file: &str) -> bool {
    let Some(p) = path else { return false };
    let pn = normalize_sep(p);
    let fn_ = normalize_sep(file);
    if pn == fn_ {
        return true;
    }
    let is_abs = |s: &str| s.starts_with('/') || (s.len() > 1 && s.as_bytes()[1] == b':');
    let tail_matches = |long: &str, short: &str| {
        !short.is_empty()
            && long.len() > short.len()
            && long.ends_with(short)
            && long.as_bytes()[long.len() - short.len() - 1] == b'/'
    };
    (is_abs(&pn) && !is_abs(&fn_) && tail_matches(&pn, &fn_))
        || (is_abs(&fn_) && !is_abs(&pn) && tail_matches(&fn_, &pn))
}

/// Normalize separators and strip a leading `./` for path comparison.
fn normalize_sep(p: &str) -> String {
    let p = p.replace('\\', "/");
    p.strip_prefix("./").map(|s| s.to_string()).unwrap_or(p)
}

/// Resolve `file` against `repo_root` if it is relative.
fn resolve_path(repo_root: &Path, file: &str) -> std::path::PathBuf {
    let p = Path::new(file);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        repo_root.join(p)
    }
}

/// Path of `path` relative to `repo_root` (forward-slashed), falling back to the
/// lossy full path if it is not under the root.
fn rel_path(repo_root: &Path, path: &Path) -> String {
    path.strip_prefix(repo_root)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.to_string_lossy().replace('\\', "/"))
}

/// Shorten a file path to its last component for prose.
fn short_file(file: &str) -> String {
    normalize_sep(file)
        .rsplit('/')
        .next()
        .unwrap_or(file)
        .to_string()
}

// ---------------------------------------------------------------------------
// Tests — exercise the pure builder with hand-built nodes (no git/IO).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// `same_file` feeds a destructive `retain` — a false positive deletes a
    /// different file's nodes from the checkpoint overlay.
    #[test]
    fn same_file_matches_only_the_actual_file() {
        // Equality, with normalization.
        assert!(same_file(Some("src/auth.rs"), "src/auth.rs"));
        assert!(same_file(Some("./src/auth.rs"), "src/auth.rs"));
        assert!(same_file(Some("src\\auth.rs"), "src/auth.rs"));
        // Absolute vs relative, same tail, segment-aligned: still the file.
        assert!(same_file(Some("/repo/src/auth.rs"), "src/auth.rs"));
        assert!(same_file(Some("src/auth.rs"), "/repo/src/auth.rs"));
        // Two differing relative paths are DIFFERENT files, even when one is
        // a path-suffix of the other — this was the destructive bug.
        assert!(!same_file(Some("crates/api/src/auth.rs"), "src/auth.rs"));
        assert!(!same_file(Some("src/auth.rs"), "crates/api/src/auth.rs"));
        // Non-segment-aligned tails never match, absolute or not.
        assert!(!same_file(Some("/repo/foo_src/auth.rs"), "src/auth.rs"));
        assert!(!same_file(Some("foo_src/auth.rs"), "src/auth.rs"));
        assert!(!same_file(None, "src/auth.rs"));
    }

    /// Minimal AstNode builder for tests.
    fn node(id: &str, ident: &str, kind: &str, file: &str) -> AstNode {
        AstNode {
            node_id: id.to_string(),
            kind: kind.to_string(),
            identifier: Some(ident.to_string()),
            content_hash: format!("hash-{id}"),
            children: Vec::new(),
            dependencies: Vec::new(),
            contains_secret: false,
            is_stub: false,
            derived_from: None,
            confidence: 1.0,
            file_path: Some(file.to_string()),
            start_line: Some(1),
            end_line: Some(2),
            signature: None,
            doc_comment: None,
            top_level: true,
        }
    }

    /// Two nodes can name the same feature in the same file — a symbol the
    /// checkpoint recorded twice, an impl method beside the free function it
    /// wraps. Only one of them gets to explain the feature, and it has to be
    /// the same one every run: the nearest to what is being deleted.
    ///
    /// The loop used to read straight off a `HashMap`, so the winner was hash
    /// order and a single delete could produce a one-hop explanation or a
    /// two-hop one on consecutive runs with nothing changed.
    #[test]
    fn the_nearest_caller_explains_a_feature_on_every_run() {
        let mut nearest = node("n_near", "onSavePanel", "function_declaration", "src/components/Panel.tsx");
        nearest.dependencies.push(crate::models::DependencyUri {
            name: "compute".to_string(),
            uri: None,
        });
        let mut middle = node("n_mid", "helper_fn", "function_definition", "src/math.rs");
        middle.dependencies.push(crate::models::DependencyUri {
            name: "compute".to_string(),
            uri: None,
        });
        // Same identifier and file as `nearest`, so both land on one feature
        // key — but this one is a hop further out.
        let mut farther = node("n_far", "onSavePanel", "function_declaration", "src/components/Panel.tsx");
        farther.dependencies.push(crate::models::DependencyUri {
            name: "helper_fn".to_string(),
            uri: None,
        });

        let nodes = vec![
            node("n_target", "compute", "function_definition", "src/math.rs"),
            nearest,
            middle,
            farther,
        ];

        // Each call builds fresh maps, so each one gets its own hash order.
        // One pass could pick the right winner by luck; twenty could not.
        for run in 0..20 {
            let impact = build_impact_from_nodes(
                &nodes,
                "src/math.rs",
                &["compute".to_string()],
                Path::new("/tmp/does-not-matter"),
            );
            let panel = impact
                .features
                .iter()
                .find(|f| f.file == "src/components/Panel.tsx")
                .unwrap_or_else(|| panic!("run {run}: the component should be a reached feature"));
            assert_eq!(
                panel.hops, 1,
                "run {run}: the feature was explained through the farther caller"
            );
        }
    }

    #[test]
    fn leaf_with_no_callers_is_safe() {
        // A lone function that resolves but nothing calls → LeafSafe.
        let nodes = vec![node("n_leaf", "orphan_helper", "function_definition", "src/util.rs")];
        let impact = build_impact_from_nodes(
            &nodes,
            "src/util.rs",
            &["orphan_helper".to_string()],
            Path::new("/tmp/does-not-matter"),
        );
        assert!(matches!(impact.severity, ImpactSeverity::LeafSafe));
        assert!(impact.leaf, "a callerless resolved symbol must be a leaf");
        assert_eq!(impact.transitive_caller_count, 0);
        assert!(impact.direct_callers.is_empty());
        assert!(impact.features.is_empty());
        assert!(impact.summary.contains("orphan_helper"));
        assert!(impact.summary.to_lowercase().contains("likely safe"));
        assert!(!impact.hedge.is_empty());
    }

    #[test]
    fn callers_only_chain_has_no_features() {
        // use_compute → compute, but use_compute is just an internal function
        // (not an entry point), so we expect CallersOnly with one direct caller.
        let target = node("n_target", "compute", "function_definition", "src/math.rs");
        let mut caller = node("n_caller", "use_compute", "function_definition", "src/math.rs");
        // Wire the call edge the test relies on (the bare `node()` builder
        // leaves `dependencies` empty).
        caller.dependencies.push(crate::models::DependencyUri {
            name: "compute".to_string(),
            uri: None,
        });
        let nodes = vec![target, caller];
        let impact = build_impact_from_nodes(
            &nodes,
            "src/math.rs",
            &["compute".to_string()],
            Path::new("/tmp/does-not-matter"),
        );
        assert!(
            matches!(impact.severity, ImpactSeverity::CallersOnly),
            "expected CallersOnly, got {:?}",
            impact.severity
        );
        assert!(!impact.leaf);
        assert_eq!(impact.transitive_caller_count, 1);
        assert_eq!(impact.direct_callers.len(), 1);
        assert_eq!(impact.direct_callers[0].symbol, "use_compute");
        assert!(impact.features.is_empty());
        assert!(impact.summary.contains("use_compute"));
        assert!(impact.summary.contains(&format!("{} hops", MAX_DEPTH)));
    }

    #[test]
    fn a_co_deleted_caller_is_not_a_surviving_caller() {
        // `old_handler` calls `old_helper`; BOTH are being deleted in the same
        // change. Neither is a surviving caller of the other, so the cluster is
        // a leaf: no direct callers, no transitive callers, no features.
        let helper = node("n_helper", "old_helper", "function_definition", "src/api.rs");
        let mut handler = node("n_handler", "old_handler", "function_definition", "src/api.rs");
        handler.dependencies.push(crate::models::DependencyUri {
            name: "old_helper".to_string(),
            uri: None,
        });
        let nodes = vec![helper, handler];
        let removed = ["old_helper".to_string(), "old_handler".to_string()];
        let impact = build_impact_from_nodes(
            &nodes,
            "src/api.rs",
            &removed,
            Path::new("/tmp/does-not-matter"),
        );
        assert_eq!(
            impact.transitive_caller_count, 0,
            "a symbol in the delete set is not a surviving caller"
        );
        assert!(impact.direct_callers.is_empty(), "no surviving direct callers");
        assert!(impact.features.is_empty());
        assert!(impact.leaf, "a self-contained co-deleted cluster is a leaf");
    }

    #[test]
    fn removed_symbol_order_does_not_change_the_verdict() {
        // Same node set + same delete set, only the *order* of removed_symbols
        // differs. Before the pre-seed fix this produced two different verdicts
        // (LeafSafe vs CallersOnly) because `entry().or_insert(0)` could not
        // reset a co-deleted symbol that was already reached at hop 1.
        let build = |removed: &[String]| {
            let helper = node("n_helper", "old_helper", "function_definition", "src/api.rs");
            let mut handler =
                node("n_handler", "old_handler", "function_definition", "src/api.rs");
            handler.dependencies.push(crate::models::DependencyUri {
                name: "old_helper".to_string(),
                uri: None,
            });
            build_impact_from_nodes(
                &[helper, handler],
                "src/api.rs",
                removed,
                Path::new("/tmp/does-not-matter"),
            )
        };
        let a = build(&["old_helper".to_string(), "old_handler".to_string()]);
        let b = build(&["old_handler".to_string(), "old_helper".to_string()]);
        assert_eq!(a.transitive_caller_count, b.transitive_caller_count);
        assert_eq!(a.leaf, b.leaf);
        assert_eq!(
            format!("{:?}", a.severity),
            format!("{:?}", b.severity),
            "the delete verdict must not depend on symbol order"
        );
    }

    #[test]
    fn a_real_outside_caller_still_survives_the_pre_seed() {
        // The pre-seed must not suppress a genuine caller that is NOT in the
        // delete set: `live_caller` calls `old_helper` (deleted) and stays a
        // hop-1 caller. Guards against over-correcting the co-delete fix.
        let mut live = node("n_live", "live_caller", "function_definition", "src/app.rs");
        live.dependencies.push(crate::models::DependencyUri {
            name: "old_helper".to_string(),
            uri: None,
        });
        let helper = node("n_helper", "old_helper", "function_definition", "src/api.rs");
        let impact = build_impact_from_nodes(
            &[helper, live],
            "src/api.rs",
            &["old_helper".to_string()],
            Path::new("/tmp/does-not-matter"),
        );
        assert_eq!(impact.transitive_caller_count, 1);
        assert_eq!(impact.direct_callers.len(), 1);
        assert_eq!(impact.direct_callers[0].symbol, "live_caller");
        assert!(!impact.leaf);
    }

    #[test]
    fn missing_symbol_with_empty_graph_is_unknown() {
        // Empty node set → can't even build a graph → Unknown, never panic.
        let impact = build_impact_from_nodes(
            &[],
            "src/ghost.rs",
            &["nonexistent".to_string()],
            Path::new("/tmp/does-not-matter"),
        );
        assert!(matches!(impact.severity, ImpactSeverity::Unknown));
        assert!(matches!(impact.confidence, Confidence::Low));
        assert!(!impact.leaf);
        assert!(impact.summary.to_lowercase().contains("couldn't analyze"));
    }

    #[test]
    fn symbol_absent_from_populated_graph_is_unknown() {
        // The graph has nodes, but `resolve_def` won't find our symbol and no
        // caller is reached → Unknown (we knew nothing about it).
        let nodes = vec![node("n_other", "unrelated", "function_definition", "src/other.rs")];
        let impact = build_impact_from_nodes(
            &nodes,
            "src/math.rs",
            &["does_not_exist".to_string()],
            Path::new("/tmp/does-not-matter"),
        );
        assert!(matches!(impact.severity, ImpactSeverity::Unknown));
        assert!(matches!(impact.confidence, Confidence::Low));
    }

    #[test]
    fn json_round_trips_camel_and_snake_case() {
        let nodes = vec![node("n_leaf", "orphan", "function_definition", "src/u.rs")];
        let impact = build_impact_from_nodes(
            &nodes,
            "src/u.rs",
            &["orphan".to_string()],
            Path::new("/tmp/x"),
        );
        let v = to_json(&impact);
        // camelCase struct fields:
        assert!(v.get("directCallers").is_some());
        assert!(v.get("transitiveCallerCount").is_some());
        assert!(v.get("graphSource").is_some());
        // snake_case enum value:
        assert_eq!(v.get("severity").and_then(|s| s.as_str()), Some("leaf_safe"));
        // Option<u64> skipped when None:
        assert!(v.get("graphStalenessSecs").is_none());
    }

    /// Build a `FeatureImpact` for the copy tests below.
    fn feat(name: &str, kind: &str, entry: &str, hops: usize, path: &[&str]) -> FeatureImpact {
        FeatureImpact {
            name: name.to_string(),
            kind: kind.to_string(),
            entry_symbol: entry.to_string(),
            file: "src-tauri/src/auth.rs".to_string(),
            hops,
            path: path.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn direct_feature_summary_names_the_command_path() {
        // verify_token is called directly by the Tauri command sign_in_cmd.
        let f = feat("Sign In", "tauri_command", "sign_in_cmd", 1, &["sign_in_cmd", "verify_token"]);
        let s = feature_summary("src-tauri/src/auth.rs", &["verify_token".to_string()], &[f]);
        assert!(s.contains("breaks **Sign In**"), "got: {s}");
        assert!(s.contains("`sign_in_cmd` command calls it directly"), "got: {s}");
    }

    #[test]
    fn multi_hop_feature_summary_spells_out_the_chain() {
        // verify_token <- check_session <- sign_in_cmd (the command), 2 hops.
        let f = feat(
            "Sign In",
            "tauri_command",
            "sign_in_cmd",
            2,
            &["sign_in_cmd", "check_session", "verify_token"],
        );
        let s = feature_summary("src-tauri/src/auth.rs", &["verify_token".to_string()], &[f]);
        assert!(s.contains("reaches it through"), "got: {s}");
        // The entry symbol is named once; the chain shows the rest down to the
        // removed symbol.
        assert!(s.contains("`check_session` → `verify_token`"), "got: {s}");
    }

    #[test]
    fn two_features_each_name_their_entry_symbol() {
        let a = feat("Sign In", "tauri_command", "sign_in_cmd", 1, &["sign_in_cmd", "verify_token"]);
        let b = feat("Export", "http_route", "export_handler", 1, &["export_handler", "verify_token"]);
        let s = feature_summary("src-tauri/src/auth.rs", &["verify_token".to_string()], &[a, b]);
        assert!(s.contains("At least 2 features"), "got: {s}");
        assert!(s.contains("**Sign In** (via `sign_in_cmd`)"), "got: {s}");
        assert!(s.contains("**Export** (via `export_handler`)"), "got: {s}");
    }

    // -- Bounded loading: scoped scan, size cap, one graph, deadline ---------

    /// A committed git repo holding `files`, so `git grep` sees them as tracked.
    pub(super) fn committed_repo(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        for (path, body) in files {
            let abs = dir.path().join(path);
            std::fs::create_dir_all(abs.parent().unwrap()).unwrap();
            std::fs::write(&abs, body).unwrap();
        }
        let mut index = repo.index().unwrap();
        index.add_all(["*"].iter(), git2::IndexAddOption::FORCE, None).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("Aura Test", "test@aura.local").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "fixture", &tree, &[]).unwrap();
        dir
    }

    /// core.computeTotal ← cart.cartSummary ← page.renderCheckoutPage, plus a
    /// file that never mentions any of them and a vendored caller that must
    /// stay unread.
    pub(super) fn checkout_fixture() -> tempfile::TempDir {
        committed_repo(&[
            ("src/core.ts", "export function computeTotal(a: number) {\n  return a * 2;\n}\n"),
            (
                "src/cart.ts",
                "import { computeTotal } from \"./core\";\n\
                 export function cartSummary(n: number) {\n  return computeTotal(n) + 1;\n}\n",
            ),
            (
                "src/page.ts",
                "import { cartSummary } from \"./cart\";\n\
                 export function renderCheckoutPage() {\n  return cartSummary(3);\n}\n",
            ),
            ("src/unrelated.ts", "export function formatDate(d: string) {\n  return d.trim();\n}\n"),
            (
                "node_modules/vendor/index.ts",
                "export function vendoredCaller() {\n  return computeTotal(1);\n}\n",
            ),
        ])
    }

    pub(super) fn files_of(nodes: &[AstNode]) -> HashSet<String> {
        nodes.iter().filter_map(|n| n.file_path.clone()).collect()
    }

    #[test]
    fn a_change_note_without_a_checkpoint_finds_callers_through_the_scoped_scan() {
        let dir = checkout_fixture();
        let seeds = vec![("src/core.ts".to_string(), vec!["computeTotal".to_string()])];
        let (impacts, source) = analyze_changes_within(dir.path(), &seeds, Duration::from_secs(30));

        assert_eq!(source, "scoped");
        let fi = &impacts[0];
        let direct: Vec<&str> = fi.direct_callers.iter().map(|c| c.symbol.as_str()).collect();
        assert!(direct.contains(&"cartSummary"), "direct callers: {direct:?}");
        assert!(fi.transitive_caller_count >= 2, "two callers up the chain: {}", fi.transitive_caller_count);
        assert!(!fi.leaf);
        assert!(!fi.truncated, "nothing was cut short");
    }

    #[test]
    fn an_oversized_checkpoint_is_not_read_and_the_scan_is_scoped_instead() {
        let dir = checkout_fixture();
        let repo = git2::Repository::open(dir.path()).unwrap();
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        let cp: crate::checkpoint::CheckpointData = serde_json::from_value(serde_json::json!({
            "id": "whole-repo",
            "agent_id": "test",
            "intent": "baseline",
            "ast_nodes": [],
            "timestamp": 1_800_000_000_000u64,
        }))
        .unwrap();
        CheckpointStore::add_note(&repo, &head, &cp).unwrap();

        let far = Instant::now() + Duration::from_secs(30);
        let fits = load_graph_capped(dir.path(), &["src/core.ts"], &["computeTotal"], far, 1 << 20);
        assert!(matches!(fits.source, GraphSource::Checkpoint), "a note under the cap is used");

        let refused = load_graph_capped(dir.path(), &["src/core.ts"], &["computeTotal"], far, 16);
        assert!(matches!(refused.source, GraphSource::Scoped), "an oversized note is skipped");
        assert!(files_of(&refused.nodes).contains("src/cart.ts"));
    }

    #[test]
    fn past_the_deadline_every_file_comes_back_truncated_not_leaf() {
        let dir = checkout_fixture();
        let seeds = vec![
            ("src/core.ts".to_string(), vec!["computeTotal".to_string()]),
            ("src/unrelated.ts".to_string(), vec!["formatDate".to_string()]),
        ];
        let (impacts, _) = analyze_changes_within(dir.path(), &seeds, Duration::ZERO);

        assert_eq!(impacts.len(), 2);
        for fi in &impacts {
            assert!(fi.truncated, "{} must say its counts are a floor", fi.file);
            assert!(!fi.leaf, "{} must not claim nothing calls it", fi.file);
        }
    }

    #[test]
    fn one_shared_graph_answers_each_file_exactly_as_a_graph_per_file_would() {
        let mut caller_a = node("c_a", "useAlpha", "function_declaration", "src/ui.ts");
        caller_a.dependencies.push(crate::models::DependencyUri { name: "alpha".into(), uri: None });
        let mut caller_b = node("c_b", "useBeta", "function_declaration", "src/ui.ts");
        caller_b.dependencies.push(crate::models::DependencyUri { name: "beta".into(), uri: None });
        let mut top = node("c_top", "screen", "function_declaration", "src/screen.ts");
        top.dependencies.push(crate::models::DependencyUri { name: "useAlpha".into(), uri: None });
        let nodes = vec![
            node("d_a", "alpha", "function_declaration", "src/a.ts"),
            node("d_b", "beta", "function_declaration", "src/b.ts"),
            caller_a,
            caller_b,
            top,
        ];
        let root = Path::new(".");
        let shared = ReverseGraph::build(&nodes);
        for (file, sym) in [("src/a.ts", "alpha"), ("src/b.ts", "beta")] {
            let syms = vec![sym.to_string()];
            let alone = build_impact_from_nodes(&nodes, file, &syms, root);
            let once = build_impact_from_graph(&shared, file, &syms, root, None);
            let names = |i: &DeleteImpact| i.direct_callers.iter().map(|c| c.symbol.clone()).collect::<Vec<_>>();
            assert_eq!(names(&alone), names(&once), "{file}");
            assert_eq!(alone.transitive_caller_count, once.transitive_caller_count, "{file}");
            assert_eq!(alone.leaf, once.leaf, "{file}");
        }
        assert_eq!(
            build_impact_from_graph(&shared, "src/a.ts", &["alpha".to_string()], root, None)
                .transitive_caller_count,
            2,
            "alpha ← useAlpha ← screen",
        );
    }

    #[test]
    fn build_owned_is_the_same_graph_as_build() {
        let mut caller = node("c", "caller", "function_declaration", "src/x.ts");
        caller.dependencies.push(crate::models::DependencyUri { name: "target".into(), uri: None });
        let nodes = vec![node("t", "target", "function_declaration", "src/y.ts"), caller];
        let borrowed = ReverseGraph::build(&nodes);
        let owned = ReverseGraph::build_owned(nodes.clone());
        let id = borrowed.resolve_def("target", None).unwrap();
        assert_eq!(owned.resolve_def("target", None).as_deref(), Some(id.as_str()));
        assert_eq!(
            borrowed.callers_of_node(&id).len(),
            owned.callers_of_node(&id).len(),
        );
    }
}

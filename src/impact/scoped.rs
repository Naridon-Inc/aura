//! The scoped scan: parse only the part of a repo a change can reach.
//!
//! When there is no checkpoint small enough to read, impact analysis still
//! needs the files that could call the changed symbols. Rather than parse the
//! whole tree, [`scoped_scan`] finds which tracked files name them, parses
//! those, and follows the callers it finds outward a few hops, within a file
//! cap and a deadline. What it could not read is reported in a
//! [`Coverage`] so each file's answer can say whether it is a floor.
//!
//! A file whose bytes are what the newest save point parsed is not parsed
//! again: its saved nodes are the same nodes, read for one hash and one
//! small piece. On a large repo whose save point is too big to read whole,
//! that is most of the files a scan reaches.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use super::{normalize_sep, GraphSource, LoadedGraph, SKIP_DIRS, SOURCE_EXTS};
use crate::callgraph;
use crate::checkpoint::CheckpointStore;
use crate::models::AstNode;
use crate::parser::SemanticParser;
use crate::savepoint::read::Budget;
use crate::savepoint::{Limits, SavePoint};

/// The scoped scan's share of [`super::ANALYSIS_DEADLINE_MS`]; the rest is left for
/// the walks over what it found.
pub(super) const SCOPED_SCAN_MS: u64 = 10_000;
/// Most files the scoped scan parses, seed files included.
pub(super) const SCOPED_MAX_FILES: usize = 600;
/// Caller hops the scoped scan follows out from the changed symbols. The walk
/// itself goes to [`super::MAX_DEPTH`]; past this many hops the scan stops reading
/// new files and the counts are marked as a floor.
const SCOPED_HOPS: usize = 3;
/// Most bytes of `git ls-files` output read (a path list, ~100 bytes a file).
const LIST_OUTPUT_CAP: u64 = 64 * 1024 * 1024;
/// Source files larger than this are generated bundles or data, not code a
/// person calls into; the mention search skips them.
const MAX_SOURCE_BYTES: u64 = 8 * 1024 * 1024;

/// What a scoped scan left unread. Empty for a checkpoint or the blind walk,
/// whose own limits are reported by the walk itself.
#[derive(Debug, Default)]
pub(super) struct Coverage {
    /// Names whose mentions were not all read: skipped as too common to cover
    /// within the file cap, or cut by the deadline. A seed whose own symbol is
    /// here can't be called a leaf, and its counts are a floor.
    pub(super) uncovered: HashSet<String>,
    /// The scan stopped before following every caller ring outward, so a seed
    /// that does have callers may have more than were counted.
    pub(super) deep_partial: bool,
}

impl Coverage {
    /// True if any of `symbols` went unread.
    pub(super) fn misses_any(&self, symbols: &[String]) -> bool {
        !self.uncovered.is_empty()
            && symbols.iter().any(|s| self.uncovered.contains(&callgraph::bare_name(s)))
    }

    /// Whether a seed's counts are a floor: one of its own symbols went
    /// unread, or it has callers and the caller rings were cut short.
    pub(super) fn cuts(&self, symbols: &[String], has_callers: bool) -> bool {
        self.misses_any(symbols) || (self.deep_partial && has_callers)
    }
}

/// Parse only the part of the repo a change can reach.
///
/// Starts from the seed files, then reads the tracked source files that name a
/// changed symbol as a whole word ([`find_mentions`]), then the files that name
/// one of the definitions found calling those, out to [`SCOPED_HOPS`] hops. A 13-file
/// commit in a 13,000-file repo reads the files that can actually be callers,
/// not the repo.
///
/// Within a hop the rarest names go first, and a name whose mentions don't all
/// fit in what is left of `max_files` is skipped whole rather than half-read:
/// one generic method name (`execute`, in 2,000 files) must not use up the
/// budget that the commit's distinctive names need, nor make every file in the
/// commit look partial. Skipped names are reported in
/// [`Coverage::uncovered`].
///
/// Returns `None` when there is nothing to search for or `git` can't list the
/// tracked files (not a git checkout), so the caller can fall back to the
/// blind walk.
pub(super) fn scoped_scan(
    repo_root: &Path,
    files: &[&str],
    symbols: &[&str],
    deadline: Instant,
    max_files: usize,
) -> Option<LoadedGraph> {
    let mut frontier: HashSet<String> = symbols
        .iter()
        .map(|s| callgraph::bare_name(s))
        .filter(|n| searchable_name(n))
        .collect();
    if frontier.is_empty() {
        return None;
    }
    let repo = git2::Repository::discover(repo_root).ok()?;
    let top = repo.workdir()?.to_path_buf();
    let tracked = tracked_sources(&top, deadline)?;
    let mut parser = SemanticParser::new().ok()?;
    let saved = Saved::newest(&repo, deadline);

    let mut nodes: Vec<AstNode> = Vec::new();
    let mut parsed: HashSet<String> = HashSet::new();
    for file in files {
        let rel = normalize_sep(file);
        if parsed.insert(rel.clone()) {
            let fresh = parse_rel(&mut parser, &saved, &top, &rel);
            // Same-file callers of a changed symbol are callers too; their
            // own callers live in other files and belong in the first hop.
            extend_frontier(&mut frontier, &fresh, symbols);
            nodes.extend(fresh);
        }
    }

    let mut searched: HashSet<String> = HashSet::new();
    let mut uncovered: HashSet<String> = HashSet::new();
    let mut deep_partial = false;
    for _ in 0..SCOPED_HOPS {
        let names: Vec<String> = frontier
            .iter()
            .filter(|n| !searched.contains(*n))
            .cloned()
            .collect();
        if names.is_empty() {
            break;
        }
        if Instant::now() >= deadline {
            uncovered.extend(names);
            break;
        }
        let hits = find_mentions(&top, &tracked, &names, deadline);
        searched.extend(names.iter().cloned());
        if !hits.complete {
            // The search itself was cut, so any name may have mentions in the
            // files it never reached.
            uncovered.extend(names.iter().cloned());
        }

        let wanted: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut next: HashSet<String> = HashSet::new();
        let mut by_rarity: Vec<(&String, &Vec<String>)> = hits.by_name.iter().collect();
        by_rarity.sort_by(|a, b| a.1.len().cmp(&b.1.len()).then_with(|| a.0.cmp(b.0)));
        for (name, mentions) in by_rarity {
            let unread: Vec<&String> = mentions.iter().filter(|f| !parsed.contains(*f)).collect();
            if parsed.len() + unread.len() > max_files || Instant::now() >= deadline {
                uncovered.insert(name.clone());
                continue;
            }
            for rel in unread {
                if Instant::now() >= deadline {
                    uncovered.insert(name.clone());
                    break;
                }
                parsed.insert(rel.clone());
                let fresh = parse_rel(&mut parser, &saved, &top, rel);
                extend_frontier(&mut next, &fresh, &wanted);
                nodes.extend(fresh);
            }
        }
        frontier.extend(next);
    }
    // Any name left unread past the seeds' own, and any caller found on the
    // last hop whose callers were never searched, means the rings stop early.
    if uncovered.iter().any(|n| !symbols.iter().any(|s| callgraph::bare_name(s) == *n))
        || frontier.iter().any(|n| !searched.contains(n) && !uncovered.contains(n))
    {
        deep_partial = true;
    }

    Some(LoadedGraph {
        nodes,
        source: GraphSource::Scoped,
        staleness: None,
        coverage: Coverage { uncovered, deep_partial },
    })
}

/// Add to `frontier` every definition in `fresh` that calls one of `names` —
/// the next ring of callers whose own callers are worth searching for.
fn extend_frontier(frontier: &mut HashSet<String>, fresh: &[AstNode], names: &[&str]) {
    if names.is_empty() {
        return;
    }
    for node in fresh {
        if !callgraph::is_definition(node) {
            continue;
        }
        let calls_one = node.dependencies.iter().any(|d| {
            let callee = callgraph::bare_name(&d.name);
            names.iter().any(|n| callgraph::bare_name(n) == callee)
        });
        if !calls_one {
            continue;
        }
        if let Some(ident) = node.identifier.as_deref() {
            let ident = callgraph::bare_name(ident);
            if searchable_name(&ident) {
                frontier.insert(ident);
            }
        }
    }
}

/// A name worth searching for: a plain identifier, not a builtin, and long
/// enough that a whole-word match means something.
fn searchable_name(name: &str) -> bool {
    name.chars().count() >= 3
        && name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '$')
        && !callgraph::is_builtin(name)
}

/// The newest save point, to take unchanged files' nodes from.
struct Saved<'r> {
    point: Option<SavePoint<'r>>,
    budget: Budget,
}

impl<'r> Saved<'r> {
    fn newest(repo: &'r git2::Repository, deadline: Instant) -> Self {
        Saved {
            point: CheckpointStore::latest_save_point(repo),
            budget: Budget::new(Limits {
                max_piece_bytes: CheckpointStore::GRAPH_NOTE_MAX_BYTES,
                max_bytes: u64::MAX,
                deadline: Some(deadline),
                skip_oversized: true,
            }),
        }
    }

    /// The saved nodes of `rel`, if `bytes` is what they were parsed from
    /// and the save point would have parsed it as `ext` too.
    fn nodes(&self, rel: &str, ext: &str, bytes: &[u8]) -> Option<Vec<AstNode>> {
        let point = self.point.as_ref()?;
        if crate::detect_lang_ext(rel) != ext {
            return None;
        }
        point.nodes_if_unchanged::<AstNode>(&self.budget, rel, bytes).ok().flatten()
    }
}

/// Parse one repo-relative file under `top`, or take its nodes from the
/// newest save point when it has not changed since; anything unreadable or
/// unparseable contributes nothing.
fn parse_rel(parser: &mut SemanticParser, saved: &Saved<'_>, top: &Path, rel: &str) -> Vec<AstNode> {
    let abs = top.join(rel);
    let Some(ext) = abs.extension().and_then(|e| e.to_str()) else {
        return Vec::new();
    };
    if !SOURCE_EXTS.contains(&ext) {
        return Vec::new();
    }
    let Ok(bytes) = std::fs::read(&abs) else {
        return Vec::new();
    };
    if let Some(nodes) = saved.nodes(rel, ext, &bytes) {
        return nodes;
    }
    let Ok(source) = String::from_utf8(bytes) else {
        return Vec::new();
    };
    parser.parse_file_with_path(&source, ext, rel).unwrap_or_default()
}

/// The source files under `top` (repo-relative) that name `name` as a whole
/// word, and whether every file was read before `budget` ran out. Tracked
/// files are found with the listing impact analysis uses; files git does not
/// track yet but would (not ignored) are searched too, so a file an agent
/// created a minute ago is not missed. `None` when `top` is not a checkout.
pub(crate) fn files_naming(top: &Path, name: &str, budget: Duration) -> Option<(Vec<String>, bool)> {
    let deadline = Instant::now() + budget;
    let mut files = tracked_sources(top, deadline)?;
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C").arg(top).args(["ls-files", "-z", "--others", "--exclude-standard", "--"]);
    for ext in SOURCE_EXTS {
        cmd.arg(format!("*.{ext}"));
    }
    if let Some(Run::Done { status: 0, stdout }) = run_with_deadline(cmd, deadline, LIST_OUTPUT_CAP) {
        files.extend(
            stdout
                .split(|b| *b == 0)
                .filter(|p| !p.is_empty())
                .map(|p| String::from_utf8_lossy(p).replace('\\', "/"))
                .filter(|rel| !rel.split('/').any(|seg| SKIP_DIRS.contains(&seg))),
        );
    }
    let found = find_mentions(top, &files, &[name.to_string()], deadline);
    let hits = found.by_name.get(name).cloned().unwrap_or_default();
    Some((hits, found.complete))
}

/// Which files name each searched-for name, and whether that is the whole
/// answer.
struct Mentions {
    /// name -> repo-relative files naming it as a whole word, in tracked
    /// order. A name with no mentions is absent.
    by_name: HashMap<String, Vec<String>>,
    /// False when the deadline stopped the search before the last file.
    complete: bool,
}

/// Tracked source files under `top`, repo-relative, with vendored and build
/// directories dropped. `None` when `git` can't list them (not a checkout).
fn tracked_sources(top: &Path, deadline: Instant) -> Option<Vec<String>> {
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C").arg(top).args(["ls-files", "-z", "--"]);
    for ext in SOURCE_EXTS {
        cmd.arg(format!("*.{ext}"));
    }
    let Run::Done { status: 0, stdout } = run_with_deadline(cmd, deadline, LIST_OUTPUT_CAP)? else {
        return None;
    };
    Some(
        stdout
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| String::from_utf8_lossy(p).replace('\\', "/"))
            .filter(|rel| !rel.split('/').any(|seg| SKIP_DIRS.contains(&seg)))
            .collect(),
    )
}

/// Which of `files` (repo-relative, under `top`) name any of `names` as a
/// whole word — the match `git grep -w -F` makes, in one pass per call whose
/// cost is the bytes read, not bytes × names. `git grep` tries every pattern
/// on every line: on a 13k-file repo 200 names took it 10 s and 1,000 names
/// nearly two minutes, and a caller ring is easily that wide. Binary files and
/// files over [`MAX_SOURCE_BYTES`] are skipped.
fn find_mentions(top: &Path, files: &[String], names: &[String], deadline: Instant) -> Mentions {
    use std::io::Read;

    let wanted: HashSet<&str> = names.iter().map(String::as_str).collect();
    let (min_len, max_len) = names
        .iter()
        .fold((usize::MAX, 0), |(lo, hi), n| (lo.min(n.len()), hi.max(n.len())));
    let mut by_name: HashMap<String, Vec<String>> = HashMap::new();
    let mut buf: Vec<u8> = Vec::new();
    let mut here: HashSet<&str> = HashSet::new();
    for rel in files {
        if Instant::now() >= deadline {
            return Mentions { by_name, complete: false };
        }
        buf.clear();
        let Ok(file) = std::fs::File::open(top.join(rel)) else {
            continue;
        };
        if file.take(MAX_SOURCE_BYTES + 1).read_to_end(&mut buf).is_err()
            || buf.len() as u64 > MAX_SOURCE_BYTES
            || looks_binary(&buf)
        {
            continue;
        }
        here.clear();
        for word in words(&buf) {
            if word.len() < min_len || word.len() > max_len {
                continue;
            }
            let Some(name) = std::str::from_utf8(word).ok().and_then(|w| wanted.get(w)) else {
                continue;
            };
            if here.insert(*name) {
                by_name.entry((*name).to_string()).or_default().push(rel.clone());
            }
        }
    }
    Mentions { by_name, complete: true }
}

/// The identifier-like runs in `src`: ASCII letters, digits, `_` and `$`, plus
/// every non-ASCII byte so a Unicode identifier stays one word. Splitting only
/// at ASCII bytes keeps each word valid UTF-8 whenever `src` is.
fn words(src: &[u8]) -> impl Iterator<Item = &[u8]> {
    src.split(|b| !(b.is_ascii_alphanumeric() || *b == b'_' || *b == b'$' || *b >= 0x80))
        .filter(|w| !w.is_empty())
}

/// Git's test: a NUL in the first 8,000 bytes means binary.
fn looks_binary(buf: &[u8]) -> bool {
    buf[..buf.len().min(8000)].contains(&0)
}

enum Run {
    Done { status: i32, stdout: Vec<u8> },
    /// Killed at the deadline or at the output cap; what it printed is
    /// discarded because it can't be told apart from a whole answer.
    Cut,
}

/// Run `cmd` to completion, or until `deadline` or `output_cap` bytes of
/// output, killing it then so a slow or runaway command can't outlive the
/// analysis. `None` if it can't be spawned.
fn run_with_deadline(
    mut cmd: std::process::Command,
    deadline: Instant,
    output_cap: u64,
) -> Option<Run> {
    use std::io::Read;
    use std::process::Stdio;

    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    // Drain on a thread so a large result can't fill the pipe and stall the
    // child while we wait on it. One byte past the cap tells us it was hit.
    let mut reader = Some(std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.take(output_cap + 1).read_to_end(&mut buf);
        buf
    }));
    let mut drained: Option<Vec<u8>> = None;
    let stop = |child: &mut std::process::Child,
                reader: &mut Option<std::thread::JoinHandle<Vec<u8>>>| {
        let _ = child.kill();
        let _ = child.wait();
        if let Some(r) = reader.take() {
            let _ = r.join();
        }
    };
    loop {
        // The reader ends at EOF or at the cap. Over the cap, stop now: the
        // child would otherwise block on a pipe nobody reads.
        if reader.as_ref().is_some_and(|r| r.is_finished()) {
            let buf = reader.take().and_then(|r| r.join().ok()).unwrap_or_default();
            if buf.len() as u64 > output_cap {
                stop(&mut child, &mut reader);
                return Some(Run::Cut);
            }
            drained = Some(buf);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = match drained.take() {
                    Some(buf) => buf,
                    None => reader.take().and_then(|r| r.join().ok()).unwrap_or_default(),
                };
                if stdout.len() as u64 > output_cap {
                    return Some(Run::Cut);
                }
                return Some(Run::Done { status: status.code().unwrap_or(-1), stdout });
            }
            Ok(None) if Instant::now() >= deadline => {
                stop(&mut child, &mut reader);
                return Some(Run::Cut);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(_) => {
                stop(&mut child, &mut reader);
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::impact::tests::{checkout_fixture, committed_repo, files_of};

    #[test]
    fn scoped_scan_reads_the_callers_and_nothing_else() {
        let dir = checkout_fixture();
        let far = Instant::now() + Duration::from_secs(30);
        let got = scoped_scan(dir.path(), &["src/core.ts"], &["computeTotal"], far, SCOPED_MAX_FILES)
            .expect("git grep runs in a git checkout");

        let files = files_of(&got.nodes);
        assert!(files.contains("src/core.ts"), "seed file parsed: {files:?}");
        assert!(files.contains("src/cart.ts"), "direct caller's file read: {files:?}");
        assert!(files.contains("src/page.ts"), "second hop read: {files:?}");
        assert!(!files.contains("src/unrelated.ts"), "a file naming none of them is not read");
        assert!(
            !files.iter().any(|f| f.starts_with("node_modules/")),
            "vendored code is never read: {files:?}",
        );
        assert!(matches!(got.source, GraphSource::Scoped));
        assert!(got.coverage.uncovered.is_empty(), "every name was read: {:?}", got.coverage);
        assert!(!got.coverage.deep_partial, "the chain ends inside the hop limit");
    }

    #[test]
    fn a_name_too_common_for_the_cap_is_skipped_whole_and_blamed_only_on_its_own_file() {
        // `execute` is named in six files; `computeTotal` in one. With room
        // for four files, the rare name's caller chain must still be read in
        // full, and only the seed that changed `execute` is left uncertain.
        let mut files: Vec<(String, String)> = vec![
            ("src/core.ts".into(), "export function computeTotal(a: number) {\n  return a * 2;\n}\n".into()),
            (
                "src/cart.ts".into(),
                "import { computeTotal } from \"./core\";\n\
                 export function cartSummary(n: number) {\n  return computeTotal(n) + 1;\n}\n"
                    .into(),
            ),
            (
                "src/page.ts".into(),
                "import { cartSummary } from \"./cart\";\n\
                 export function renderCheckoutPage() {\n  return cartSummary(3);\n}\n"
                    .into(),
            ),
            ("src/task.ts".into(), "export function execute() {\n  return 1;\n}\n".into()),
        ];
        for i in 0..6 {
            files.push((
                format!("src/use{i}.ts"),
                format!("import {{ execute }} from \"./task\";\nexport function use{i}() {{\n  return execute();\n}}\n"),
            ));
        }
        let refs: Vec<(&str, &str)> = files.iter().map(|(p, c)| (p.as_str(), c.as_str())).collect();
        let dir = committed_repo(&refs);
        let far = Instant::now() + Duration::from_secs(30);

        let got = scoped_scan(
            dir.path(),
            &["src/core.ts", "src/task.ts"],
            &["computeTotal", "execute"],
            far,
            4,
        )
        .expect("git grep runs in a git checkout");

        let read = files_of(&got.nodes);
        assert!(read.contains("src/cart.ts") && read.contains("src/page.ts"), "rare chain read: {read:?}");
        assert!(!read.iter().any(|f| f.starts_with("src/use")), "the common name is not half-read: {read:?}");
        assert!(got.coverage.uncovered.contains("execute"), "{:?}", got.coverage);
        assert!(!got.coverage.uncovered.contains("computeTotal"), "{:?}", got.coverage);
        assert!(!got.coverage.deep_partial, "only a seed's own name went unread: {:?}", got.coverage);

        // The seed that changed the rare name keeps a definite answer; the one
        // that changed the common name is a floor and never a leaf.
        assert!(!got.coverage.cuts(&["computeTotal".to_string()], true));
        assert!(!got.coverage.misses_any(&["computeTotal".to_string()]));
        assert!(got.coverage.misses_any(&["execute".to_string()]));
        assert!(got.coverage.cuts(&["execute".to_string()], false));
    }

    #[test]
    fn cut_caller_rings_make_counts_a_floor_but_keep_a_true_leaf() {
        let coverage = Coverage { uncovered: HashSet::new(), deep_partial: true };
        let syms = ["computeTotal".to_string()];
        assert!(coverage.cuts(&syms, true), "callers found, outer rings unread: a floor");
        assert!(!coverage.cuts(&syms, false), "its own mentions were all read: still a leaf");
        assert!(!coverage.misses_any(&syms));
    }

    #[test]
    fn a_mention_is_the_whole_word_in_a_text_file() {
        let dir = committed_repo(&[
            ("src/a.ts", "obj.computeTotal(1); computeTotalX(); x_computeTotal;\n"),
            ("src/b.ts", "computeTotalX(); xcomputeTotal(); $computeTotal;\n"),
            ("src/c.ts", "const s = `${computeTotal(2)}`;\n"),
            ("src/d.ts", "computeTotal\0 a binary blob\n"),
            ("src/é.ts", "const ñame = computeTotal;\n"),
        ]);
        let files: Vec<String> =
            ["src/a.ts", "src/b.ts", "src/c.ts", "src/d.ts", "src/é.ts"].map(String::from).to_vec();
        let far = Instant::now() + Duration::from_secs(30);
        let names = vec!["computeTotal".to_string(), "ñame".to_string(), "nowhere".to_string()];

        let m = find_mentions(dir.path(), &files, &names, far);
        assert!(m.complete);
        assert_eq!(
            m.by_name.get("computeTotal"),
            Some(&vec!["src/a.ts".to_string(), "src/c.ts".to_string(), "src/é.ts".to_string()]),
            "a dotted call and a template call count; a longer word, a $-name and a binary file don't",
        );
        assert_eq!(m.by_name.get("ñame"), Some(&vec!["src/é.ts".to_string()]), "Unicode names match whole");
        assert!(!m.by_name.contains_key("nowhere"));

        let gone = Instant::now() - Duration::from_millis(1);
        assert!(!find_mentions(dir.path(), &files, &names, gone).complete, "a cut search says so");
    }

    #[test]
    fn tracked_sources_lists_committed_code_and_drops_vendored_and_other_files() {
        let dir = committed_repo(&[
            ("src/a.ts", "export const a = 1;\n"),
            ("lib/b.rs", "fn b() {}\n"),
            ("node_modules/pkg/index.js", "module.exports = 1;\n"),
            ("README.md", "# readme\n"),
        ]);
        std::fs::write(dir.path().join("src/untracked.ts"), "export const u = 1;\n").unwrap();
        let far = Instant::now() + Duration::from_secs(30);
        let mut got = tracked_sources(dir.path(), far).expect("a git checkout lists");
        got.sort();
        assert_eq!(got, vec!["lib/b.rs".to_string(), "src/a.ts".to_string()]);

        let plain = tempfile::tempdir().unwrap();
        assert!(tracked_sources(plain.path(), far).is_none(), "not a checkout: fall back");
    }

    fn sh(script: &str) -> std::process::Command {
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c").arg(script);
        cmd
    }

    #[test]
    fn a_search_that_finishes_returns_all_of_its_output() {
        let far = Instant::now() + Duration::from_secs(30);
        for _ in 0..20 {
            // Repeated: the reader reaching EOF before the child is reaped
            // must not be mistaken for a cut.
            match run_with_deadline(sh("printf 'a\\0b\\n'"), far, 1024) {
                Some(Run::Done { status, stdout }) => {
                    assert_eq!(status, 0);
                    assert_eq!(stdout, b"a\0b\n");
                }
                _ => panic!("a finished command is Done"),
            }
        }
        match run_with_deadline(sh("exit 1"), far, 1024) {
            Some(Run::Done { status, .. }) => assert_eq!(status, 1, "grep's no-match code survives"),
            _ => panic!("a finished command is Done"),
        }
    }

    #[test]
    fn a_runaway_search_is_stopped_at_the_output_cap_and_at_the_deadline() {
        let started = Instant::now();
        let far = started + Duration::from_secs(30);
        assert!(
            matches!(run_with_deadline(sh("yes"), far, 4096), Some(Run::Cut)),
            "endless output stops at the cap",
        );
        assert!(started.elapsed() < Duration::from_secs(10), "the cap, not the deadline, stopped it");

        let soon = Instant::now() + Duration::from_millis(100);
        let t = Instant::now();
        assert!(matches!(run_with_deadline(sh("sleep 20"), soon, 4096), Some(Run::Cut)));
        assert!(t.elapsed() < Duration::from_secs(5), "killed at the deadline, not left to finish");
    }
}

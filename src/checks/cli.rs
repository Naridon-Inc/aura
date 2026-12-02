//! `aura checks …`: see what the checks are doing, run them by hand, and
//! switch them on or off for a repository.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use clap::{Subcommand, ValueEnum};
use serde_json::json;

use super::exec::Budget;
use super::hook::{committed, repo_root};
use super::runner;
use super::select::{self, Symbol};
use super::store::{self, Store};
use super::syntax::Lang;
use super::{reach, say};

/// Callers checked by hand may take longer than inside a hook.
const RUN_STRUCTURAL_TIME: Duration = Duration::from_secs(3);
const RUN_STRUCTURAL_FILES: usize = 5000;

#[derive(Subcommand, Debug)]
pub enum ChecksCommand {
    /// What the checks are set to here, and what they are doing.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Check edits now: the callers they left behind and, unless
    /// `--no-tests`, the tests that cover them. Runs the tests even when
    /// the automatic ones are off. Without files, every changed file.
    Run {
        files: Vec<PathBuf>,
        #[arg(long)]
        no_tests: bool,
        #[arg(long)]
        json: bool,
    },
    /// Turn a check on for this repository.
    Enable {
        #[arg(value_enum)]
        what: Which,
    },
    /// Turn a check off for this repository.
    Disable {
        #[arg(value_enum)]
        what: Which,
    },
    /// Claude Code's PostToolUse hook (JSON on stdin).
    #[command(hide = true)]
    Hook,
    /// Run a repository's queued checks, then exit.
    #[command(hide = true)]
    Drain {
        #[arg(long)]
        repo: PathBuf,
    },
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Which {
    /// Callers an edit left behind (on by default).
    Structural,
    /// The tests covering an edit, in the background (off by default).
    Tests,
    /// Both.
    All,
}

pub fn run(sub: &ChecksCommand) -> Result<(), Box<dyn std::error::Error>> {
    match sub {
        ChecksCommand::Hook => super::hook::run(),
        ChecksCommand::Drain { repo } => Ok(runner::drain(repo)?),
        ChecksCommand::Status { json } => status(&here()?, *json),
        ChecksCommand::Run { files, no_tests, json } => check_now(&here()?, files, !no_tests, *json),
        ChecksCommand::Enable { what } => switch(&here()?, *what, true),
        ChecksCommand::Disable { what } => switch(&here()?, *what, false),
    }
}

fn here() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let cwd = std::env::current_dir()?;
    repo_root(&cwd).ok_or_else(|| "not inside a git repository".into())
}

fn on_off(b: bool) -> &'static str {
    if b { "on" } else { "off" }
}

fn switch(root: &Path, what: Which, on: bool) -> Result<(), Box<dyn std::error::Error>> {
    let mut settings = crate::repo_settings::load(root);
    if matches!(what, Which::Structural | Which::All) {
        settings.checks.structural = on;
    }
    if matches!(what, Which::Tests | Which::All) {
        settings.checks.tests = on;
    }
    crate::repo_settings::save(root, &settings)?;
    let c = &settings.checks;
    println!("Callers check after each edit: {}", on_off(c.structural));
    println!("Tests after each edit: {}", on_off(c.tests));
    println!("(saved in {})", root.join(".aura/settings.toml").display());
    Ok(())
}

fn status(root: &Path, as_json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let c = crate::repo_settings::load(root).checks;
    let store = Store::for_repo(root);
    let plan = store.as_ref().map(|s| s.peek()).unwrap_or_default();
    let running = store.as_ref().and_then(|s| s.running());
    let last = store.as_ref().and_then(|s| s.last());
    let waiting = store.as_ref().map(|s| s.waiting()).unwrap_or(0);
    let now = store::now_ms();
    if as_json {
        let out = json!({
            "repo": root,
            "structural": c.structural,
            "tests": c.tests,
            "timeout_secs": c.timeout_secs,
            "max_mb": c.max_mb,
            "store": store.as_ref().map(|s| &s.dir),
            "queued_edits": plan.edits.len(),
            "running": running,
            "last": last,
            "waiting_sessions": waiting,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    println!("Checks for {}", root.display());
    println!("  After each edit: callers check {}, tests {}", on_off(c.structural), on_off(c.tests));
    println!("  Limits per test run: {} s, {} MB", c.timeout_secs, c.max_mb);
    let files: BTreeSet<&str> = plan.edits.iter().map(|e| e.rel.as_str()).collect();
    if files.is_empty() {
        println!("  Queued: nothing");
    } else {
        println!("  Queued: {} edit(s) to {}", plan.edits.len(), files.into_iter().collect::<Vec<_>>().join(", "));
    }
    match &running {
        Some(r) => println!(
            "  Running: {} for {} ({} test(s), {} so far)",
            r.runner,
            r.covers.join(", "),
            r.tests,
            ago(now.saturating_sub(r.started_ms))
        ),
        None => println!("  Running: nothing"),
    }
    match &last {
        Some(l) => {
            let mut line = format!(
                "  Last run: {} ago, {} test(s): {} passed, {} failed, took {:.1} s, peak {} MB",
                ago(now.saturating_sub(l.finished_ms)),
                l.tests,
                l.passed,
                l.failed,
                l.duration_ms as f64 / 1000.0,
                l.peak_mb
            );
            if l.superseded > 0 {
                line.push_str(&format!(", restarted {} time(s) by newer edits", l.superseded));
            }
            println!("{line}");
        }
        None => println!("  Last run: none yet"),
    }
    if waiting > 0 {
        println!("  Waiting for the agent's next tool call: {waiting} session(s)");
    }
    if let Some(s) = &store {
        println!("  State: {}", s.dir.display());
    }
    if !c.tests {
        println!("  Turn the tests on with `aura checks enable tests`.");
    }
    Ok(())
}

fn ago(ms: u64) -> String {
    match ms / 1000 {
        s if s < 60 => format!("{s} s"),
        s if s < 3600 => format!("{} min", s / 60),
        s => format!("{} h", s / 3600),
    }
}

fn check_now(root: &Path, given: &[PathBuf], with_tests: bool, as_json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let cwd = std::env::current_dir()?;
    let rels: Vec<String> = if given.is_empty() {
        changed_files(root)
    } else {
        given.iter().filter_map(|f| relative(root, &cwd.join(f))).collect()
    };
    let rels: Vec<String> = rels.into_iter().filter(|r| Lang::of(r).is_some()).collect();
    let mut said = Vec::new();
    let mut symbols: Vec<Symbol> = Vec::new();
    let mut edited = BTreeSet::new();
    for rel in &rels {
        let lang = Lang::of(rel).expect("filtered above");
        let before = committed(root, rel).unwrap_or_default();
        let after = std::fs::read_to_string(root.join(rel)).unwrap_or_default();
        if before == after {
            continue;
        }
        edited.insert(rel.clone());
        let report = reach::check(root, rel, lang, &before, &after, Instant::now() + RUN_STRUCTURAL_TIME, RUN_STRUCTURAL_FILES);
        if let Some(text) = say::structural(&report, rel, lang) {
            said.push(text);
        }
        symbols.extend(select::symbols_of_edit(rel, lang, &before, &after));
    }
    let tests = if with_tests && !symbols.is_empty() {
        let c = crate::repo_settings::load(root).checks;
        let budget = Budget { timeout: Duration::from_secs(c.timeout_secs), max_mb: c.max_mb };
        runner::check_symbols(root, &symbols, &edited, &store::kept_env(), budget, None, &|| false)
    } else {
        None
    };
    if as_json {
        let out = json!({
            "files": edited,
            "structural": said,
            "tests": tests.as_ref().map(|f| json!({
                "text": f.told.text,
                "tests": f.tests,
                "passed": f.told.passed,
                "failed": f.told.failed,
                "peak_mb": f.peak_mb,
                "took_ms": f.took.as_millis() as u64,
            })),
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    if edited.is_empty() {
        println!("No changed files Aura can check (Rust, TypeScript, JavaScript or Python).");
        return Ok(());
    }
    for text in &said {
        println!("{text}\n");
    }
    match &tests {
        Some(f) if !f.told.text.is_empty() => println!("{}", f.told.text),
        _ if said.is_empty() => {
            let files: Vec<&str> = edited.iter().map(String::as_str).collect();
            println!("Nothing Aura can see is broken by the changes to {}.", files.join(", "));
        }
        _ => {}
    }
    Ok(())
}

/// Files changed since the last commit, and new ones git doesn't ignore.
fn changed_files(root: &Path) -> Vec<String> {
    let git = |args: &[&str]| -> Vec<String> {
        let out = Command::new("git").arg("-C").arg(root).args(args).stderr(Stdio::null()).output();
        let Ok(out) = out else { return Vec::new() };
        out.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect()
    };
    let mut files: BTreeSet<String> = git(&["diff", "--name-only", "-z", "HEAD"]).into_iter().collect();
    files.extend(git(&["ls-files", "--others", "--exclude-standard", "-z"]));
    files.into_iter().collect()
}

fn relative(root: &Path, path: &Path) -> Option<String> {
    let root = root.canonicalize().ok()?;
    let path = path.canonicalize().ok()?;
    Some(path.strip_prefix(root).ok()?.to_string_lossy().into_owned())
}

//! The background run: take the edits that queued, pick the tests that cover
//! them, run those with the repo's own runner, and leave what they found for
//! the sessions that made the edits.
//!
//! One drainer per repository at a time (`drain.lock`). Edits that arrive
//! while it waits to start are folded into the same run, so a newer edit
//! replaces a queued run rather than adding one. Edits that touch the files a
//! running run tests end that run and start it again on the new code. Builds
//! take a machine-wide turn, and give way to a build the person (or their
//! agent) starts in the same repository.

use std::collections::{BTreeSet, HashSet};
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use super::commands::{self, Runner};
use super::exec::{self, Budget, Ended};
use super::ident;
use super::results;
use super::select::{self, Symbol, TestId};
use super::store::{self, Delivery, Edit, Last, Running, Store};
use super::tell::{self, Group, GroupResult, Told};

/// The longest a drainer keeps going; edits after that start a new one.
const LIFETIME: Duration = Duration::from_secs(15 * 60);
/// How long edits must stop arriving before a run starts.
const DEBOUNCE: Duration = Duration::from_millis(1200);
/// A stream of edits doesn't hold a run off longer than this.
const MAX_SETTLE: Duration = Duration::from_secs(6);
/// Finding the tests: a word search and a parse of the files it turns up.
const SELECT_TIME: Duration = Duration::from_secs(10);
const SELECT_FILES: usize = 2000;
/// How long a build waits for someone else's build in the same repository.
const FOREIGN_WAIT: Duration = Duration::from_secs(120);
const DEBOUNCE_ENV: &str = "AURA_CHECKS_DEBOUNCE_MS";
/// A run's record outlives its time limit by at most this much while the
/// run is honestly still ending; anything older is left over and only cleared.
const ORPHAN_MARGIN: Duration = Duration::from_secs(60);

/// How one batch ended.
#[derive(Debug, PartialEq, Eq)]
enum Batch {
    Done,
    /// The files it tested changed again, or a build of theirs started.
    Again,
}

/// Drain this repository's queue, then return. Returns at once when another
/// process is already doing it.
pub fn drain(root: &Path) -> io::Result<()> {
    let Some(store) = Store::for_repo(root) else { return Ok(()) };
    let began = Instant::now();
    loop {
        let Some(lock) = store.try_drain_lock()? else { return Ok(()) };
        end_orphan(&store);
        let mut carried: Vec<Edit> = Vec::new();
        let mut superseded = 0u32;
        while began.elapsed() < LIFETIME {
            settle(&store);
            let plan = store.take()?;
            let mut edits = std::mem::take(&mut carried);
            edits.extend(plan.edits);
            if edits.is_empty() {
                break;
            }
            let env = if plan.env.is_empty() { store::kept_env() } else { plan.env };
            match batch(root, &store, &edits, &env, plan.generation, superseded) {
                Batch::Done => superseded = 0,
                Batch::Again => {
                    carried = edits;
                    superseded += 1;
                }
            }
        }
        for edit in carried {
            store.queue(edit, store::kept_env())?;
        }
        drop(lock);
        // An edit queued after the last look, by a hook that saw this drainer
        // still holding the lock, would otherwise wait for the next edit.
        if began.elapsed() >= LIFETIME || store.peek().edits.is_empty() {
            return Ok(());
        }
    }
}

/// Wait until edits have stopped arriving for a moment.
fn settle(store: &Store) {
    let quiet = debounce(&store.peek().env);
    let until = Instant::now() + MAX_SETTLE;
    while Instant::now() < until {
        let latest = store.peek().edits.iter().map(|e| e.at_ms).max().unwrap_or(0);
        let since = Duration::from_millis(store::now_ms().saturating_sub(latest));
        if since >= quiet {
            return;
        }
        std::thread::sleep((quiet - since).max(Duration::from_millis(20)).min(until - Instant::now()));
    }
}

fn debounce(env: &[(String, String)]) -> Duration {
    let from_plan = env.iter().find(|(k, _)| k == DEBOUNCE_ENV).map(|(_, v)| v.clone());
    from_plan
        .or_else(|| std::env::var(DEBOUNCE_ENV).ok())
        .and_then(|v| v.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(DEBOUNCE)
}

fn batch(root: &Path, store: &Store, edits: &[Edit], env: &[(String, String)], generation: u64, superseded: u32) -> Batch {
    let settings = crate::repo_settings::load(root).checks;
    if !settings.tests {
        return Batch::Done;
    }
    let symbols: BTreeSet<Symbol> = edits.iter().flat_map(|e| e.symbols.iter().cloned()).collect();
    let sessions: BTreeSet<String> = edits.iter().map(|e| e.session.clone()).filter(|s| !s.is_empty()).collect();
    let files: BTreeSet<String> = edits.iter().map(|e| e.rel.clone()).collect();
    let budget = Budget { timeout: Duration::from_secs(settings.timeout_secs), max_mb: settings.max_mb };
    let watched = files.clone();
    let changed_again = || {
        let plan = store.peek();
        plan.generation > generation && plan.edits.iter().any(|e| watched.contains(&e.rel))
    };
    let symbols: Vec<Symbol> = symbols.into_iter().collect();
    let Some(found) = check_symbols(root, &symbols, &files, env, budget, Some(store), &changed_again) else {
        return Batch::Again;
    };
    if !found.told.text.is_empty() && !sessions.is_empty() {
        let covers = symbols.iter().map(select::display).collect();
        let _ = store.deliver(&sessions, &Delivery { at_ms: store::now_ms(), covers, text: found.told.text.clone() });
    }
    store.set_last(&Last {
        finished_ms: store::now_ms(),
        duration_ms: found.took.as_millis() as u64,
        peak_mb: found.peak_mb,
        edits: edits.len(),
        tests: found.tests,
        passed: found.told.passed,
        failed: found.told.failed,
        superseded,
        text: found.told.text,
    });
    Batch::Done
}

/// What running the checks for some symbols found.
pub struct Found {
    pub told: Told,
    pub tests: usize,
    pub peak_mb: u64,
    pub took: Duration,
}

/// Pick and run the tests covering `symbols`. `None` when `cancel` called it
/// off, or a build of someone else's started in the repository.
pub fn check_symbols(
    root: &Path,
    symbols: &[Symbol],
    files: &BTreeSet<String>,
    env: &[(String, String)],
    budget: Budget,
    store: Option<&Store>,
    cancel: &dyn Fn() -> bool,
) -> Option<Found> {
    let began = Instant::now();
    let sel = select::select(root, symbols, Instant::now() + SELECT_TIME, SELECT_FILES);
    let ids: BTreeSet<TestId> = sel.tests.keys().cloned().collect();
    let (specs, lost) = commands::specs(root, &ids);
    let mut groups = Vec::new();
    let mut peak_mb = 0;
    for spec in specs {
        let runner = spec.runner.label();
        let _turn = if spec.runner.heavy() {
            if !wait_for_foreign(root, Instant::now() + FOREIGN_WAIT, cancel)? {
                groups.push(Group { tests: spec.tests, result: GroupResult::Stopped { runner, why: "another build in this repository was still running".into() } });
                continue;
            }
            match store::heavy_turn(Instant::now() + budget.timeout) {
                Ok(Some(turn)) => Some(turn),
                _ => {
                    groups.push(Group { tests: spec.tests, result: GroupResult::Stopped { runner, why: "another check build was still running".into() } });
                    continue;
                }
            }
        } else {
            None
        };
        let mut running = Running {
            drainer: ident::me(),
            leader: None,
            started_ms: store::now_ms(),
            timeout_ms: budget.timeout.as_millis() as u64,
            runner: runner.into(),
            covers: symbols.iter().map(select::display).collect(),
            tests: spec.tests.len(),
        };
        if let Some(s) = store {
            s.set_running(Some(&running));
        }
        let group = std::cell::Cell::new(0);
        let mut asked = 0u32;
        let ran = exec::run(
            &spec,
            env,
            budget,
            &mut |g| {
                group.set(g);
                // Looked up while it can't have been reaped, so this is the
                // run's own leader and not a process that took its pid later.
                running.leader = ident::of(g);
                if let Some(s) = store {
                    s.set_running(Some(&running));
                }
            },
            &mut || {
                asked += 1;
                // Every second, a build: has someone else started one here?
                cancel() || (spec.runner == Runner::Cargo && asked % 4 == 0 && foreign_build(root, group.get() as u32))
            },
        );
        if let Some(s) = store {
            s.set_running(None);
        }
        peak_mb = peak_mb.max(ran.peak_mb);
        let result = match ran.ended {
            Ended::Finished { output, .. } => GroupResult::Ran { runner, parsed: results::parse(spec.runner, &output, &spec.tests) },
            Ended::Stopped(stop) => GroupResult::Stopped { runner, why: stop.plain() },
            Ended::Cancelled => return None,
        };
        groups.push(Group { tests: spec.tests, result });
    }
    for u in lost {
        groups.push(Group { tests: u.tests, result: GroupResult::Unrunnable { why: u.reason } });
    }
    let told = tell::tell(files, &sel, &groups, began.elapsed());
    Some(Found { told, tests: ids.len(), peak_mb, took: began.elapsed() })
}

/// Wait until no build of someone else's runs in `root`. `None` when
/// cancelled, `Some(false)` when it was still running at `deadline`.
fn wait_for_foreign(root: &Path, deadline: Instant, cancel: &dyn Fn() -> bool) -> Option<bool> {
    loop {
        if cancel() {
            return None;
        }
        if !foreign_build(root, 0) {
            return Some(true);
        }
        if Instant::now() >= deadline {
            return Some(false);
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// A `cargo` working inside `root` that isn't one of this run's own.
fn foreign_build(root: &Path, own: u32) -> bool {
    let mut sys = sysinfo::System::new();
    sys.refresh_processes_specifics(sysinfo::ProcessesToUpdate::All, true, sysinfo::ProcessRefreshKind::nothing());
    let mine: HashSet<u32> = if own > 0 { exec::descendants(&sys, own) } else { HashSet::new() };
    let me = std::process::id();
    let cargos: Vec<sysinfo::Pid> = sys
        .processes()
        .iter()
        .filter(|(pid, p)| p.name() == "cargo" && !mine.contains(&pid.as_u32()) && pid.as_u32() != me)
        .map(|(pid, _)| *pid)
        .collect();
    if cargos.is_empty() {
        return false;
    }
    sys.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::Some(&cargos),
        false,
        sysinfo::ProcessRefreshKind::nothing().with_cwd(sysinfo::UpdateKind::Always),
    );
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    cargos.iter().filter_map(|pid| sys.process(*pid)).filter_map(|p| p.cwd()).any(|cwd| cwd.starts_with(&root))
}

/// After the drainer for `root` was killed: end the tests it had started.
pub fn end_left_behind(root: &Path) {
    if let Some(store) = Store::for_repo(root) {
        end_orphan(&store);
    }
}

/// A run left behind by a drainer that died: end what it started.
///
/// Only a process group whose leader is still the very process the record
/// names is signalled: pids are reused, and the pid of a run that ended on
/// its own may by now lead someone's terminal. A record that can't be
/// checked, or is older than its run could have lasted, is only cleared.
fn end_orphan(store: &Store) {
    let Some(r) = store.running() else {
        // Gone, or written by an older build in another shape: nothing in it is trusted.
        store.set_running(None);
        return;
    };
    let mine = r.drainer.is_some_and(|d| d.pid == std::process::id() as i32);
    if !mine && r.drainer.is_some_and(|d| ident::alive(&d)) {
        // Its drainer is still at it.
        return;
    }
    let age = Duration::from_millis(store::now_ms().saturating_sub(r.started_ms));
    let fresh = age <= Duration::from_millis(r.timeout_ms) + ORPHAN_MARGIN;
    if let Some(leader) = r.leader.filter(|l| fresh && r.drainer.is_some() && ident::leads_group(l)) {
        exec::end_group(leader.pid);
    }
    store.set_running(None);
}

#[cfg(test)]
#[path = "runner_tests.rs"]
mod tests;

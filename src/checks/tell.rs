//! Saying what a check run found, in plain words.
//!
//! Results are grouped by what they cover: "2 of 3 checks for `login`
//! failed: …", "3 checks for `login` passed", "No checks cover `logout`". A
//! pass is reported as what it is, evidence about the cases those tests try,
//! and anything that kept a test from running is said rather than dropped.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use super::results::{Parsed, Verdict};
use super::select::{Selection, TestId};

/// Failures named before "and N more".
const MAX_NAMED: usize = 5;

/// How one command's worth of tests went.
pub enum GroupResult {
    Ran { runner: &'static str, parsed: Parsed },
    /// Started but cut short (time, memory) or couldn't start.
    Stopped { runner: &'static str, why: String },
    /// No command could be made for them.
    Unrunnable { why: String },
}

pub struct Group {
    pub tests: Vec<TestId>,
    pub result: GroupResult,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Told {
    pub text: String,
    pub passed: usize,
    pub failed: usize,
}

#[derive(Default)]
struct Tally {
    failed: Vec<(String, Option<String>)>,
    passed: usize,
    skipped: usize,
    unreported: Vec<String>,
    not_run: BTreeSet<String>,
}

pub fn tell(files: &BTreeSet<String>, sel: &Selection, groups: &[Group], took: Duration) -> Told {
    let mut tallies: BTreeMap<String, Tally> = BTreeMap::new();
    let mut runners: BTreeSet<&str> = BTreeSet::new();
    let mut told = Told::default();
    for g in groups {
        for t in &g.tests {
            let key = covers_key(sel.tests.get(t));
            let tally = tallies.entry(key).or_default();
            match &g.result {
                GroupResult::Ran { runner, parsed } => {
                    runners.insert(runner);
                    match parsed.outcomes.get(t) {
                        Some(o) => match o.verdict {
                            Verdict::Passed => {
                                tally.passed += 1;
                                told.passed += 1;
                            }
                            Verdict::Failed => {
                                tally.failed.push((t.name.clone(), o.detail.clone()));
                                told.failed += 1;
                            }
                            Verdict::Skipped => tally.skipped += 1,
                        },
                        None => match &parsed.build_error {
                            Some(e) => {
                                tally.not_run.insert(format!("didn't run: the code doesn't build: {e}"));
                            }
                            None => tally.unreported.push(t.name.clone()),
                        },
                    }
                }
                GroupResult::Stopped { runner, why } => {
                    runners.insert(runner);
                    tally.not_run.insert(format!("didn't finish: {why}"));
                }
                GroupResult::Unrunnable { why } => {
                    tally.not_run.insert(format!("couldn't run: {why}"));
                }
            }
        }
    }

    let mut lines = Vec::new();
    for (key, t) in &tallies {
        for why in &t.not_run {
            lines.push(format!("- The checks for {key} {why}."));
        }
        let ran = t.failed.len() + t.passed;
        if !t.failed.is_empty() {
            let mut named: Vec<String> = t
                .failed
                .iter()
                .take(MAX_NAMED)
                .map(|(name, detail)| match detail.as_deref().filter(|d| !d.is_empty()) {
                    Some(d) => format!("{name} ({d})"),
                    None => name.clone(),
                })
                .collect();
            if t.failed.len() > MAX_NAMED {
                named.push(format!("and {} more", t.failed.len() - MAX_NAMED));
            }
            let count = if t.passed == 0 { checks(t.failed.len()) } else { format!("{} of {}", t.failed.len(), checks(ran)) };
            lines.push(format!("- {count} for {key} failed: {}", named.join(", ")));
        } else if t.passed > 0 {
            lines.push(format!("- {} for {key} passed", checks(t.passed)));
        }
        if t.skipped > 0 {
            lines.push(format!("- {} for {key} {} skipped", checks(t.skipped), if t.skipped == 1 { "was" } else { "were" }));
        }
        if !t.unreported.is_empty() {
            lines.push(format!(
                "- {} for {key} {} picked but the runner didn't report on {}: {}",
                checks(t.unreported.len()),
                if t.unreported.len() == 1 { "was" } else { "were" },
                if t.unreported.len() == 1 { "it" } else { "them" },
                t.unreported.join(", ")
            ));
        }
    }
    if !sel.uncovered.is_empty() {
        let names: Vec<String> = sel.uncovered.iter().map(|n| format!("`{n}`")).collect();
        lines.push(format!("- No checks cover {}.", join_or(&names)));
    }
    if lines.is_empty() {
        return told;
    }

    let edited = files.iter().cloned().collect::<Vec<_>>().join(", ");
    let mut text = if runners.is_empty() {
        format!("Aura looked for checks covering your edit to {edited}:\n")
    } else {
        let runners: Vec<&str> = runners.into_iter().collect();
        format!("Aura ran the checks for your edit to {edited} ({}, {}):\n", runners.join(" and "), seconds(took))
    };
    text.push_str(&lines.join("\n"));
    if sel.truncated {
        text.push_str("\n(Aura stopped looking for checks early, so some that cover this edit may not have run.)");
    }
    if told.passed > 0 {
        text.push_str("\n(A pass is evidence, not proof: these checks only see the cases they try.)");
    }
    told.text = text;
    told
}

/// "`login`", "`login` and `logout`".
fn covers_key(covers: Option<&BTreeSet<String>>) -> String {
    let names: Vec<String> = covers.into_iter().flatten().map(|c| format!("`{c}`")).collect();
    if names.is_empty() {
        return "this edit".into();
    }
    join_and(&names)
}

fn join_and(names: &[String]) -> String {
    join_with(names, "and")
}

fn join_or(names: &[String]) -> String {
    join_with(names, "or")
}

fn join_with(names: &[String], word: &str) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} {word} {last}", rest.join(", ")),
    }
}

fn checks(n: usize) -> String {
    if n == 1 { "1 check".into() } else { format!("{n} checks") }
}

fn seconds(d: Duration) -> String {
    let s = d.as_secs_f64();
    if s < 10.0 { format!("{s:.1} s") } else { format!("{} s", s.round() as u64) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checks::results::Outcome;

    fn id(name: &str) -> TestId {
        TestId { rel: "src/auth.rs".into(), name: name.into(), container: None }
    }

    fn sel(tests: &[(&str, &[&str])], uncovered: &[&str]) -> Selection {
        Selection {
            tests: tests.iter().map(|(t, c)| (id(t), c.iter().map(|s| s.to_string()).collect())).collect(),
            uncovered: uncovered.iter().map(|s| s.to_string()).collect(),
            truncated: false,
        }
    }

    fn ran(outcomes: &[(&str, Verdict, Option<&str>)]) -> GroupResult {
        let mut parsed = Parsed::default();
        for (t, v, d) in outcomes {
            parsed.outcomes.insert(id(t), Outcome { verdict: *v, detail: d.map(String::from) });
        }
        GroupResult::Ran { runner: "cargo test", parsed }
    }

    fn files() -> BTreeSet<String> {
        ["src/auth.rs".to_string()].into()
    }

    #[test]
    fn failures_are_named_with_what_went_wrong() {
        let s = sel(&[("login_ok", &["login"]), ("login_bad", &["login"]), ("handles", &["login"])], &["logout"]);
        let groups = [Group {
            tests: vec![id("login_ok"), id("login_bad"), id("handles")],
            result: ran(&[
                ("login_ok", Verdict::Passed, None),
                ("login_bad", Verdict::Failed, Some("left: 403, right: 401")),
                ("handles", Verdict::Failed, Some("expected 200, got 401")),
            ]),
        }];
        let told = tell(&files(), &s, &groups, Duration::from_millis(4200));
        assert_eq!((told.passed, told.failed), (1, 2));
        assert_eq!(
            told.text,
            "Aura ran the checks for your edit to src/auth.rs (cargo test, 4.2 s):\n\
             - 2 of 3 checks for `login` failed: login_bad (left: 403, right: 401), handles (expected 200, got 401)\n\
             - No checks cover `logout`.\n\
             (A pass is evidence, not proof: these checks only see the cases they try.)"
        );
    }

    #[test]
    fn all_passing_is_one_line() {
        let s = sel(&[("a", &["login"]), ("b", &["login"]), ("c", &["login", "logout"])], &[]);
        let groups = [Group {
            tests: vec![id("a"), id("b"), id("c")],
            result: ran(&[("a", Verdict::Passed, None), ("b", Verdict::Passed, None), ("c", Verdict::Passed, None)]),
        }];
        let text = tell(&files(), &s, &groups, Duration::from_secs(12)).text;
        assert!(text.contains("- 2 checks for `login` passed\n- 1 check for `login` and `logout` passed"), "{text}");
        assert!(text.contains("(cargo test, 12 s)"), "{text}");
    }

    #[test]
    fn what_kept_tests_from_running_is_said() {
        let s = sel(&[("a", &["login"]), ("b", &["send"])], &[]);
        let mut broken = Parsed::default();
        broken.build_error = Some("error[E0061]: this function takes 3 arguments (src/api.rs:4:11)".into());
        let groups = [
            Group { tests: vec![id("a")], result: GroupResult::Ran { runner: "cargo test", parsed: broken } },
            Group {
                tests: vec![id("b")],
                result: GroupResult::Stopped { runner: "pytest", why: "Aura stopped them after 120 seconds so they wouldn't slow your computer down".into() },
            },
        ];
        let told = tell(&files(), &s, &groups, Duration::from_secs(1));
        assert_eq!((told.passed, told.failed), (0, 0));
        assert!(told.text.contains("- The checks for `login` didn't run: the code doesn't build: error[E0061]"), "{}", told.text);
        assert!(told.text.contains("- The checks for `send` didn't finish: Aura stopped them after 120 seconds"), "{}", told.text);
        assert!(!told.text.contains("evidence"), "nothing passed, so nothing to qualify");
    }

    #[test]
    fn nothing_covering_an_edit_is_said_and_nothing_at_all_is_silent() {
        let told = tell(&files(), &sel(&[], &["login", "logout", "send"]), &[], Duration::ZERO);
        assert_eq!(told.text, "Aura looked for checks covering your edit to src/auth.rs:\n- No checks cover `login`, `logout` or `send`.");
        assert_eq!(tell(&files(), &sel(&[], &[]), &[], Duration::ZERO), Told::default());
    }
}

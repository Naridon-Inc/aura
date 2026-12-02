//! Reading what each test runner printed.
//!
//! Every runner has a plain line per test (libtest's `test x ... ok`,
//! pytest's `-rA` summary, bun's `(pass)`/`(fail)`) or a JSON report
//! (vitest, jest). Each result is matched back to the test that was asked
//! for; tests a filter caught by accident are left out.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::commands::{node_id, Runner};
use super::select::TestId;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verdict {
    Passed,
    Failed,
    Skipped,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    pub verdict: Verdict,
    /// For a failure, the assertion or panic message, shortened.
    pub detail: Option<String>,
}

/// What a run told about the tests it was asked to run.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    pub outcomes: BTreeMap<TestId, Outcome>,
    /// The code didn't build (or the runner couldn't start); its first error.
    pub build_error: Option<String>,
}

const MAX_DETAIL: usize = 160;

pub fn parse(runner: Runner, out: &str, tests: &[TestId]) -> Parsed {
    let out = strip_ansi(out);
    match runner {
        Runner::Cargo => libtest(&out, tests),
        Runner::Pytest => pytest(&out, tests),
        Runner::Bun => bun(&out, tests),
        Runner::Vitest | Runner::Jest => jest_json(&out, tests),
    }
}

fn libtest(out: &str, tests: &[TestId]) -> Parsed {
    let mut p = Parsed::default();
    let mut details: BTreeMap<String, String> = BTreeMap::new();
    let mut block: Option<(String, Vec<&str>)> = None;
    for line in out.lines() {
        if let Some(rest) = line.strip_prefix("---- ") {
            if let Some((name, _)) = rest.split_once(" stdout ----") {
                if let Some((n, lines)) = block.take() {
                    details.insert(n, panic_detail(&lines));
                }
                block = Some((last_segment(name).to_string(), Vec::new()));
                continue;
            }
        }
        if line == "failures:" || line.starts_with("test result:") {
            if let Some((n, lines)) = block.take() {
                details.insert(n, panic_detail(&lines));
            }
        }
        if let Some((_, lines)) = block.as_mut() {
            lines.push(line);
        }
    }
    for line in out.lines() {
        let Some(rest) = line.strip_prefix("test ") else { continue };
        let Some((name, status)) = rest.rsplit_once(" ... ") else { continue };
        let short = last_segment(name);
        let verdict = match status.trim() {
            "ok" => Verdict::Passed,
            "FAILED" => Verdict::Failed,
            s if s.starts_with("ignored") => Verdict::Skipped,
            _ => continue,
        };
        for t in tests.iter().filter(|t| t.name == short) {
            let detail = (verdict == Verdict::Failed).then(|| details.get(short).cloned()).flatten();
            p.outcomes.insert(t.clone(), Outcome { verdict, detail });
        }
    }
    if p.outcomes.is_empty() {
        p.build_error = build_error(out);
    }
    p
}

fn last_segment(path: &str) -> &str {
    path.rsplit("::").next().unwrap_or(path).trim()
}

/// The message of a panic: the assertion's left/right, or its first line.
fn panic_detail(lines: &[&str]) -> String {
    let left = lines.iter().find_map(|l| l.trim_start().strip_prefix("left:")).map(str::trim);
    let right = lines.iter().find_map(|l| l.trim_start().strip_prefix("right:")).map(str::trim);
    if let (Some(l), Some(r)) = (left, right) {
        return short(&format!("left: {l}, right: {r}"));
    }
    let mut it = lines.iter().skip_while(|l| !l.contains("panicked at"));
    it.next();
    let msg = it.map(|l| l.trim()).find(|l| !l.is_empty() && !l.starts_with("note:")).unwrap_or("");
    short(msg)
}

/// `error[E0061]: this function takes 3 arguments but 2 arguments were
/// supplied (src/api.rs:4:5)`
fn build_error(out: &str) -> Option<String> {
    let lines: Vec<&str> = out.lines().collect();
    let at = lines.iter().position(|l| l.starts_with("error[") || (l.starts_with("error:") && !l.starts_with("error: test failed")))?;
    let head = lines[at].trim();
    let place = lines.iter().skip(at + 1).take(4).find_map(|l| l.trim_start().strip_prefix("--> ")).map(str::trim);
    Some(short(&match place {
        Some(p) => format!("{head} ({p})"),
        None => head.to_string(),
    }))
}

fn pytest(out: &str, tests: &[TestId]) -> Parsed {
    let mut p = Parsed::default();
    let ids: BTreeMap<String, &TestId> = tests.iter().map(|t| (node_id(t), t)).collect();
    // The FAILURES section has the whole assertion (`E   assert 403 == 401`)
    // under a `____ TestBad.test_login_bad ____` header; the summary line
    // cuts it to the terminal's width.
    let mut asserted: BTreeMap<String, String> = BTreeMap::new();
    let mut current: Option<String> = None;
    for line in out.lines() {
        let t = line.trim();
        if t.len() > 6 && t.starts_with("__") && t.ends_with("__") {
            let name = t.trim_matches('_').trim();
            current = Some(name.rsplit('.').next().unwrap_or(name).split('[').next().unwrap_or(name).to_string());
            continue;
        }
        if line.starts_with("====") {
            current = None;
            continue;
        }
        if let (Some(name), Some(msg)) = (current.as_ref(), line.strip_prefix("E ")) {
            asserted.entry(name.clone()).or_insert_with(|| short(msg.trim()));
        }
    }
    for line in out.lines() {
        let (verdict, rest) = if let Some(r) = line.strip_prefix("PASSED ") {
            (Verdict::Passed, r)
        } else if let Some(r) = line.strip_prefix("FAILED ") {
            (Verdict::Failed, r)
        } else if let Some(r) = line.strip_prefix("ERROR ") {
            (Verdict::Failed, r)
        } else if let Some(r) = line.strip_prefix("SKIPPED ") {
            (Verdict::Skipped, r)
        } else {
            continue;
        };
        let (id, msg) = match rest.split_once(" - ") {
            Some((id, msg)) => (id.trim(), Some(short(msg.trim()))),
            None => (rest.trim(), None),
        };
        // Parametrised tests are `name[case]`; they all answer for `name`.
        let base = id.split('[').next().unwrap_or(id);
        if let Some(t) = ids.get(base) {
            let detail = if verdict == Verdict::Failed { asserted.get(&t.name).cloned().or(msg) } else { None };
            let entry = p.outcomes.entry((*t).clone()).or_insert(Outcome { verdict, detail: detail.clone() });
            if verdict == Verdict::Failed && entry.verdict != Verdict::Failed {
                *entry = Outcome { verdict, detail };
            }
        }
    }
    if p.outcomes.is_empty() {
        let first = out.lines().find(|l| l.starts_with("E ") || l.contains("Error") || l.contains("No module named"));
        p.build_error = first.map(|l| short(l.trim_start_matches("E ").trim()));
    }
    p
}

fn bun(out: &str, tests: &[TestId]) -> Parsed {
    let mut p = Parsed::default();
    let mut recent: Vec<&str> = Vec::new();
    for line in out.lines() {
        let trimmed = line.trim();
        let (verdict, rest) = if let Some(r) = trimmed.strip_prefix("(pass) ") {
            (Verdict::Passed, r)
        } else if let Some(r) = trimmed.strip_prefix("(fail) ") {
            (Verdict::Failed, r)
        } else if let Some(r) = trimmed.strip_prefix("(skip) ") {
            (Verdict::Skipped, r)
        } else {
            if !trimmed.is_empty() {
                recent.push(trimmed);
            }
            continue;
        };
        // `suite > title [0.05ms]`
        let rest = match rest.rfind(" [") {
            Some(i) if rest.ends_with(']') => &rest[..i],
            _ => rest,
        };
        let title = rest.rsplit(" > ").next().unwrap_or(rest);
        let detail = (verdict == Verdict::Failed).then(|| expect_detail(&recent));
        for t in tests.iter().filter(|t| t.name == title) {
            p.outcomes.insert(t.clone(), Outcome { verdict, detail: detail.clone() });
        }
        recent.clear();
    }
    if p.outcomes.is_empty() {
        p.build_error = out.lines().find(|l| l.trim_start().starts_with("error:")).map(|l| short(l.trim()));
    }
    p
}

/// bun prints `Expected: x` / `Received: y` just before the `(fail)` line.
fn expect_detail(recent: &[&str]) -> String {
    let find = |key: &str| recent.iter().rev().find_map(|l| l.strip_prefix(key)).map(str::trim);
    match (find("Expected:"), find("Received:")) {
        (Some(e), Some(r)) => short(&format!("expected {e}, got {r}")),
        _ => short(recent.iter().find(|l| l.starts_with("error:")).copied().unwrap_or("")),
    }
}

fn jest_json(out: &str, tests: &[TestId]) -> Parsed {
    let mut p = Parsed::default();
    let start = out.find("{\"");
    let report: Option<serde_json::Value> = start.and_then(|s| {
        let mut de = serde_json::Deserializer::from_str(&out[s..]).into_iter::<serde_json::Value>();
        de.next().and_then(Result::ok)
    });
    let Some(report) = report else {
        p.build_error = out.lines().find(|l| l.contains("Error")).map(|l| short(l.trim()));
        return p;
    };
    let files = report.get("testResults").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    for file in files {
        let results = file.get("assertionResults").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        for r in results {
            let title = r.get("title").and_then(|v| v.as_str()).unwrap_or("");
            let verdict = match r.get("status").and_then(|v| v.as_str()) {
                Some("passed") => Verdict::Passed,
                Some("failed") => Verdict::Failed,
                _ => Verdict::Skipped,
            };
            let detail = (verdict == Verdict::Failed)
                .then(|| r.get("failureMessages").and_then(|m| m.get(0)).and_then(|m| m.as_str()).map(|m| short(m.lines().next().unwrap_or(""))))
                .flatten();
            for t in tests.iter().filter(|t| t.name == title) {
                p.outcomes.insert(t.clone(), Outcome { verdict, detail: detail.clone() });
            }
        }
        if let Some(msg) = file.get("message").and_then(|m| m.as_str()).filter(|m| !m.trim().is_empty()) {
            if p.outcomes.is_empty() {
                p.build_error = Some(short(msg.lines().find(|l| !l.trim().is_empty()).unwrap_or(msg).trim()));
            }
        }
    }
    p
}

fn short(s: &str) -> String {
    let s = s.trim();
    if s.chars().count() <= MAX_DETAIL {
        return s.to_string();
    }
    let mut out: String = s.chars().take(MAX_DETAIL - 1).collect();
    out.push('…');
    out
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for d in chars.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
#[path = "results_tests.rs"]
mod tests;

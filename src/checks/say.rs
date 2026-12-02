//! The structural check's findings, in plain words for the agent.

use super::reach::{Finding, Report, Site};
use super::structural::{describe, display, Change};
use super::syntax::Lang;

/// Most call sites named per finding; the rest are counted.
const MAX_SITES: usize = 8;

/// What to tell the agent about an edit to `rel`, or `None` when nothing
/// it changed breaks anything Aura can see.
pub fn structural(report: &Report, rel: &str, lang: Lang) -> Option<String> {
    let mut lines = Vec::new();
    if let Some(line) = report.broken_at {
        lines.push(format!(
            "Aura can't parse {rel} any more near line {line}; if that isn't intended, this edit left it broken."
        ));
    }
    for f in &report.findings {
        lines.push(format!("- {}", finding(f, rel, lang)));
    }
    if lines.is_empty() {
        return None;
    }
    let mut out = String::new();
    if !report.findings.is_empty() {
        out.push_str("Aura checked this edit against the code that uses it:\n");
    }
    out.push_str(&lines.join("\n"));
    if !report.findings.is_empty() {
        if let Some((read, mentioned)) = report.stopped {
            out.push_str(&format!(
                "\nAura stopped after reading {read} of {mentioned} files that mention these names, so there may be more."
            ));
        }
        out.push_str(
            "\n(Aura read the code without building it, so calls made through traits, callbacks, macros that build names or other dynamic dispatch aren't counted.)",
        );
    }
    Some(out)
}

fn finding(f: &Finding, rel: &str, lang: Lang) -> String {
    let def = f.change.def();
    let name = display(def, lang);
    let n = f.sites.len();
    let places = |what: &str| if n == 1 { format!("1 {what}") } else { format!("{n} {what}s") };
    match &f.change {
        Change::Gone { renamed_to: Some(new), .. } => format!(
            "`{name}` in {rel} was renamed to `{new}`; {} still use{} the old name: {}",
            places("place"),
            if n == 1 { "s" } else { "" },
            sites(&f.sites, rel, false)
        ),
        Change::Gone { .. } => format!(
            "`{name}` was removed from {rel} (or moved somewhere Aura couldn't see); {} still use{} it: {}",
            places("place"),
            if n == 1 { "s" } else { "" },
            sites(&f.sites, rel, false)
        ),
        Change::Reshaped { before, after } => {
            let (Some(sb), Some(sa)) = (&before.shape, &after.shape) else { return String::new() };
            let (now, was) = (describe(sa), describe(sb));
            let what = if def.kind == super::syntax::Kind::Type { format!("`{name}`'s constructor") } else { format!("`{name}`") };
            let passes: Vec<usize> = f.sites.iter().filter_map(|s| s.passes).collect();
            let same = passes.first().filter(|p| passes.iter().all(|q| q == *p)).copied();
            let still = match same {
                Some(p) if now != was => format!("still pass{} {p}", if n == 1 { "es" } else { "" }),
                _ => "no longer fit".to_string(),
            };
            let changed = if now == was { "now takes different arguments".to_string() } else { format!("now {now} (it {})", past(&was)) };
            format!("{what} in {rel} {changed}; {} {still}: {}", places("caller"), sites(&f.sites, rel, same.is_none() && now != was))
        }
        Change::Narrowed { before, after } => {
            let was = if before.vis_text.is_empty() { "public".to_string() } else { format!("`{}`", before.vis_text) };
            let now = if after.vis_text.is_empty() { String::new() } else { format!(" (now `{}`)", after.vis_text) };
            let lost = if before.vis_text == "export" { "no longer exported".to_string() } else { format!("no longer public (it was {was}){now}") };
            format!(
                "`{name}` in {rel} is {lost}; {} outside its reach still use{} it: {}",
                places("place"),
                if n == 1 { "s" } else { "" },
                sites(&f.sites, rel, false)
            )
        }
    }
}

/// "takes 2 arguments" → "took 2 arguments".
fn past(present: &str) -> String {
    present.replacen("takes", "took", 1).replacen("needs", "needed", 1)
}

fn sites(sites: &[Site], rel: &str, with_counts: bool) -> String {
    let mut parts: Vec<String> = sites
        .iter()
        .take(MAX_SITES)
        .map(|s| {
            let at = if s.rel == rel { format!("line {}", s.line) } else { format!("{}:{}", s.rel, s.line) };
            match (with_counts, s.passes) {
                (true, Some(p)) => format!("{at} (passes {p})"),
                _ => at,
            }
        })
        .collect();
    if sites.len() > MAX_SITES {
        parts.push(format!("and {} more", sites.len() - MAX_SITES));
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checks::structural::diff;
    use crate::checks::syntax::analyze;

    fn site(rel: &str, line: usize, passes: Option<usize>) -> Site {
        Site { rel: rel.into(), line, passes }
    }

    fn change(before: &str, after: &str) -> Change {
        let (b, a) = (analyze(before, Lang::Rust, None).unwrap(), analyze(after, Lang::Rust, None).unwrap());
        diff(&b, &a).remove(0)
    }

    #[test]
    fn arity_message_names_every_caller() {
        let report = Report {
            findings: vec![Finding {
                change: change("pub fn login(a: u8, b: u8) {}\n", "pub fn login(a: u8, b: u8, c: u8) {}\n"),
                sites: vec![site("src/api.rs", 40, Some(2)), site("src/cli.rs", 12, Some(2)), site("tests/auth.rs", 8, Some(2))],
            }],
            ..Report::default()
        };
        let text = structural(&report, "src/auth.rs", Lang::Rust).unwrap();
        assert!(
            text.contains("`login` in src/auth.rs now takes 3 arguments (it took 2 arguments); 3 callers still pass 2: src/api.rs:40, src/cli.rs:12, tests/auth.rs:8"),
            "{text}"
        );
        assert!(text.contains("without building it"));
    }

    #[test]
    fn nothing_broken_says_nothing() {
        assert_eq!(structural(&Report::default(), "a.rs", Lang::Rust), None);
    }

    #[test]
    fn removal_rename_and_narrowing_read_plainly() {
        let gone = Finding { change: change("pub fn old() {}\n", "\n"), sites: vec![site("b.rs", 3, Some(0))] };
        let renamed = Finding { change: change("fn a(x: u8) -> u8 { x }\n", "fn b(x: u8) -> u8 { x }\n"), sites: vec![site("a.rs", 9, Some(1))] };
        let narrowed = Finding { change: change("pub fn f() {}\n", "pub(crate) fn f() {}\n"), sites: vec![site("other/x.rs", 2, None)] };
        let many: Vec<Site> = (1..=10).map(|i| site("c.rs", i, Some(1))).collect();
        let lots = Finding { change: change("pub fn g() {}\n", "\n"), sites: many };
        let report = Report { findings: vec![gone, renamed, narrowed, lots], stopped: Some((40, 90)), ..Report::default() };
        let text = structural(&report, "a.rs", Lang::Rust).unwrap();
        assert!(text.contains("`old` was removed from a.rs (or moved somewhere Aura couldn't see); 1 place still uses it: b.rs:3"), "{text}");
        assert!(text.contains("`a` in a.rs was renamed to `b`; 1 place still uses the old name: line 9"), "{text}");
        assert!(text.contains("`f` in a.rs is no longer public (it was `pub`) (now `pub(crate)`); 1 place outside its reach still uses it: other/x.rs:2"), "{text}");
        assert!(text.contains("and 2 more"), "{text}");
        assert!(text.contains("stopped after reading 40 of 90 files"), "{text}");
    }

    #[test]
    fn mixed_counts_are_shown_per_site() {
        let report = Report {
            findings: vec![Finding {
                change: change("pub fn f(a: u8) {}\n", "pub fn f(a: u8, b: u8, c: u8) {}\n"),
                sites: vec![site("x.rs", 1, Some(1)), site("x.rs", 2, Some(0))],
            }],
            ..Report::default()
        };
        let text = structural(&report, "a.rs", Lang::Rust).unwrap();
        assert!(text.contains("2 callers no longer fit: x.rs:1 (passes 1), x.rs:2 (passes 0)"), "{text}");
    }

    #[test]
    fn a_parse_break_is_said_on_its_own() {
        let report = Report { broken_at: Some(7), ..Report::default() };
        let text = structural(&report, "a.rs", Lang::Rust).unwrap();
        assert_eq!(text, "Aura can't parse a.rs any more near line 7; if that isn't intended, this edit left it broken.");
    }
}

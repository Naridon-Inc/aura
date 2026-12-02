//! The team board's zones for this repo, as `aura team zones list` prints them.
//!
//! The list used to fetch the board and show it only under `--json`: the
//! plain listing showed this machine's zones, and the zones that would
//! actually block a teammate's edit (or yours) appeared nowhere a person reads.

use colored::Colorize;

/// One claim on the board, ready to print.
#[derive(Debug, PartialEq)]
pub(crate) struct Row {
    pub who: String,
    pub mode: String,
    pub patterns: String,
    pub label: Option<String>,
    pub hold: String,
    pub id: String,
}

/// How long a claim is still held, said plainly.
fn hold_left(expires_at: Option<&str>, now: chrono::DateTime<chrono::Utc>) -> String {
    let Some(at) = expires_at.and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()) else {
        return "held until released".to_string();
    };
    let secs = (at.with_timezone(&chrono::Utc) - now).num_seconds();
    match secs {
        i64::MIN..=0 => "lapsed".to_string(),
        1..=59 => "lapses in under a minute".to_string(),
        60..=3599 => format!("lapses in {}m unless renewed", secs / 60),
        // Rounded: a claim made a second ago for 12 hours reads as 12, not 11.
        _ => format!("held {}h more", (secs + 1800) / 3600),
    }
}

/// Why an empty board is empty, when the cloud said (`repo_access`): it is
/// hidden from you, or the team has not recorded the repo yet. `None` for a
/// board you can see, and for a cloud that does not say.
pub(crate) fn not_visible(answer: &serde_json::Value) -> Option<&'static str> {
    match answer["repo_access"].as_str()? {
        "none" => Some(
            "hidden from you: this repo isn't shared with you on the team, so you can't see or claim its zones \
             until an org owner or admin shares it",
        ),
        "unrecorded" => Some("the team has no repo by this name yet; the first claim in it records it"),
        _ => None,
    }
}

/// The board's claims, oldest first as the cloud sends them.
pub(crate) fn rows(answer: &serde_json::Value, now: chrono::DateTime<chrono::Utc>) -> Vec<Row> {
    let text = |v: &serde_json::Value, k: &str| v[k].as_str().map(str::to_string);
    answer["zones"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|z| Row {
            who: text(z, "username").unwrap_or_else(|| "someone".to_string()),
            mode: text(z, "mode").unwrap_or_else(|| "warn".to_string()),
            patterns: z["patterns"]
                .as_array()
                .map(|ps| ps.iter().filter_map(|p| p.as_str()).collect::<Vec<_>>().join(", "))
                .unwrap_or_default(),
            label: text(z, "label").filter(|l| !l.trim().is_empty()),
            hold: hold_left(z["expires_at"].as_str(), now),
            id: text(z, "zone_id").or_else(|| text(z, "id")).unwrap_or_default(),
        })
        .collect()
}

/// Print the board under the local listing; `repo` is the name it was asked for.
pub(crate) fn print(remote: &Result<serde_json::Value, String>, repo: &str) {
    let answer = match remote {
        Ok(a) => a,
        Err(e) => {
            println!("  {} team-wide zones unavailable: {}", "•".dimmed(), e.dimmed());
            return;
        }
    };
    if let Some(why) = not_visible(answer) {
        println!("\n  {} ({})", "Team board".bold(), repo.cyan());
        println!("  {} {}", "•".dimmed(), why);
        return;
    }
    let rows = rows(answer, chrono::Utc::now());
    println!("\n  {} ({} in {})", "Team board".bold(), rows.len(), repo.cyan());
    if rows.is_empty() {
        println!("  {} Nobody on the team holds a zone in this repo.", "•".dimmed());
    }
    for r in &rows {
        let mode = if r.mode == "block" { r.mode.red().to_string() } else { r.mode.yellow().to_string() };
        let label = r.label.as_deref().map(|l| format!(" — {l}")).unwrap_or_default();
        println!("  {} {} [{}] {}{}", "•".dimmed(), r.who.cyan(), mode, r.patterns, label);
        println!("     {}", format!("id: {} · {}", r.id, r.hold).dimmed());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&chrono::Utc)
    }

    #[test]
    fn each_claim_on_the_board_reads_as_who_what_and_how_long() {
        let answer = serde_json::json!({"status": "ok", "zones": [
            {"zone_id": "zone-1", "username": "alice", "patterns": ["src/auth/**", "docs"], "mode": "block",
             "label": "migrating", "expires_at": "2026-11-22T10:14:30Z"},
            {"id": "zone-2", "username": "bob", "patterns": ["web/**"], "mode": "warn",
             "label": "", "expires_at": "2026-11-22T21:00:00Z"},
            {"zone_id": "zone-3", "patterns": [], "expires_at": "2026-11-22T09:00:00Z"},
            {"zone_id": "zone-4", "username": "dana", "patterns": ["x"], "mode": "warn"}
        ]});
        let rows = rows(&answer, at("2026-11-22T10:00:00Z"));
        assert_eq!(rows[0], Row {
            who: "alice".into(), mode: "block".into(), patterns: "src/auth/**, docs".into(),
            label: Some("migrating".into()), hold: "lapses in 14m unless renewed".into(), id: "zone-1".into(),
        });
        assert_eq!(rows[1].hold, "held 11h more");
        assert_eq!(hold_left(Some("2026-11-22T21:59:59Z"), at("2026-11-22T10:00:00Z")), "held 12h more", "rounded");
        assert_eq!(rows[1].label, None, "an empty label is no label");
        assert_eq!(rows[1].id, "zone-2", "an older cloud names it `id` only");
        assert_eq!((rows[2].who.as_str(), rows[2].hold.as_str()), ("someone", "lapsed"));
        assert_eq!(rows[3].hold, "held until released");
    }

    #[test]
    fn an_answer_without_zones_is_an_empty_board() {
        assert!(rows(&serde_json::json!({"status": "ok"}), chrono::Utc::now()).is_empty());
    }

    #[test]
    fn a_hidden_board_says_so_instead_of_reading_as_empty() {
        let hidden = serde_json::json!({"status": "ok", "zones": [], "repo_access": "none"});
        assert!(not_visible(&hidden).is_some_and(|w| w.contains("isn't shared with you")));
        let fresh = serde_json::json!({"status": "ok", "zones": [], "repo_access": "unrecorded"});
        assert!(not_visible(&fresh).is_some_and(|w| w.contains("first claim")));
        assert_eq!(not_visible(&serde_json::json!({"zones": [], "repo_access": "visible"})), None);
        assert_eq!(not_visible(&serde_json::json!({"zones": []})), None, "an older cloud says nothing");
    }
}

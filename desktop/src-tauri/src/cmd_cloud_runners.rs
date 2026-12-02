//! cmd_cloud_runners — "is my always-on machine actually there?", answered by
//! the only party that knows.
//!
//! Until now the desktop inferred runner liveness from LOCAL evidence: a
//! `runner:`-prefixed lease sitting in this checkout's loop graph, or a
//! `runner.env` on this disk (see `cmd_mission::host_facts`). That reads true
//! for a runner running on your own Mac and false for the case the feature is
//! actually for — a box in another datacenter. A remote runner that is up,
//! heartbeating and simply has nothing to do holds no lease and drops no file
//! here, so the app called it absent and the Connect wizard span until it timed
//! out on a machine that had been online the whole time.
//!
//! The cloud already tracks it properly: every `aura runner serve` heartbeats
//! into the runner registry, and `GET /api/v2/runners` returns each machine with
//! an `online` flag the server derives from the last beat. This module proxies
//! that read. Same pattern as `cmd_cloud_billing`: the token stays in
//! `~/.aura/credentials.json` and never reaches the renderer.

use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::cloud_org::{active_org, OrgScoped, ORG_HEADER};
use crate::cloud_session_sync::{cloud_origin, cloud_token, read_credentials};

/// One machine on the user's runner board.
///
/// Mirrors the registry row rather than reshaping it, so a field the server
/// adds later arrives without a schema change here. Everything the server can
/// legitimately leave null is `Option` — a row exists from the moment a token
/// is minted, which is before the box has ever reported a version or a beat.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudRunner {
    pub id: String,
    /// Which org registered it. The registry has always carried this; the
    /// desktop simply threw it away, which is why a board showed every org's
    /// machines at once with no way to say which was which.
    #[serde(default)]
    pub org_id: Option<String>,
    /// The project it is filed under, when it answers only that one. A new
    /// workspace on that project goes to this computer instead of the org's.
    #[serde(default)]
    pub repo_id: Option<String>,
    /// Friendly board name, e.g. `aura-runner`.
    pub name: String,
    /// Which agent CLIs this box can run (`["claude"]`, …).
    #[serde(default)]
    pub agent_kinds: Vec<String>,
    /// Aura version installed on the box. `None` until it first beats.
    pub version: Option<String>,
    /// `idle` | `busy` | `offline` — the server's word, shown in plain
    /// language by the UI, never raw.
    #[serde(default)]
    pub status: String,
    pub last_heartbeat_at: Option<String>,
    /// What it said it was doing on its last beat.
    pub current_task: Option<String>,
    /// The account that registered it, as a user id.
    ///
    /// The registry has always carried this and the desktop has always dropped
    /// it, which is why a board of shared machines could not say whose they
    /// were. An id is not a name — [`crate::place_roster`] resolves it against
    /// the org's member roster — but it is the only handle the registry holds,
    /// and an unresolved one still separates "you added this" from "somebody
    /// else did".
    #[serde(default)]
    pub created_by: Option<String>,
    /// When it was registered, as the server wrote it (RFC 3339). `None` on a
    /// row from a server that doesn't send it.
    #[serde(default)]
    pub created_at: Option<String>,
    /// The server's verdict on liveness, derived from beat recency. We take it
    /// as given rather than re-deriving a timeout the server owns.
    #[serde(default)]
    pub online: bool,
}

/// `GET /api/v2/runners` — every machine registered on the signed-in account.
///
/// Ordered the way the question is asked: live machines first, then the most
/// recently seen. Rows that have never heartbeated sort last — they're a
/// registration that never came up, and burying them keeps a board that has one
/// working box from looking like a graveyard.
///
/// Errors (signed out, cloud unreachable) surface as `Err` on purpose. An empty
/// list means "you have no machines", and a caller that can't tell that apart
/// from "we couldn't ask" will tell the user something false.
///
/// Narrowed to the org you are acting as, the same way the machine book is —
/// the two are the same board seen from two sides, and a runner belonging to a
/// client's org has no business on screen while you are working as yourself.
#[tauri::command]
pub async fn cloud_runners() -> Result<Vec<CloudRunner>, String> {
    let creds = read_credentials().map_err(|e| e.to_string())?;
    let token = cloud_token(&creds).ok_or_else(|| "not signed in to Aura cloud".to_string())?;
    let origin = cloud_origin(&creds);
    fetch(&origin, &token, None, active_org(&creds).id.as_deref()).await
}

/// `DELETE /api/v2/runners/{id}` — take a computer off the org's board.
///
/// For the registrations that never came up and the boxes that are long gone:
/// they sit on the board as offline rows nobody can use. The server keeps the
/// row for its record of who worked where and voids its token, so the box can
/// never answer on that registration again — a computer that should come back
/// joins again. Only an admin may remove one, except a personal computer,
/// which its owner may; the refusal says so in words.
#[tauri::command]
pub async fn cloud_runner_remove(id: String) -> Result<(), String> {
    let id = runner_id(&id).ok_or_else(|| "That isn't a computer on your board.".to_string())?;
    let creds = read_credentials().map_err(|e| e.to_string())?;
    let token = cloud_token(&creds).ok_or_else(|| "not signed in to Aura cloud".to_string())?;
    let url = format!("{}/api/v2/runners/{id}", cloud_origin(&creds));
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("client build: {e}"))?;
    let resp = client
        .delete(&url)
        .bearer_auth(token)
        .org_scoped()
        .send()
        .await
        .map_err(|e| format!("DELETE {url}: {e}"))?;
    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    Err(remove_refused(status.as_u16()))
}

/// File a computer under one project, or take it off with `None`.
///
/// That project's new workspaces then go to this computer, and the computer
/// answers that project alone. The same people who may remove it may file it.
#[tauri::command]
pub async fn cloud_runner_file(id: String, repo_id: Option<String>) -> Result<(), String> {
    let id = runner_id(&id).ok_or_else(|| "That isn't a computer on your board.".to_string())?;
    let repo = match repo_id.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
        Some(r) => Some(runner_id(r).ok_or_else(|| "That isn't one of your projects.".to_string())?),
        None => None,
    };
    change_runner(id, serde_json::json!({ "repo_id": repo }), file_refused).await
}

/// Call a computer something else, for everyone in the organization.
///
/// A computer joins under its machine's own name (`c02`, "Sam's MacBook
/// Pro"); this is the name the board and every place picker show from now
/// on. Only the name is sent, so the project it answers stays as it was.
#[tauri::command]
pub async fn cloud_runner_rename(id: String, name: String) -> Result<(), String> {
    let id = runner_id(&id).ok_or_else(|| "That isn't a computer on your board.".to_string())?;
    let name = computer_name(&name).ok_or_else(|| rename_refused(400))?;
    change_runner(id, serde_json::json!({ "name": name }), rename_refused).await
}

/// `PATCH` one computer on the board; a refusal is put in words by `refused`.
async fn change_runner(id: &str, body: serde_json::Value, refused: fn(u16) -> String) -> Result<(), String> {
    let creds = read_credentials().map_err(|e| e.to_string())?;
    let token = cloud_token(&creds).ok_or_else(|| "not signed in to Aura cloud".to_string())?;
    let url = format!("{}/api/v2/runners/{id}", cloud_origin(&creds));
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("client build: {e}"))?;
    let resp = client
        .patch(&url)
        .bearer_auth(token)
        .org_scoped()
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("PATCH {url}: {e}"))?;
    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    Err(refused(status.as_u16()))
}

/// The longest name a computer may carry, in characters (the server's limit).
const NAME_MAX: usize = 60;

/// A name the board will keep: trimmed, 1 to [`NAME_MAX`] characters, one line.
fn computer_name(raw: &str) -> Option<String> {
    let name = raw.trim();
    let chars = name.chars().count();
    ((1..=NAME_MAX).contains(&chars) && !name.chars().any(char::is_control)).then(|| name.to_string())
}

/// Why the board kept a computer's old name.
fn rename_refused(status: u16) -> String {
    match status {
        400 => format!("A computer's name is 1 to {NAME_MAX} characters on one line."),
        401 => "You're signed out of Aura. Sign in again, then rename it.".into(),
        403 => "Only an admin of this organization can rename a computer someone else connected.".into(),
        404 => "That computer isn't on this organization's board any more.".into(),
        s => format!("The board kept its old name (HTTP {s}). Try again in a moment."),
    }
}

/// Why the board kept a computer where it was.
fn file_refused(status: u16) -> String {
    match status {
        401 => "You're signed out of Aura. Sign in again, then pick its project.".into(),
        403 => "Only an admin of this organization can pick the project for a computer someone else connected.".into(),
        404 => "That computer or project isn't in this organization any more.".into(),
        s => format!("The board didn't change it (HTTP {s}). Try again in a moment."),
    }
}

/// A registry id as it may go into a path: a UUID, nothing else.
fn runner_id(raw: &str) -> Option<&str> {
    let id = raw.trim();
    (id.len() == 36 && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')).then_some(id)
}

/// Why the board kept a computer, in the words a person acts on.
fn remove_refused(status: u16) -> String {
    match status {
        401 => "You're signed out of Aura. Sign in again, then remove it.".into(),
        403 => "Only an admin of this organization can remove a computer someone else connected.".into(),
        404 => "That computer isn't on this organization's board.".into(),
        s => format!("The board didn't remove it (HTTP {s}). Try again in a moment."),
    }
}

/// The board of one named org, whichever org the app is acting as.
///
/// For the one surface that lists machines across every org you belong to.
/// The registry answers for the org on the request, so asking about Naridon
/// while acting as yourself means naming Naridon on this request rather than
/// switching the whole app to it.
pub(crate) async fn runners_in_org(
    origin: &str,
    token: &str,
    slug: &str,
    org_id: Option<&str>,
) -> Result<Vec<CloudRunner>, String> {
    fetch(origin, token, Some(slug), org_id).await
}

/// `GET /api/v2/runners` for the org named (`slug`), or the one the app is
/// acting as when none is.
async fn fetch(
    origin: &str,
    token: &str,
    slug: Option<&str>,
    org_id: Option<&str>,
) -> Result<Vec<CloudRunner>, String> {
    let url = format!("{origin}/api/v2/runners");

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("client build: {e}"))?;

    let request = client.get(&url).bearer_auth(token);
    let request = match slug {
        Some(slug) => request.header(ORG_HEADER, slug),
        None => request.org_scoped(),
    };
    let resp = request
        .send()
        .await
        .map_err(|e| format!("GET {url}: {e}"))?;

    let status = resp.status();
    let body = resp.text().await.map_err(|e| format!("read body: {e}"))?;
    if !status.is_success() {
        return Err(format!("HTTP {status}: {body}"));
    }

    let mut runners: Vec<CloudRunner> =
        serde_json::from_str(&body).map_err(|e| format!("parse: {e}"))?;
    runners = in_org(runners, org_id);
    runners.sort_by(|a, b| {
        b.online
            .cmp(&a.online)
            .then_with(|| b.last_heartbeat_at.cmp(&a.last_heartbeat_at))
    });
    Ok(runners)
}

/// Keep the rows that belong to the org we're acting as.
///
/// Matched on the org id rather than the slug because the id is what the
/// registry row carries; the slug never reaches this endpoint. Two rows are
/// kept regardless: one that names no org (an older server, a row written
/// before the column) and every row when we don't know which org we are in —
/// in both cases the honest answer is "we can't tell", and a board that hides
/// a machine it cannot classify is a board that loses machines.
fn in_org(runners: Vec<CloudRunner>, org_id: Option<&str>) -> Vec<CloudRunner> {
    let Some(org_id) = org_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return runners;
    };
    runners
        .into_iter()
        .filter(|r| {
            r.org_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none_or(|o| o == org_id)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_registry_id_goes_into_the_remove_path() {
        assert_eq!(
            runner_id(" 84b64b33-1c2d-4e5f-8a9b-0c1d2e3f4a5b "),
            Some("84b64b33-1c2d-4e5f-8a9b-0c1d2e3f4a5b")
        );
        assert_eq!(runner_id("../orgs/x"), None);
        assert_eq!(runner_id("84b64b33-1c2d-4e5f-8a9b-0c1d2e3f4a5b/x"), None);
        assert_eq!(runner_id(""), None);
    }

    #[test]
    fn a_refused_remove_says_who_may_do_it() {
        assert!(remove_refused(403).contains("admin"));
        assert!(remove_refused(401).contains("Sign in"));
        assert!(remove_refused(500).contains("500"));
    }

    #[test]
    fn a_refused_filing_says_who_may_do_it() {
        assert!(file_refused(403).contains("Only an admin"));
        assert!(file_refused(404).contains("isn't in this organization"));
        assert!(file_refused(500).contains("HTTP 500"));
    }

    #[test]
    fn a_name_is_trimmed_and_kept_to_one_short_line() {
        assert_eq!(computer_name("  MixRank box ").as_deref(), Some("MixRank box"));
        assert_eq!(computer_name("   "), None);
        assert_eq!(computer_name("two\nlines"), None);
        assert_eq!(computer_name(&"a".repeat(NAME_MAX)).map(|n| n.chars().count()), Some(NAME_MAX));
        assert_eq!(computer_name(&"\u{e9}".repeat(NAME_MAX + 1)), None);
    }

    #[test]
    fn a_refused_rename_says_why() {
        assert!(rename_refused(400).contains("1 to 60 characters"));
        assert!(rename_refused(403).contains("Only an admin"));
        assert!(rename_refused(404).contains("isn't on this organization's board"));
        assert!(rename_refused(502).contains("HTTP 502"));
    }

    #[test]
    fn a_runner_row_carries_the_project_it_is_filed_under() {
        let row: CloudRunner = serde_json::from_str(
            r#"{"id":"r","name":"c02","repo_id":"f5147393-f82d-4501-a3d4-635b21377aa6","online":true}"#,
        )
        .unwrap();
        assert_eq!(row.repo_id.as_deref(), Some("f5147393-f82d-4501-a3d4-635b21377aa6"));
        let bare: CloudRunner = serde_json::from_str(r#"{"id":"r","name":"c02"}"#).unwrap();
        assert!(bare.repo_id.is_none(), "an older server's row still reads");
    }

    /// The registry row we actually get back, trimmed to one live + one that
    /// was registered and never started.
    const BODY: &str = r#"[
      {"id":"dead","org_id":"o","repo_id":null,"name":"aura-runner","agent_kinds":["claude"],
       "version":null,"status":"offline","last_heartbeat_at":null,"current_task":null,
       "created_by":"u","created_at":"2026-07-17T12:07:29Z","online":false},
      {"id":"live","org_id":"o","repo_id":null,"name":"aura-runner","agent_kinds":["claude"],
       "version":"0.19.26","status":"idle","last_heartbeat_at":"2026-08-01T18:41:28Z",
       "current_task":"drained 0 project(s)","created_by":"u",
       "created_at":"2026-07-17T18:04:27Z","online":true}
    ]"#;

    #[test]
    fn a_registry_row_parses_with_its_unknown_fields_ignored() {
        let rows: Vec<CloudRunner> = serde_json::from_str(BODY).expect("registry shape");
        assert_eq!(rows.len(), 2);
        let live = rows.iter().find(|r| r.online).expect("one is online");
        assert_eq!(live.version.as_deref(), Some("0.19.26"));
        assert_eq!(live.agent_kinds, vec!["claude"]);
        assert_eq!(live.current_task.as_deref(), Some("drained 0 project(s)"));
        // Who put it there. Thrown away until the roster needed to say whose a
        // machine is; the registry has sent it all along.
        assert_eq!(live.created_by.as_deref(), Some("u"));
    }

    /// A server that doesn't send it — and the row still stands. "We don't know
    /// who added this" is an answer the roster can print; a parse error would
    /// take the whole org half of the list down with it.
    #[test]
    fn a_row_with_no_author_still_parses() {
        let rows: Vec<CloudRunner> = serde_json::from_str(TWO_ORGS).expect("registry shape");
        assert!(rows.iter().all(|r| r.created_by.is_none()));
    }

    #[test]
    fn the_live_machine_sorts_above_one_that_never_checked_in() {
        // The sort is what stops four abandoned registrations from hiding the
        // one box that works.
        let mut rows: Vec<CloudRunner> = serde_json::from_str(BODY).expect("registry shape");
        rows.sort_by(|a, b| {
            b.online
                .cmp(&a.online)
                .then_with(|| b.last_heartbeat_at.cmp(&a.last_heartbeat_at))
        });
        assert_eq!(rows[0].id, "live");
        assert_eq!(rows[1].id, "dead");
    }

    /// Two orgs' boards, and only one of them is yours right now.
    const TWO_ORGS: &str = r#"[
      {"id":"mine","org_id":"o1","name":"aura-runner","agent_kinds":[],"version":null,
       "status":"idle","last_heartbeat_at":null,"current_task":null,"online":true},
      {"id":"theirs","org_id":"o2","name":"client-box","agent_kinds":[],"version":null,
       "status":"idle","last_heartbeat_at":null,"current_task":null,"online":true},
      {"id":"unfiled","name":"old-box","agent_kinds":[],"version":null,
       "status":"idle","last_heartbeat_at":null,"current_task":null,"online":true}
    ]"#;

    #[test]
    fn the_board_shows_the_org_you_are_acting_as() {
        let rows: Vec<CloudRunner> = serde_json::from_str(TWO_ORGS).unwrap();
        let kept = in_org(rows, Some("o1"));
        let ids: Vec<&str> = kept.iter().map(|r| r.id.as_str()).collect();
        // The other org's box is gone; a row that names no org stays, because
        // "we can't tell" must not read as "not yours".
        assert_eq!(ids, ["mine", "unfiled"]);
    }

    #[test]
    fn not_knowing_which_org_we_are_in_shows_the_whole_board() {
        let rows: Vec<CloudRunner> = serde_json::from_str(TWO_ORGS).unwrap();
        assert_eq!(in_org(rows.clone(), None).len(), 3);
        assert_eq!(in_org(rows, Some("  ")).len(), 3);
    }
}

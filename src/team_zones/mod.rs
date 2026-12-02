//! The team copy of a sentinel zone: shared under the id the local zone was
//! given, in the repo it was claimed in, and held only while its holder lives.
//!
//! `aura team zones claim` and the MCP `aura_zone_claim` tool both share a
//! claim through [`share_claim`], so the two cannot drift again (the MCP tool
//! used to post every pattern to the org-wide `/api/v2/zones`, which no
//! repo-scoped check reads).
//!
//! * The live route (`/api/v1/live/zones`) is the one used. The org-wide v2
//!   route is a fallback only for a cloud that has no live route at all — a
//!   cloud that refused the claim (no access to the repo, signed out) is not
//!   asked again somewhere broader.
//! * A claim with a holder — a running process that renews it, see
//!   [`holder`] — asks for a hold of [`CLAIM_TTL_SECS`] and is renewed by
//!   [`renew`] while that process lives, so it stops blocking teammates
//!   within a quarter of an hour of the agent going away. One without — a
//!   plain terminal claim — asks for nothing and gets the cloud's 12 hours,
//!   which is what its local copy keeps too.
//! * [`zone_repo`] names the repo the way the claim, list and check all agree on.

pub(crate) mod board;
pub(crate) mod refusal;
pub(crate) mod renew;

use crate::config::ConfigManager;
use refusal::{Kind, Refused};

/// How long a claim with a living holder is held between renewals: long
/// enough to ride out a missed beat or two, short enough that a crashed
/// agent's zone stops blocking teammates within a quarter of an hour.
pub(crate) const CLAIM_TTL_SECS: i64 = 15 * 60;

/// Where zone requests go and what they carry.
pub(crate) struct Cloud {
    pub origin: String,
    pub token: String,
    pub accept_invalid_certs: bool,
}

impl Cloud {
    pub(crate) fn from_config() -> Result<Cloud, String> {
        let config = ConfigManager::load();
        let token = crate::cloud_endpoint::token(config.cloud_api_token.as_deref())
            .ok_or_else(|| "not signed in to a team cloud — `aura connect` signs in".to_string())?;
        let origin = crate::cloud_endpoint::origin_or(config.cloud_url.as_deref(), "https://auravcs.com");
        Ok(Cloud {
            origin: origin.trim_end_matches('/').to_string(),
            token,
            accept_invalid_certs: config.accept_self_signed,
        })
    }

    pub(crate) fn url(&self, path: &str) -> String {
        format!("{}/api/v1/live/zones{}", self.origin, path)
    }

    pub(crate) fn post(&self, path: &str, body: &serde_json::Value) -> Result<serde_json::Value, Refused> {
        let resp = crate::live_sync::cloud_client(self.accept_invalid_certs)
            .post(self.url(path))
            .header("Authorization", format!("Bearer {}", self.token))
            .json(body)
            .send()
            .map_err(|e| Refused { kind: Kind::Other, message: format!("Cloud unreachable: {e}") })?;
        refusal::read(resp)
    }
}

/// The repo a zone is claimed, listed and checked in.
///
/// A checkout with an origin is named after it, as zones always were. One
/// without used to be the bare string `local`, which the cloud files as
/// `local/local` — so every remote-less project in an org shared one repo,
/// and a zone in one blocked edits in all the others. It is now the
/// `local/<name>-<id>` the rest of the CLI and the desktop name it by
/// (`repo_slug::of_cwd`), stable across launches and distinct per project.
pub(crate) fn zone_repo() -> String {
    let named = crate::repo_slug::of_cwd();
    if named.starts_with("local/") {
        named
    } else {
        crate::live_events::repo_name()
    }
}

/// The process a claim made here should last as long as: the active agent
/// session's, when that process renews claims ([`renew::renews`] — an MCP
/// server of this build). This process never is one when it is about to exit,
/// and a session whose process renews nothing gets no holder, so its claim
/// keeps the 12 hours rather than lapsing a quarter of an hour in.
pub(crate) fn holder() -> Option<u32> {
    let pid = crate::session::SessionManager::get_active_session()?.pid?;
    (pid != std::process::id() && renew::renews(pid)).then_some(pid)
}

/// Where a claim ended up.
#[derive(Debug)]
pub(crate) enum Shared {
    /// On the team board for this repo. `renewed` is true when the cloud took
    /// the short hold and this machine will renew it; false when it holds for
    /// the cloud's fixed time (no holder to renew it, or a cloud that does
    /// not renew).
    Live { repo: String, renewed: bool },
    /// The cloud has no live zones; shared org-wide through the older route.
    OrgWide { claimed: usize, of: usize, first_error: Option<String> },
    /// Not shared, and why.
    NotShared(String),
}

impl Shared {
    /// One line saying where the claim is, for the CLI and the MCP tool.
    pub(crate) fn describe(&self) -> String {
        match self {
            Shared::Live { repo, renewed: true } => format!(
                "shared with the team in {repo} — held while this agent runs; lapses within 15 min of it stopping"
            ),
            Shared::Live { repo, renewed: false } => format!(
                "shared with the team in {repo} — held 12 h unless released"
            ),
            Shared::OrgWide { claimed, of, first_error } => {
                let mut s = format!(
                    "this cloud has no repo-scoped zones; shared org-wide instead ({claimed}/{of} patterns)"
                );
                if let Some(e) = first_error {
                    s.push_str(&format!(", first error: {e}"));
                }
                s
            }
            Shared::NotShared(why) => format!("not shared with the team: {why}"),
        }
    }
}

/// Share a local zone with the team, under the local zone's id so
/// `aura team zones release <id>` clears both. `holder_pid` is the process
/// whose life the claim should last (see the module docs); `None` takes the
/// cloud's fixed hold.
pub(crate) fn share_claim(
    patterns: &[String],
    mode: &str,
    label: Option<&str>,
    zone_id: &str,
    holder_pid: Option<u32>,
) -> Shared {
    let cloud = match Cloud::from_config() {
        Ok(c) => c,
        Err(e) => return Shared::NotShared(e),
    };
    let repo = zone_repo();
    let ttl = holder_pid.map(|_| CLAIM_TTL_SECS);
    match cloud.post("", &claim_body(&repo, patterns, mode, label, zone_id, ttl)) {
        Ok(answer) => {
            // A cloud from before renewal ignores `ttl_secs` and does not echo
            // it: that claim holds 12 hours and there is nothing to renew.
            let renewed = match (holder_pid, answer["ttl_secs"].as_i64()) {
                (Some(pid), Some(_)) => renew::hold(zone_id, pid, &cloud.origin).is_ok(),
                _ => false,
            };
            Shared::Live { repo, renewed }
        }
        Err(r) if r.kind == Kind::TooOld && org_wide_fallback_allowed() => org_wide(patterns, mode),
        Err(r) => Shared::NotShared(r.message),
    }
}

/// The claim request. `ttl_secs` only when a holder will renew it, so the
/// body an old cloud sees is the one it always saw.
fn claim_body(
    repo: &str,
    patterns: &[String],
    mode: &str,
    label: Option<&str>,
    zone_id: &str,
    ttl_secs: Option<i64>,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "repo_full_name": repo,
        "patterns": patterns,
        "mode": mode,
        "zone_id": zone_id,
    });
    if let Some(l) = label {
        body["label"] = serde_json::json!(l);
    }
    if let Some(t) = ttl_secs {
        body["ttl_secs"] = serde_json::json!(t);
    }
    body
}

/// The old org-wide route is tried only where it always was: with sync on,
/// or for a repo routed to the cloud.
fn org_wide_fallback_allowed() -> bool {
    ConfigManager::load().sync_enabled || crate::cloud_zones::cloud_routed_for_current_repo()
}

fn org_wide(patterns: &[String], mode: &str) -> Shared {
    let mut claimed = 0;
    let mut first_error = None;
    for p in patterns {
        match crate::cloud_zones::claim_zone(p, mode) {
            Ok(_) => claimed += 1,
            Err(e) => {
                first_error.get_or_insert(e);
            }
        }
    }
    Shared::OrgWide { claimed, of: patterns.len(), first_error }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_claim_asks_for_a_hold_only_when_someone_will_renew_it() {
        let held = claim_body("o/r", &["src/**".into()], "block", Some("auth"), "zone-1", Some(CLAIM_TTL_SECS));
        assert_eq!(held["ttl_secs"], 900);
        assert_eq!(held["zone_id"], "zone-1");
        assert_eq!(held["label"], "auth");
        let fixed = claim_body("o/r", &["src/**".into()], "warn", None, "zone-2", None);
        assert!(fixed.get("ttl_secs").is_none(), "an old cloud sees the body it always saw");
        assert!(fixed.get("label").is_none());
    }

    #[test]
    fn each_outcome_reads_as_one_plain_line() {
        let live = Shared::Live { repo: "o/r".into(), renewed: true }.describe();
        assert!(live.contains("o/r") && live.contains("15 min"), "{live}");
        assert!(Shared::Live { repo: "o/r".into(), renewed: false }.describe().contains("12 h"));
        let wide = Shared::OrgWide { claimed: 1, of: 2, first_error: Some("HTTP 500".into()) }.describe();
        assert!(wide.contains("org-wide") && wide.contains("1/2") && wide.contains("HTTP 500"), "{wide}");
        assert_eq!(Shared::NotShared("x".into()).describe(), "not shared with the team: x");
    }

    /// Puts the process cwd back, even when an assertion panics.
    struct Back(std::path::PathBuf);
    impl Drop for Back {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.0);
        }
    }

    #[test]
    fn a_repo_without_an_origin_is_not_the_shared_local_bucket() {
        let _serial = crate::TEST_CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let (api, web) = (tmp.path().join("api"), tmp.path().join("web"));
        for root in [&api, &web] {
            std::fs::create_dir_all(root).unwrap();
            git2::Repository::init(root).unwrap();
        }
        let _back = Back(std::env::current_dir().unwrap());

        std::env::set_current_dir(&api).unwrap();
        let first = zone_repo();
        assert!(first.starts_with("local/api-"), "{first}");
        assert_eq!(zone_repo(), first, "the same name every time");
        std::env::set_current_dir(&web).unwrap();
        let other = zone_repo();
        assert!(other.starts_with("local/web-"), "{other}");
        assert_ne!(first, other, "two remote-less projects are two repos, not one `local`");

        let with_origin = tmp.path().join("svc");
        let repo = git2::Repository::init(&with_origin).unwrap();
        repo.remote("origin", "git@github.com:acme/svc.git").unwrap();
        std::env::set_current_dir(&with_origin).unwrap();
        assert_eq!(zone_repo(), "acme/svc", "a checkout with an origin keeps the name zones always had");
    }
}

//! What a cloud refusal on the zone routes means, said plainly.
//!
//! The old wording guessed from the status alone, and guessed wrong in the
//! cases people actually hit: every 401 and 403 said "sign in again", which
//! does nothing for a member the repo was never shared with, and every 404
//! said "this cloud doesn't serve that endpoint", which is also what a cloud
//! that does serve it answers for a repo you cannot see. The body says which
//! one it is, so it is read before anything is said.
//!
//! Each message starts `HTTP <code>`: the resident keys its once-per-route
//! answers on that prefix (`resident::zones::is_route_wide`).

/// Which refusal this is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// 401: the cloud does not know this sign-in.
    SignedOut,
    /// 403 `no_organization`: signed in, but in no team at all.
    NoTeam,
    /// Any other 403: the sign-in is no longer in the team it was made for,
    /// or the agent running this is not allowed to act for it.
    NotAllowed,
    /// 404 from a zone route that exists: the repo is not one this person may
    /// see (or, for a member, one the team does not have yet).
    NoRepoAccess,
    /// 404 from a release: nothing by that id is yours on the team board.
    NoSuchZone,
    /// No such route (404 with no answer of its own, or 405): the cloud is
    /// older than this CLI.
    TooOld,
    /// Anything else, with the cloud's own words when it gave some.
    Other,
}

/// A refusal: what it means and the sentence to show.
#[derive(Clone, Debug)]
pub(crate) struct Refused {
    pub kind: Kind,
    pub message: String,
}

/// What the cloud's JSON said, if it said anything.
fn said(body: &str) -> Option<serde_json::Value> {
    serde_json::from_str::<serde_json::Value>(body).ok().filter(|v| v.is_object())
}

/// Read a refusal from its status and body.
pub(crate) fn classify(status: u16, body: &str) -> Refused {
    let json = said(body);
    let field = |k: &str| json.as_ref().and_then(|v| v[k].as_str()).map(str::to_string);
    let error = field("error");
    let kind = match status {
        401 => Kind::SignedOut,
        403 if error.as_deref() == Some("no_organization") => Kind::NoTeam,
        403 => Kind::NotAllowed,
        404 if field("code").as_deref() == Some("no_repo_access") => Kind::NoRepoAccess,
        // A cloud from before `code` was sent says only this.
        404 if error.as_deref() == Some("no such repo") => Kind::NoRepoAccess,
        404 if json.as_ref().and_then(|v| v["deleted"].as_bool()) == Some(false) => Kind::NoSuchZone,
        // The router's own 404 carries no JSON; a zone route always answers with some.
        404 if json.is_none() => Kind::TooOld,
        405 => Kind::TooOld,
        _ => Kind::Other,
    };
    let why = match kind {
        Kind::SignedOut => "signed out: the cloud doesn't recognise this sign-in. `aura connect` signs in again".to_string(),
        Kind::NoTeam => "this sign-in isn't a member of any team on the cloud yet. Ask an owner to invite you".to_string(),
        Kind::NotAllowed => "the cloud refused this sign-in for its team: you may no longer be a member, \
             or the agent running this isn't allowed to act for you. `aura connect` signs in again if you changed teams"
            .to_string(),
        Kind::NoRepoAccess => "no access to this repo on the team: an org owner or admin has to share it with you \
             before you can claim zones in it"
            .to_string(),
        Kind::NoSuchZone => "no zone by that id on the team board".to_string(),
        Kind::TooOld => "this cloud is older than this CLI and has no repo-scoped zones; the zone holds on this machine only"
            .to_string(),
        Kind::Other => error.or_else(|| field("message")).unwrap_or_else(|| "the cloud refused the request".to_string()),
    };
    Refused { kind, message: format!("HTTP {status} — {why}") }
}

/// Turn a response into JSON, or into the sentence that says what went wrong.
///
/// Status first, then the body: `resp.json()` on its own reports a decode
/// failure for every non-2xx, which describes the wrong problem.
pub(crate) fn read(resp: reqwest::blocking::Response) -> Result<serde_json::Value, Refused> {
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().unwrap_or_default();
        return Err(classify(status.as_u16(), &body));
    }
    resp.json::<serde_json::Value>().map_err(|e| Refused {
        kind: Kind::Other,
        message: format!("Invalid response: {e}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(status: u16, body: &str) -> Kind {
        classify(status, body).kind
    }

    #[test]
    fn each_refusal_says_which_one_it_is() {
        assert_eq!(kind(401, ""), Kind::SignedOut);
        assert_eq!(kind(403, r#"{"error":"no_organization"}"#), Kind::NoTeam);
        assert_eq!(kind(403, ""), Kind::NotAllowed);
        assert_eq!(kind(404, r#"{"status":"error","error":"no such repo","code":"no_repo_access"}"#), Kind::NoRepoAccess);
        assert_eq!(kind(404, r#"{"status":"error","error":"no such repo"}"#), Kind::NoRepoAccess, "a cloud from before `code`");
        assert_eq!(kind(404, r#"{"status":"not_found","deleted":false,"id":"zone-1"}"#), Kind::NoSuchZone);
        assert_eq!(kind(404, ""), Kind::TooOld, "the router's own 404 has no body");
        assert_eq!(kind(404, "<html>not found</html>"), Kind::TooOld);
        assert_eq!(kind(405, ""), Kind::TooOld, "renew on a cloud that only deletes at that path");
        assert_eq!(kind(500, r#"{"error":"could not store the claim"}"#), Kind::Other);
    }

    #[test]
    fn the_message_keeps_the_status_first_and_the_clouds_words_when_unknown() {
        for status in [401u16, 403, 404, 405, 500] {
            let m = classify(status, "").message;
            assert!(m.starts_with(&format!("HTTP {status} — ")), "{m}");
        }
        assert_eq!(classify(500, r#"{"error":"could not store the claim"}"#).message, "HTTP 500 — could not store the claim");
        assert!(classify(404, r#"{"code":"no_repo_access"}"#).message.contains("owner or admin"));
        assert!(!classify(404, r#"{"code":"no_repo_access"}"#).message.contains("aura connect"),
            "a missing grant is not fixed by signing in again");
        assert!(classify(401, "").message.contains("aura connect"));
    }
}

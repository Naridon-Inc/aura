//! Zone answers kept warm, so an edit's zone check stops waiting on the network.
//!
//! Before every Edit and Write, a hook runs `aura live check --file <path>`,
//! and a `ZONE BLOCK` line in its output stops the edit. Answering it meant
//! asking the cloud each time: about half a second per edit when the cloud
//! answers, and the full ten-second timeout per edit when it does not.
//!
//! The resident keeps each answer for [`FRESH_FOR`] (30 seconds) and serves
//! it from memory until then. While a file is being worked on (asked about
//! within [`KEEP_WARM_FOR`]), the resident fetches its answer again in the
//! background once it is [`REFRESH_AFTER`] old, so an edit almost never waits
//! for the cloud. Nothing older than 30 seconds is ever served: a child that
//! finds only an older answer asks the cloud itself, exactly as before.
//!
//! Why 30 seconds. A zone is a person saying "I'm in this area, keep out",
//! claimed by hand and held for minutes to hours; the cost of the bound is
//! that a claim made this instant stops edits within 30 seconds instead of on
//! the next edit. That is the same delay the rest of the team already lives
//! with: the post-tool hook announces an agent's presence (`aura beat`) at
//! most once every 30 seconds. Even the old per-edit
//! check could not close the gap, since an edit that was checked a moment
//! before the claim landed went ahead anyway. A shorter bound would mean more
//! background requests for a race nobody can win; a longer one would let a
//! fresh claim be ignored for longer than a person takes to notice and say so.
//!
//! An answer that holds for a whole route rather than one file — the cloud
//! is unreachable, does not serve the endpoint, or refuses the token — is
//! kept once for the route, so every file shares it instead of each paying
//! for the same failure.
//!
//! The answers are keyed by a hash of the URL, the token and the TLS setting,
//! so a change of account or cloud never reuses an answer meant for another.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::report::{self, Report};

/// The oldest answer that is ever served.
pub(crate) const FRESH_FOR: Duration = Duration::from_secs(30);
/// Fetch a file's answer again in the background once it is this old.
const REFRESH_AFTER: Duration = Duration::from_secs(20);
/// Keep refreshing a file's answer until it has not been asked about for this long.
const KEEP_WARM_FOR: Duration = Duration::from_secs(120);
/// At most this many answers are kept.
const MAX_ENTRIES: usize = 256;
/// At most this many background fetches run at once.
pub(super) const MAX_REFRESHERS: usize = 2;

/// Everything a zone check sends: enough to repeat it in the background.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct ZoneRequest {
    pub url: String,
    pub token: String,
    pub accept_invalid_certs: bool,
}

/// What the cloud said, and when it was asked. The time is taken before the
/// request goes out, so an answer's age is never understated.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct Answer {
    pub asked_ms: u64,
    pub outcome: Result<Value, String>,
}

/// Answer a zone check: from memory when a fresh answer is there, otherwise
/// from the cloud. Outside a child of the resident this is always the cloud.
pub(crate) fn answer(request: &ZoneRequest) -> Result<Value, String> {
    if !report::is_open() {
        return crate::live_sync::send_zone_request(request);
    }
    let now = now_ms();
    let hit = STORE.lock().ok().and_then(|s| s.as_ref().and_then(|s| s.fresh(request, now)));
    if let Some((key, outcome)) = hit {
        report::queue(Report::ZoneAsked { key });
        return outcome;
    }
    let answer = fetch(request);
    let outcome = answer.outcome.clone();
    report::queue(Report::ZoneLearned { request: request.clone(), answer });
    outcome
}

/// Ask the cloud now.
pub(super) fn fetch(request: &ZoneRequest) -> Answer {
    let asked_ms = now_ms();
    Answer { asked_ms, outcome: crate::live_sync::send_zone_request(request) }
}

struct Entry {
    request: ZoneRequest,
    answer: Answer,
    last_used_ms: u64,
    refreshing: bool,
}

/// The resident's zone answers.
#[derive(Default)]
pub(super) struct Store {
    entries: HashMap<String, Entry>,
}

static STORE: Mutex<Option<Store>> = Mutex::new(None);

/// Give the resident (and so every child it forks) a store.
pub(super) fn init() {
    if let Ok(mut store) = STORE.lock() {
        *store = Some(Store::default());
    }
}

/// Run `f` on the resident's store.
pub(super) fn with_store<T>(f: impl FnOnce(&mut Store) -> T) -> Option<T> {
    STORE.lock().ok()?.as_mut().map(f)
}

impl Store {
    /// The newest answer younger than [`FRESH_FOR`] that covers `request`,
    /// with the key it is kept under.
    fn fresh(&self, request: &ZoneRequest, now: u64) -> Option<(String, Result<Value, String>)> {
        let keys = [exact_key(request), route_key(request)];
        keys.into_iter()
            .filter_map(|key| {
                let entry = self.entries.get(&key)?;
                is_fresh(&entry.answer, now).then_some((key, entry))
            })
            .max_by_key(|(_, entry)| entry.answer.asked_ms)
            .map(|(key, entry)| (key, entry.answer.outcome.clone()))
    }

    /// A child used the answer kept under `key`.
    pub(super) fn asked(&mut self, key: &str, now: u64) {
        if let Some(entry) = self.entries.get_mut(key) {
            entry.last_used_ms = entry.last_used_ms.max(now);
        }
    }

    /// Keep an answer. `used` is true when a command asked for it, false for a
    /// background refresh, which must not keep a file warm by itself.
    pub(super) fn learned(&mut self, request: ZoneRequest, answer: Answer, used: bool, now: u64) {
        let route = route_key(&request);
        let key = if is_route_wide(&answer.outcome) { route.clone() } else { exact_key(&request) };
        if answer.outcome.is_ok() {
            // The route works again: a failure it answered for everyone is over.
            if self.entries.get(&route).is_some_and(|e| e.answer.asked_ms <= answer.asked_ms) {
                self.entries.remove(&route);
            }
        }
        let last_used_ms = if used { now } else { 0 };
        match self.entries.get_mut(&key) {
            Some(entry) => {
                entry.refreshing = false;
                entry.last_used_ms = entry.last_used_ms.max(last_used_ms);
                if entry.answer.asked_ms <= answer.asked_ms {
                    entry.answer = answer;
                    entry.request = request;
                }
            }
            None => {
                if !used && key != route {
                    return;
                }
                self.entries.insert(key, Entry { request, answer, last_used_ms, refreshing: false });
                self.evict();
            }
        }
    }

    /// A background fetch for `key` ended without an answer.
    pub(super) fn refresh_failed(&mut self, key: &str) {
        if let Some(entry) = self.entries.get_mut(key) {
            entry.refreshing = false;
        }
    }

    /// Answers that are in use and getting old, up to `room` of them, marked
    /// as being refreshed.
    pub(super) fn due(&mut self, now: u64, room: usize) -> Vec<(String, ZoneRequest)> {
        let mut due: Vec<(&String, &mut Entry)> = self
            .entries
            .iter_mut()
            .filter(|(_, e)| {
                !e.refreshing
                    && now.saturating_sub(e.last_used_ms) < ms(KEEP_WARM_FOR)
                    && (now.saturating_sub(e.answer.asked_ms) >= ms(REFRESH_AFTER) || e.answer.asked_ms > now)
            })
            .collect();
        due.sort_by_key(|(_, e)| e.answer.asked_ms);
        due.into_iter()
            .take(room)
            .map(|(key, entry)| {
                entry.refreshing = true;
                (key.clone(), entry.request.clone())
            })
            .collect()
    }

    /// Drop answers that are too old to serve and no longer being kept warm.
    pub(super) fn prune(&mut self, now: u64) {
        self.entries.retain(|_, e| {
            e.refreshing || is_fresh(&e.answer, now) || now.saturating_sub(e.last_used_ms) < ms(KEEP_WARM_FOR)
        });
    }

    fn evict(&mut self) {
        while self.entries.len() > MAX_ENTRIES {
            let oldest = self.entries.iter().min_by_key(|(_, e)| e.last_used_ms).map(|(k, _)| k.clone());
            match oldest {
                Some(key) => self.entries.remove(&key),
                None => break,
            };
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

fn is_fresh(answer: &Answer, now: u64) -> bool {
    answer.asked_ms <= now && now - answer.asked_ms < ms(FRESH_FOR)
}

/// True for an answer that does not depend on which file was asked about.
fn is_route_wide(outcome: &Result<Value, String>) -> bool {
    match outcome {
        Ok(_) => false,
        Err(e) => {
            e.starts_with("Cloud unreachable")
                || e.starts_with("HTTP 404")
                || e.starts_with("HTTP 401")
                || e.starts_with("HTTP 403")
        }
    }
}

fn exact_key(request: &ZoneRequest) -> String {
    key_of(&request.url, request)
}

fn route_key(request: &ZoneRequest) -> String {
    let route = request.url.split('?').next().unwrap_or(&request.url);
    key_of(&format!("route:{route}"), request)
}

fn key_of(target: &str, request: &ZoneRequest) -> String {
    let mut h = Sha256::new();
    h.update(target.as_bytes());
    h.update([0]);
    h.update(request.token.as_bytes());
    h.update([0, request.accept_invalid_certs as u8]);
    hex::encode(h.finalize())
}

fn ms(d: Duration) -> u64 {
    d.as_millis() as u64
}

pub(super) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Built the way `live_sync` builds a real check, so these tests key and
    // share answers on the URL the resident is actually handed.
    fn request(file: &str) -> ZoneRequest {
        ZoneRequest {
            url: crate::live_sync::zone_check_url("https://cloud.example", "o/r", file),
            token: "t".into(),
            accept_invalid_certs: false,
        }
    }

    fn answer(asked_ms: u64, outcome: Result<Value, String>) -> Answer {
        Answer { asked_ms, outcome }
    }

    const T: u64 = 1_000_000;

    #[test]
    fn an_answer_is_served_until_it_is_thirty_seconds_old_and_never_after() {
        let mut store = Store::default();
        let claimed = json!({"conflicts": [{"username": "sam", "mode": "block"}]});
        store.learned(request("a.rs"), answer(T, Ok(claimed.clone())), true, T);
        assert_eq!(store.fresh(&request("a.rs"), T + 1).map(|h| h.1), Some(Ok(claimed.clone())));
        assert_eq!(store.fresh(&request("a.rs"), T + 29_999).map(|h| h.1), Some(Ok(claimed)));
        assert!(store.fresh(&request("a.rs"), T + 30_000).is_none());
        assert!(store.fresh(&request("b.rs"), T + 1).is_none(), "another file is another answer");
    }

    #[test]
    fn a_clock_that_moved_back_never_makes_an_answer_fresh() {
        let mut store = Store::default();
        store.learned(request("a.rs"), answer(T, Ok(json!({}))), true, T);
        assert!(store.fresh(&request("a.rs"), T - 1).is_none());
    }

    #[test]
    fn another_token_or_tls_setting_never_reuses_an_answer() {
        let mut store = Store::default();
        store.learned(request("a.rs"), answer(T, Ok(json!({}))), true, T);
        let mut other = request("a.rs");
        other.token = "someone-else".into();
        assert!(store.fresh(&other, T + 1).is_none());
        let mut other = request("a.rs");
        other.accept_invalid_certs = true;
        assert!(store.fresh(&other, T + 1).is_none());
    }

    #[test]
    fn a_route_wide_failure_answers_every_file_until_the_route_works_again() {
        let mut store = Store::default();
        let missing = Err("HTTP 404 — this cloud doesn't serve that endpoint".to_string());
        store.learned(request("a.rs"), answer(T, missing.clone()), true, T);
        assert_eq!(store.fresh(&request("b.rs"), T + 5).map(|h| h.1), Some(missing.clone()));
        // A file whose name has to be encoded is still on the same route.
        assert_eq!(store.fresh(&request("src/a b&c?.rs"), T + 5).map(|h| h.1), Some(missing));

        store.learned(request("c.rs"), answer(T + 10, Ok(json!({"conflicts": []}))), true, T + 10);
        assert!(store.fresh(&request("b.rs"), T + 11).is_none(), "the route's failure is over");
        assert_eq!(store.fresh(&request("c.rs"), T + 11).map(|h| h.1), Some(Ok(json!({"conflicts": []}))));
    }

    #[test]
    fn a_file_specific_failure_is_not_shared() {
        let mut store = Store::default();
        store.learned(request("a.rs"), answer(T, Err("HTTP 500".into())), true, T);
        assert!(store.fresh(&request("b.rs"), T + 1).is_none());
        assert!(store.fresh(&request("a.rs"), T + 1).is_some());
    }

    #[test]
    fn answers_in_use_are_refreshed_and_idle_ones_are_let_go() {
        let mut store = Store::default();
        store.learned(request("a.rs"), answer(T, Ok(json!({}))), true, T);
        assert!(store.due(T + 19_000, 2).is_empty(), "not old enough yet");
        let due = store.due(T + 20_000, 2);
        assert_eq!(due.len(), 1);
        assert!(store.due(T + 21_000, 2).is_empty(), "already being refreshed");

        store.learned(due[0].1.clone(), answer(T + 21_000, Ok(json!({"conflicts": []}))), false, T + 21_000);
        assert_eq!(store.fresh(&request("a.rs"), T + 40_000).map(|h| h.1), Some(Ok(json!({"conflicts": []}))));

        // Nobody asks again: refreshing stops once the file goes cold.
        assert!(store.due(T + 121_000, 2).is_empty());
        store.prune(T + 121_000);
        assert_eq!(store.len(), 0);
    }

    #[test]
    fn a_background_answer_never_creates_an_entry_nobody_asked_for() {
        let mut store = Store::default();
        store.learned(request("a.rs"), answer(T, Ok(json!({}))), false, T);
        assert_eq!(store.len(), 0);
    }

    #[test]
    fn the_store_never_holds_more_than_its_bound() {
        let mut store = Store::default();
        for i in 0..(MAX_ENTRIES as u64 + 40) {
            store.learned(request(&format!("f{i}.rs")), answer(T + i, Ok(json!({}))), true, T + i);
        }
        assert_eq!(store.len(), MAX_ENTRIES);
        assert!(store.fresh(&request("f0.rs"), T + 300).is_none(), "the least recently used went first");
        assert!(store.fresh(&request(&format!("f{}.rs", MAX_ENTRIES + 39)), T + 300).is_some());
    }
}

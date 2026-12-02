//! Keeping a short-held team zone held while the process that claimed it runs.
//!
//! A claim with a holder is a *lease*: one small file per zone on this
//! machine (`<run dir>/zone-leases/<zone id>.json`) naming the zone, the pid
//! whose life it lasts, the cloud it was shared with, and the zones directory
//! its local copy lives in. Every renewal pass asks the cloud to extend each
//! lease whose holder is still running and whose local zone still exists, and
//! drops the rest. When an agent crashes or the laptop goes away, nobody
//! renews its zone and the team copy lapses within one hold
//! ([`super::CLAIM_TTL_SECS`]).
//!
//! Who renews:
//! * every MCP server, from a thread started when it starts
//!   ([`keep_alive_in_background`]) — the agent's own process, whatever the
//!   agent is;
//! * `aura beat`, which the post-tool hook already runs in the background.
//!
//! At most one pass a minute reaches the network ([`RENEW_EVERY_SECS`], one
//! stamp per machine), a pass with no leases sends nothing, and nothing here
//! ever prints: a heartbeat that complained when the laptop is offline would
//! be a reason to switch the hook off.
//!
//! A short hold is only ever asked for when a renewer is known to be running
//! for the holder ([`renews`]): each MCP server marks itself, so a terminal
//! claim made inside an agent session is short-held only when that session's
//! process is an MCP server of this build. Anything else keeps the 12 hours
//! a claim always had, rather than lapsing under a session nobody renews.
//!
//! A cloud without the renew route answers 404 or 405. Its claims hold for
//! the 12 hours it gives every claim, so there is nothing to renew: the pass
//! stops asking for [`UNSUPPORTED_BACKOFF_SECS`] and the claim is unaffected.
//!
//! Kept outside `.aura/` on purpose: a pid means something on this machine
//! only, and `.aura/` travels with the repo.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::refusal::Kind;
use super::{Cloud, CLAIM_TTL_SECS};

/// The most often a renewal pass reaches the network.
pub(crate) const RENEW_EVERY_SECS: u64 = 60;
/// How long to stop asking a cloud that has no renew route.
pub(crate) const UNSUPPORTED_BACKOFF_SECS: u64 = 3600;
/// A renewer that has not marked itself for this long is not counted on.
const RENEWER_FRESH_SECS: u64 = 3 * RENEW_EVERY_SECS;

const RENEWED_STAMP: &str = ".renewed";
const UNSUPPORTED_STAMP: &str = ".unsupported";
const RENEWERS: &str = "renewers";

/// One zone held while `pid` runs.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct Lease {
    pub zone_id: String,
    pub pid: u32,
    /// The cloud it was shared with: renewed there and nowhere else.
    pub origin: String,
    /// The directory the local zone file sits in: the lease ends with it.
    pub zones_dir: String,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// `$AURA_RUN_DIR/zone-leases`, else `~/.aura/run/zone-leases`.
fn leases_dir() -> Option<PathBuf> {
    let run = match std::env::var_os("AURA_RUN_DIR").filter(|d| Path::new(d).is_absolute()) {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME").filter(|h| !h.is_empty())?).join(".aura").join("run"),
    };
    Some(run.join("zone-leases"))
}

/// A zone id as a file name. Local ids are `zone-<hex>`; anything else is
/// refused rather than allowed to name a path.
fn lease_file(dir: &Path, zone_id: &str) -> Option<PathBuf> {
    let plain = !zone_id.is_empty()
        && zone_id.len() <= 128
        && zone_id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    plain.then(|| dir.join(format!("{zone_id}.json")))
}

/// Hold `zone_id`, shared with `origin`, on the team board while `pid` runs.
pub(crate) fn hold(zone_id: &str, pid: u32, origin: &str) -> Result<(), String> {
    let dir = leases_dir().ok_or("no home directory for the zone lease")?;
    hold_in(&dir, zone_id, pid, origin, &crate::sentinel::SentinelManager::zones_dir())
}

fn hold_in(dir: &Path, zone_id: &str, pid: u32, origin: &str, zones_dir: &str) -> Result<(), String> {
    let path = lease_file(dir, zone_id).ok_or("a zone id that cannot name a lease")?;
    std::fs::create_dir_all(dir).map_err(|e| format!("zone lease: {e}"))?;
    let zones_dir = std::fs::canonicalize(zones_dir)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| zones_dir.to_string());
    let lease = Lease { zone_id: zone_id.to_string(), pid, origin: origin.to_string(), zones_dir };
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(&lease).unwrap_or_default()).map_err(|e| format!("zone lease: {e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("zone lease: {e}"))
}

fn leases_in(dir: &Path) -> Vec<(PathBuf, Lease)> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| {
            let lease = serde_json::from_slice::<Lease>(&std::fs::read(&p).ok()?).ok()?;
            Some((p, lease))
        })
        .collect()
}

/// Split leases into those still held and the files of those that ended: a
/// lease ends when its holder stopped or its local zone was released.
fn sort_leases(
    leases: Vec<(PathBuf, Lease)>,
    running: impl Fn(u32) -> bool,
) -> (Vec<Lease>, Vec<PathBuf>) {
    let mut held = Vec::new();
    let mut ended = Vec::new();
    for (path, lease) in leases {
        let zone_left = Path::new(&lease.zones_dir).join(format!("{}.json", lease.zone_id)).exists();
        if zone_left && running(lease.pid) {
            held.push(lease);
        } else {
            ended.push(path);
        }
    }
    held.sort_by(|a, b| a.zone_id.cmp(&b.zone_id));
    (held, ended)
}

/// The ids to renew on `origin`: a lease shared elsewhere is left for a pass
/// pointed there.
fn ids_for(held: &[Lease], origin: &str) -> Vec<String> {
    held.iter().filter(|l| l.origin == origin).map(|l| l.zone_id.clone()).collect()
}

fn stamp(path: &Path) -> u64 {
    std::fs::read_to_string(path).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0)
}

fn set_stamp(path: &Path, at: u64) {
    let _ = std::fs::write(path, at.to_string());
}

/// Whether a pass may reach the network now, claiming the slot if so.
fn take_slot(dir: &Path, at: u64) -> bool {
    // A stamp of 0 is "never": missing, unreadable, or not yet written.
    let within = |name: &str, secs: u64| {
        let last = stamp(&dir.join(name));
        last != 0 && at.saturating_sub(last) < secs
    };
    if within(UNSUPPORTED_STAMP, UNSUPPORTED_BACKOFF_SECS) || within(RENEWED_STAMP, RENEW_EVERY_SECS) {
        return false;
    }
    set_stamp(&dir.join(RENEWED_STAMP), at);
    true
}

/// Whether `pid` renews leases: it marked itself recently and still runs.
pub(crate) fn renews(pid: u32) -> bool {
    leases_dir().is_some_and(|d| marked_in(&d, pid, now())) && crate::sentinel::SentinelManager::is_pid_alive(pid)
}

fn marked_in(dir: &Path, pid: u32, at: u64) -> bool {
    let marked = stamp(&dir.join(RENEWERS).join(pid.to_string()));
    marked != 0 && at.saturating_sub(marked) <= RENEWER_FRESH_SECS
}

fn mark_in(dir: &Path, pid: u32, at: u64) {
    let renewers = dir.join(RENEWERS);
    if std::fs::create_dir_all(&renewers).is_ok() {
        set_stamp(&renewers.join(pid.to_string()), at);
    }
}

/// Drop the marks of renewers that have stopped.
fn sweep_renewers(dir: &Path, running: impl Fn(u32) -> bool) {
    let Ok(entries) = std::fs::read_dir(dir.join(RENEWERS)) else { return };
    for entry in entries.flatten() {
        let gone = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()).is_none_or(|pid| !running(pid));
        if gone {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// What one pass did.
#[derive(Debug, PartialEq)]
pub(crate) enum Pass {
    /// Nothing is held here.
    Idle,
    /// Too soon after the last pass, or the cloud has no renew route.
    Waiting,
    /// Asked the cloud; how many it renewed of how many asked.
    Renewed { renewed: usize, asked: usize },
    /// The cloud could not be asked or refused; the next pass tries again.
    Failed,
}

/// One renewal pass. Silent; never more than one network request.
pub(crate) fn heartbeat() -> Pass {
    let Some(dir) = leases_dir() else { return Pass::Idle };
    let alive = crate::sentinel::SentinelManager::is_pid_alive;
    let (held, ended) = sort_leases(leases_in(&dir), alive);
    for path in ended {
        let _ = std::fs::remove_file(path);
    }
    if held.is_empty() {
        return Pass::Idle;
    }
    let Ok(cloud) = Cloud::from_config() else { return Pass::Failed };
    let ids = ids_for(&held, &cloud.origin);
    if ids.is_empty() {
        return Pass::Idle;
    }
    if !take_slot(&dir, now()) {
        return Pass::Waiting;
    }
    let body = serde_json::json!({ "zone_ids": ids, "ttl_secs": CLAIM_TTL_SECS });
    match cloud.post("/renew", &body) {
        Ok(answer) => {
            // Not on the board any more — released by an admin, or lapsed
            // past the cloud's grace while this machine slept. Asking again
            // will not bring it back; a new claim will.
            for id in answer["missing"].as_array().into_iter().flatten().filter_map(|v| v.as_str()) {
                if let Some(path) = lease_file(&dir, id) {
                    let _ = std::fs::remove_file(path);
                }
            }
            let renewed = answer["renewed"].as_array().map(Vec::len).unwrap_or(0);
            Pass::Renewed { renewed, asked: ids.len() }
        }
        Err(r) if r.kind == Kind::TooOld => {
            set_stamp(&dir.join(UNSUPPORTED_STAMP), now());
            Pass::Waiting
        }
        Err(_) => Pass::Failed,
    }
}

static KEEPING_ALIVE: AtomicBool = AtomicBool::new(false);

/// Mark this process as a renewer and renew this machine's leases once a
/// minute for as long as it runs. For the MCP server, which lives exactly as
/// long as the agent it serves. Starting it twice starts one thread.
///
/// The mark is written before this returns, so a claim made straight after
/// can already count on it.
pub(crate) fn keep_alive_in_background() {
    if KEEPING_ALIVE.swap(true, Ordering::SeqCst) {
        return;
    }
    let me = std::process::id();
    if let Some(dir) = leases_dir() {
        mark_in(&dir, me, now());
    }
    let spawned = std::thread::Builder::new().name("aura-zone-renew".into()).spawn(move || loop {
        std::thread::sleep(Duration::from_secs(RENEW_EVERY_SECS));
        if let Some(dir) = leases_dir() {
            mark_in(&dir, me, now());
            sweep_renewers(&dir, crate::sentinel::SentinelManager::is_pid_alive);
        }
        let _ = heartbeat();
    });
    if spawned.is_err() {
        KEEPING_ALIVE.store(false, Ordering::SeqCst);
        if let Some(dir) = leases_dir() {
            let _ = std::fs::remove_file(dir.join(RENEWERS).join(me.to_string()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone_file(dir: &Path, id: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(format!("{id}.json")), "{}").unwrap();
    }

    #[test]
    fn a_lease_lasts_while_its_holder_runs_and_its_zone_is_there() {
        let tmp = tempfile::tempdir().unwrap();
        let (leases, zones) = (tmp.path().join("leases"), tmp.path().join("zones"));
        let zones_s = zones.to_string_lossy().to_string();
        for id in ["zone-a", "zone-b", "zone-c", "zone-d"] {
            zone_file(&zones, id);
        }
        hold_in(&leases, "zone-a", 100, "https://one", &zones_s).unwrap();
        hold_in(&leases, "zone-b", 200, "https://one", &zones_s).unwrap();
        hold_in(&leases, "zone-c", 100, "https://one", &zones_s).unwrap();
        hold_in(&leases, "zone-d", 100, "https://two", &zones_s).unwrap();
        std::fs::remove_file(zones.join("zone-c.json")).unwrap();

        let (held, ended) = sort_leases(leases_in(&leases), |pid| pid == 100);
        assert_eq!(ids_for(&held, "https://one"), vec!["zone-a".to_string()], "a running holder's zone still claimed");
        assert_eq!(ids_for(&held, "https://two"), vec!["zone-d".to_string()], "each renewed on its own cloud");
        let mut ended: Vec<String> = ended.iter().map(|p| p.file_name().unwrap().to_string_lossy().to_string()).collect();
        ended.sort();
        assert_eq!(ended, vec!["zone-b.json", "zone-c.json"], "a stopped holder, a released zone");
    }

    #[test]
    fn a_lease_never_names_a_path() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(hold_in(tmp.path(), "../escape", 1, "https://c", "/x").is_err());
        assert!(hold_in(tmp.path(), "", 1, "https://c", "/x").is_err());
        assert!(lease_file(tmp.path(), "zone-1a2b").is_some());
    }

    #[test]
    fn at_most_one_pass_a_minute_and_none_for_an_hour_on_a_cloud_without_renewal() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert!(take_slot(dir, 1_000), "a first pass goes");
        assert!(!take_slot(dir, 1_030), "thirty seconds later it waits");
        assert!(take_slot(dir, 1_061), "a minute later it goes again");
        set_stamp(&dir.join(UNSUPPORTED_STAMP), 2_000);
        assert!(!take_slot(dir, 2_100));
        assert!(!take_slot(dir, 2_000 + UNSUPPORTED_BACKOFF_SECS - 1));
        assert!(take_slot(dir, 2_000 + UNSUPPORTED_BACKOFF_SECS), "and asks again after the back-off");
    }

    #[test]
    fn a_renewer_is_counted_on_only_while_it_keeps_marking_itself() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert!(!marked_in(dir, 42, 1_000), "never marked");
        mark_in(dir, 42, 1_000);
        assert!(marked_in(dir, 42, 1_000 + RENEWER_FRESH_SECS));
        assert!(!marked_in(dir, 42, 1_001 + RENEWER_FRESH_SECS), "a mark it stopped refreshing");
        mark_in(dir, 43, 1_000);
        sweep_renewers(dir, |pid| pid == 43);
        assert!(!dir.join(RENEWERS).join("42").exists(), "a stopped renewer's mark goes");
        assert!(dir.join(RENEWERS).join("43").exists());
    }
}

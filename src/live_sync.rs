use crate::config::ConfigManager;
use crate::live_events::{LiveEvent, LiveEventBuffer, current_branch, repo_name, git_user};
use colored::Colorize;
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// Cloud base URL for live-sync transports. `AURA_CLOUD_URL` beats the
/// stored config — the precedence `runner.rs` and `push_credential.rs`
/// already use — so a staging stack or a test can point every transport at
/// its own server without rewriting the user's real config. (WRK-03: this
/// is also what makes the failure paths honestly testable.)
pub fn cloud_base_url(configured: Option<String>) -> String {
    std::env::var("AURA_CLOUD_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or(configured)
        .unwrap_or_else(|| "https://auravcs.com".to_string())
}

/// Build a reqwest client that respects the accept_self_signed config for mothership TLS.
fn build_cloud_client() -> reqwest::blocking::Client {
    cloud_client(ConfigManager::load().accept_self_signed)
}

pub(crate) fn cloud_client(accept_invalid_certs: bool) -> reqwest::blocking::Client {
    let mut builder = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10));
    if accept_invalid_certs {
        builder = builder.danger_accept_invalid_certs(true);
    }
    builder.build().unwrap_or_else(|_| reqwest::blocking::Client::new())
}

// ─── Probe cache ───────────────────────────────────────────────────────────
// `aura status` is the first thing every agent runs and the first thing the
// app renders. Everything local in it finishes in about 5ms; the mothership
// presence probe is a full network round trip, and it measured 1517ms of a
// 1550ms run. Nothing about "is the mothership reachable" changes between two
// status calls a second apart, so the answer is written to disk under the repo
// and cloud URL it was taken for, and reused for a few seconds.
//
// Two TTLs, because the two answers are not equally safe to hold on to.
// Reporting "online" a few seconds late costs nothing. Reporting "offline" a
// few seconds late hides exactly the transition someone is waiting on — the
// network coming back — so a failure is held for much less time, even though
// recomputing a failure is the expensive direction (it costs the timeout, not
// a round trip).

const PROBE_TTL_MS: u64 = 20_000;
const PROBE_MISS_TTL_MS: u64 = 5_000;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// A probe answer read back off disk, with how old it turned out to be.
struct Cached {
    value: serde_json::Value,
    ok: bool,
    age_ms: u64,
}

/// Small on-disk TTL cache for network probes. One file per key, because
/// several agents run `aura status` against the same home directory at once
/// and a single shared map would be a read-modify-write race. Writes land on a
/// temp file and rename, so a reader never sees half an entry.
struct ProbeCache {
    /// `None` disables the cache entirely — no reads, no writes.
    dir: Option<std::path::PathBuf>,
}

impl ProbeCache {
    fn global() -> Self {
        if std::env::var("AURA_NO_PROBE_CACHE").is_ok() {
            return ProbeCache { dir: None };
        }
        let home = std::env::var("HOME").ok()
            .or_else(|| std::env::var("USERPROFILE").ok());
        ProbeCache {
            dir: home.map(|h| std::path::PathBuf::from(h).join(".aura").join("cache")),
        }
    }

    fn path(&self, key: &str) -> Option<std::path::PathBuf> {
        // Keys carry a repo name, a branch and a URL, none of which are safe
        // as a file name. Hash them — FNV-1a written out by hand rather than
        // std's DefaultHasher, which makes no promise that the same input
        // hashes the same way in a later release. This cache has to be
        // readable by the binary that wrote it *and* by the next one.
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in key.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        self.dir.as_ref().map(|d| d.join(format!("probe-{:016x}.json", h)))
    }

    fn get(&self, key: &str, ttl_ms: u64, miss_ttl_ms: u64) -> Option<Cached> {
        let path = self.path(key)?;
        let raw = std::fs::read_to_string(&path).ok()?;
        let entry: serde_json::Value = serde_json::from_str(&raw).ok()?;
        let at_ms = entry["at_ms"].as_u64()?;
        let ok = entry["ok"].as_bool()?;
        // `checked_sub` and not a subtraction: an entry stamped in the future
        // — a clock stepped by NTP, a laptop resumed from sleep — would
        // otherwise look fresh forever.
        let age_ms = now_ms().checked_sub(at_ms)?;
        if age_ms >= if ok { ttl_ms } else { miss_ttl_ms } {
            return None;
        }
        Some(Cached { value: entry.get("value")?.clone(), ok, age_ms })
    }

    fn put(&self, key: &str, ok: bool, value: serde_json::Value) {
        self.put_at(key, now_ms(), ok, value);
    }

    fn put_at(&self, key: &str, at_ms: u64, ok: bool, value: serde_json::Value) {
        let path = match self.path(key) { Some(p) => p, None => return };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let body = match serde_json::to_string(&json!({ "at_ms": at_ms, "ok": ok, "value": value })) {
            Ok(b) => b,
            Err(_) => return,
        };
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        if std::fs::write(&tmp, body).is_ok() && std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// The mothership URL and token, or `None` when this machine was never
/// pointed at one. Callers use the `None` to stay silent rather than to
/// report "offline" — never configured is not the same as unreachable.
fn mothership_target() -> Option<(String, String)> {
    let config = ConfigManager::load();
    let token = crate::cloud_endpoint::token(config.cloud_api_token.as_deref())?;
    let url = crate::cloud_endpoint::origin(config.cloud_url.as_deref())?;
    Some((url, token))
}

/// Manages the daemon-to-cloud sync loop.
/// Batches local events every SYNC_INTERVAL and POSTs to Aura Cloud.
/// Sends heartbeats every HEARTBEAT_INTERVAL to maintain presence.
pub struct LiveSyncWorker {
    cloud_url: String,
    cloud_token: String,
    repo: String,
    branch: String,
    user: String,
    client: reqwest::blocking::Client,
    running: Arc<AtomicBool>,
}

const SYNC_INTERVAL_SECS: u64 = 5;
const HEARTBEAT_INTERVAL_SECS: u64 = 30;

impl LiveSyncWorker {
    /// Try to create a sync worker. Returns None if no cloud token is configured.
    pub fn new(running: Arc<AtomicBool>) -> Option<Self> {
        let config = ConfigManager::load();
        let token = crate::cloud_endpoint::token(config.cloud_api_token.as_deref())?;

        let cloud_url = crate::cloud_endpoint::origin_or(config.cloud_url.as_deref(), "https://auravcs.com")
            .trim_end_matches('/')
            .to_string();

        Some(Self {
            cloud_url,
            cloud_token: token,
            repo: repo_name(),
            branch: current_branch(),
            user: git_user(),
            client: {
                let mut builder = reqwest::blocking::Client::builder()
                    .timeout(Duration::from_secs(10));
                if config.accept_self_signed {
                    builder = builder.danger_accept_invalid_certs(true);
                }
                builder.build().unwrap_or_else(|_| reqwest::blocking::Client::new())
            },
            running,
        })
    }

    /// Start the sync loop in a background thread. Returns the join handle.
    ///
    /// Also spawns the WS client thread (W2.1b) — it runs independently
    /// and fails closed (HTTP polling here still works if the WS connect
    /// cannot be established).
    pub fn start(self) -> thread::JoinHandle<()> {
        let _ = crate::live_ws::spawn(
            self.cloud_url.clone(),
            self.cloud_token.clone(),
            self.running.clone(),
        );
        // Spawn the whole-file CRDT daemon whenever CRDT is the writer for this
        // repo (cloud-routed, or Go Live turned it on) — not only when
        // cloud-routed. While it runs it owns the bytes; the function-body pull
        // below demotes itself to detection-only on the same predicate.
        if crate::crdt_daemon::live_crdt_enabled() {
            let _ = crate::crdt_daemon::spawn(self.running.clone());
        }
        thread::spawn(move || {
            self.run_loop();
        })
    }

    fn run_loop(&self) {
        let mut ticks_since_heartbeat: u64 = 0;

        while self.running.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_secs(SYNC_INTERVAL_SECS));

            if !self.running.load(Ordering::Relaxed) {
                break;
            }

            // Drain and sync events (PUSH)
            let events = LiveEventBuffer::drain();
            if !events.is_empty() {
                self.sync_events(&events);
            }

            // Retry any outbox entries queued from prior failures
            self.drain_outbox();

            // Auto-pull teammate changes (PULL) — the "Google Docs" half
            self.try_auto_pull();

            // Heartbeat every HEARTBEAT_INTERVAL
            ticks_since_heartbeat += SYNC_INTERVAL_SECS;
            if ticks_since_heartbeat >= HEARTBEAT_INTERVAL_SECS {
                self.send_heartbeat();
                ticks_since_heartbeat = 0;
            }
        }

        // Final drain on shutdown — in-memory buffer first, then outbox.
        let remaining = LiveEventBuffer::drain();
        if !remaining.is_empty() {
            self.sync_events(&remaining);
        }
        self.drain_outbox();
    }

    fn sync_events(&self, events: &[LiveEvent]) {
        // Pull the most recent prose intent (if any) from .aura/intent_log.jsonl
        // and attach it as the rationale for any change that doesn't have one
        // yet. Without this fallback, dashboard "Intent Log" rows fall back
        // to AST-diff summaries ("1 added: foo in bar.rs") even though the
        // agent logged full prose via `aura_log_intent`.
        let latest_prose = read_latest_intent_prose(30 * 60); // 30min window
        let event_data: Vec<serde_json::Value> = events.iter().map(|e| {
            json!({
                "event_id": e.event_id,
                "branch": e.branch,
                "file_path": e.file_path,
                "changes": e.changes.iter().map(|c| {
                    let (rationale, summary) = event_text(e, c, latest_prose.as_deref());
                    json!({
                        "name": c.name,
                        "kind": c.kind,
                        "change_type": c.change_type,
                        "old_hash": c.old_hash,
                        "new_hash": c.new_hash,
                        "dependencies": c.dependencies,
                        "rationale": rationale,
                        "summary": summary,
                    })
                }).collect::<Vec<_>>(),
            })
        }).collect();

        let payload = json!({
            "repo_full_name": self.repo,
            "events": event_data,
        });

        let url = format!("{}/api/v1/live/events", self.cloud_url);

        match self.client.post(&url)
            .header("Authorization", format!("Bearer {}", self.cloud_token))
            .json(&payload)
            .send()
        {
            Ok(resp) if resp.status().is_success() => {
                println!("  {} Synced {} events to Aura Cloud", "☁".cyan(), events.len());
            }
            Ok(resp) => {
                let status = resp.status();
                if status.is_client_error() {
                    println!("  {} Cloud rejected events ({}), dropping (4xx poison)",
                        "⚠".yellow(), status);
                } else {
                    println!("  {} Cloud sync failed ({}), queued to outbox",
                        "⚠".yellow(), status);
                    let _ = crate::outbox::enqueue(
                        crate::outbox::OutboxKind::Event,
                        payload.clone(),
                    );
                }
            }
            Err(e) => {
                println!("  {} Cloud unreachable ({}), queued to outbox",
                    "⚠".yellow(), e);
                let _ = crate::outbox::enqueue(
                    crate::outbox::OutboxKind::Event,
                    payload.clone(),
                );
            }
        }
    }

    /// Drain the file-backed outbox and retry each payload against the cloud.
    /// 2xx → ack; 4xx → drop (poison); 5xx/network → leave queued.
    fn drain_outbox(&self) {
        let entries = crate::outbox::drain(None);
        if entries.is_empty() {
            return;
        }
        for loaded in entries {
            // Respect per-entry retry backoff: an entry that keeps failing
            // (down cloud, persistent 5xx, or a kind with no endpoint yet)
            // waits progressively longer between retries instead of being
            // re-POSTed every 5s. Nothing is dropped — it resumes the moment
            // the cloud recovers. Explicit `aura` drains skip this gate.
            if crate::outbox::is_backing_off(&loaded.entry) {
                continue;
            }
            let kind = match crate::outbox::OutboxKind::from_str(&loaded.entry.kind) {
                Some(k) => k,
                None => continue,
            };
            let url = match kind {
                crate::outbox::OutboxKind::Event =>
                    format!("{}/api/v1/live/events", self.cloud_url),
                crate::outbox::OutboxKind::Message =>
                    format!("{}/api/v1/live/messages", self.cloud_url),
                crate::outbox::OutboxKind::SyncPush =>
                    format!("{}/api/v1/live/sync/push", self.cloud_url),
                crate::outbox::OutboxKind::Impact =>
                    format!("{}/api/v1/live/impacts", self.cloud_url),
                crate::outbox::OutboxKind::Intent =>
                    format!("{}/api/v1/live/intents", self.cloud_url),
                // Kinds without a stable v1 endpoint yet — leave queued for
                // later waves (W2+) to handle.
                _ => continue,
            };
            let Some(body) = crate::outbox::sendable_body(&loaded.entry) else {
                continue; // held, and silent: this runs every few seconds
            };
            match self.client.post(&url)
                .header("Authorization", format!("Bearer {}", self.cloud_token))
                .json(&body)
                .send()
            {
                Ok(resp) if resp.status().is_success() => {
                    let _ = crate::outbox::ack(&loaded.path);
                }
                Ok(resp) if resp.status().is_client_error() => {
                    // Poison pill — drop so it doesn't block the queue.
                    let _ = crate::outbox::ack(&loaded.path);
                    println!("  {} Outbox entry rejected ({}), dropped",
                        "⚠".yellow(), resp.status());
                }
                _ => {
                    // 5xx / network — leave queued, bump attempt count.
                    let _ = crate::outbox::bump_attempt(&loaded.path);
                }
            }
        }
    }

    fn send_heartbeat(&self) {
        let payload = json!({
            "repo_full_name": self.repo,
            "branch": current_branch(), // Re-read in case branch changed
        });

        let url = format!("{}/api/v1/live/heartbeat", self.cloud_url);

        match self.client.post(&url)
            .header("Authorization", format!("Bearer {}", self.cloud_token))
            .json(&payload)
            .send()
        {
            Ok(resp) if resp.status().is_success() => {
                // Parse pending impacts + unread messages from heartbeat response
                if let Ok(data) = resp.json::<serde_json::Value>() {
                    let marker_dir = std::path::Path::new(".aura/live");
                    let _ = std::fs::create_dir_all(marker_dir);

                    // Impact alerts marker
                    let pending = data["pending_impacts"].as_u64().unwrap_or(0);
                    let impact_marker = marker_dir.join("impacts_pending");
                    if pending > 0 {
                        let _ = std::fs::write(&impact_marker, pending.to_string());
                    } else if impact_marker.exists() {
                        let _ = std::fs::remove_file(&impact_marker);
                    }

                    // Unread messages marker
                    let unread = data["unread_messages"].as_u64().unwrap_or(0);
                    let msg_marker = marker_dir.join("unread_messages");
                    if unread > 0 {
                        let _ = std::fs::write(&msg_marker, unread.to_string());
                        // Auto-responder: spawn `claude -p` if enabled, cooldown clear, daily cap not hit
                        crate::responder::maybe_spawn(unread, &self.repo);
                    } else if msg_marker.exists() {
                        let _ = std::fs::remove_file(&msg_marker);
                    }

                    // Sync pending marker
                    let sync_pending = data["sync_pending"].as_u64().unwrap_or(0);
                    let sync_marker = marker_dir.join("sync_pending");
                    if sync_pending > 0 {
                        let _ = std::fs::write(&sync_marker, sync_pending.to_string());
                    } else if sync_marker.exists() {
                        let _ = std::fs::remove_file(&sync_marker);
                    }
                }
            }
            _ => {
                // Heartbeat failures are non-critical, just log
                println!("  {} Heartbeat failed, will retry", "⚠".yellow());
            }
        }
    }

    /// Auto-pull teammate changes every sync cycle.
    /// Safe functions (not locally modified) are applied immediately.
    /// Dirty functions (locally modified in last 30s) are queued for manual pull.
    fn try_auto_pull(&self) {
        use crate::live_events::DirtyTracker;

        // Pull from mothership
        let functions = match pull_function_bodies() {
            Ok(resp) => {
                match resp["functions"].as_array() {
                    Some(f) if !f.is_empty() => f.clone(),
                    _ => return, // Nothing to pull
                }
            }
            Err(_) => return, // Network error — silent, will retry next cycle
        };

        // Capture the ancestor hashes BEFORE overwriting the cache with the
        // freshly pulled ones — this is the common base a divergence forked
        // from, recorded on any conflict below.
        let parent_hash_cache = load_parent_hash_cache();
        // W3: refresh parent_hash cache for next push.
        update_parent_hash_cache_from_pull(&functions);

        let mut safe_functions = Vec::new();
        let mut queued_count = 0u64;

        for func in &functions {
            let file_path = func["file_path"].as_str().unwrap_or("");
            let function_name = func["function_name"].as_str().unwrap_or("");
            let pushed_by = func["pushed_by"].as_str().unwrap_or("");

            // Skip our own pushes (shouldn't happen due to cursor, but safety check)
            if pushed_by == self.user {
                continue;
            }

            if DirtyTracker::is_dirty(file_path, function_name) {
                // Function is being locally edited AND a teammate pushed a new
                // body for it → a same-node divergence. Queue it for manual
                // resolution and record a durable first-class ConflictedNode
                // (jj-style) so it survives until a human resolves it, rather
                // than being silently merged across the logic boundary.
                queued_count += 1;
                if let (Some(remote_body), Ok(local_src)) =
                    (pulled_body(func), std::fs::read_to_string(file_path))
                {
                    if let Some(local_body) = extract_function_body(&local_src, function_name) {
                        if local_body.trim() != remote_body.trim() {
                            let base_hash = parent_hash_cache
                                .get(&parent_hash_key(file_path, function_name))
                                .cloned()
                                .or_else(|| {
                                    func["content_hash"].as_str().map(|s| s.to_string())
                                })
                                .unwrap_or_default();
                            crate::live_conflicts::record_conflict(
                                file_path,
                                function_name,
                                &base_hash,
                                &local_body,
                                &remote_body,
                                &git_user(),
                                pushed_by,
                            );
                        }
                    }
                }
            } else {
                // Safe to auto-apply
                safe_functions.push(func.clone());
            }
        }

        // Apply safe functions with pull_in_progress lock to prevent watcher feedback
        if !safe_functions.is_empty() {
            let lock_path = ".aura/live/pull_in_progress";
            let _ = std::fs::write(lock_path, "1");

            let (applied, _skipped, conflicts) = apply_pulled_functions(&safe_functions);

            // Remove lock after a short delay so watcher skips the inotify events
            std::thread::sleep(Duration::from_millis(200));
            let _ = std::fs::remove_file(lock_path);

            if applied > 0 {
                println!("  {} Auto-synced {} function{} from teammates",
                    "🔄".cyan(), applied, if applied == 1 { "" } else { "s" });
            }
            for c in &conflicts {
                println!("  {} Conflict: {}", "⚠".yellow(), c);
            }
        }

        // Update pending queue marker
        if queued_count > 0 {
            let marker_dir = std::path::Path::new(".aura/live");
            let _ = std::fs::create_dir_all(marker_dir);
            let _ = std::fs::write(marker_dir.join("sync_pending"), queued_count.to_string());
            println!("  {} {} function{} queued (locally modified) — run `aura pull` to resolve",
                "⏳".yellow(), queued_count, if queued_count == 1 { "" } else { "s" });
        }
    }
}

/// Tell the cloud this agent session is still alive.
///
/// The console decides "is anyone still in there" from a session's last
/// activity, and for a terminal session the only activity the cloud ever saw
/// was a logged intent — which exists only when a file changes. An agent
/// reads, greps, builds and drives a browser for half an hour without
/// changing a file, and the row it left behind was closed as finished
/// underneath it. This is the missing signal, and it is deliberately the
/// cheapest call in the client: one small POST, no retry, no outbox.
///
/// Failure is silent and non-fatal by design. This is called from an agent's
/// tool-use hook, which means it runs hundreds of times a session on the
/// user's critical path; a beat that printed a warning when the laptop was
/// offline would be a reason to switch the hook off, and a missed beat costs
/// nothing that the next one does not fix.
pub fn beat_session(session_id: &str, agent: &str) -> Result<(), String> {
    let config = ConfigManager::load();
    // Through the endpoint override, like every other call here: with
    // AURA_CLOUD_URL set, the saved login is never sent anywhere.
    let token = crate::cloud_endpoint::token(config.cloud_api_token.as_deref())
        .ok_or_else(|| "No cloud token configured".to_string())?;
    let cloud_url = crate::cloud_endpoint::origin_or(config.cloud_url.as_deref(), "https://auravcs.com");

    let payload = json!({
        "repo_full_name": repo_name(),
        "session_id": session_id,
        "agent": agent,
        "branch": current_branch(),
    });

    let resp = build_cloud_client()
        .post(format!("{}/api/v1/live/sessions/beat", cloud_url.trim_end_matches('/')))
        .header("Authorization", format!("Bearer {}", token))
        .json(&payload)
        .send()
        .map_err(|e| format!("Cloud unreachable: {}", e))?;

    if resp.status().is_success() {
        Ok(())
    } else {
        Err(format!("Cloud returned {}", resp.status()))
    }
}

/// Fetch unresolved impact alerts as JSON from Aura Cloud.
/// Used by MCP tools and `aura live impacts --json`.
pub fn fetch_impacts_json() -> Result<serde_json::Value, String> {
    let config = ConfigManager::load();
    let token = crate::cloud_endpoint::token(config.cloud_api_token.as_deref())
        .ok_or_else(|| "No cloud token configured".to_string())?;

    let cloud_url = crate::cloud_endpoint::origin_or(config.cloud_url.as_deref(), "https://auravcs.com");
    let repo = repo_name();
    let url = format!("{}/api/v1/live/impacts?repo={}",
        cloud_url.trim_end_matches('/'), repo);

    let client = build_cloud_client();

    let resp = client.get(&url)
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .map_err(|e| format!("Cloud unreachable: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!("Cloud returned {}", resp.status()));
    }

    resp.json::<serde_json::Value>()
        .map_err(|e| format!("Invalid JSON response: {}", e))
}

/// Mark one impact alert handled.
///
/// The endpoint has existed since impacts did; until now the only caller was
/// the MCP tool, so the answer to "I have dealt with this" was to install an
/// MCP server. It scopes the update to the alert's own recipient, so this
/// cannot clear somebody else's warning.
pub fn resolve_impact(alert_id: &str) -> Result<serde_json::Value, String> {
    let config = ConfigManager::load();
    let token = crate::cloud_endpoint::token(config.cloud_api_token.as_deref())
        .ok_or_else(|| "No cloud token configured".to_string())?;

    let cloud_url =
        crate::cloud_endpoint::origin_or(config.cloud_url.as_deref(), "https://auravcs.com");
    let url = format!(
        "{}/api/v1/live/impacts/resolve",
        cloud_url.trim_end_matches('/')
    );

    let client = build_cloud_client();
    let resp = client
        .post(&url)
        .header("Authorization", format!("Bearer {}", token))
        .json(&json!({ "alert_id": alert_id }))
        .send()
        .map_err(|e| format!("Cloud unreachable: {}", e))?;

    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        // The UPDATE is scoped to the alert's recipient and does not look at
        // `resolved`, so clearing the same alert twice answers 200 both
        // times. A 404 is therefore never "already handled": the row is not
        // there at all, or it is addressed to somebody else. Neither is a
        // reason to retry.
        return Err(format!(
            "no impact `{}` addressed to you — nothing was changed",
            alert_id
        ));
    }
    if !resp.status().is_success() {
        return Err(format!("Cloud returned {}", resp.status()));
    }

    resp.json::<serde_json::Value>()
        .map_err(|e| format!("Invalid JSON response: {}", e))
}

/// Send a team message via Aura Cloud.
pub fn send_team_message(message: &str, to: Option<&str>) -> Result<serde_json::Value, String> {
    let config = ConfigManager::load();
    let token = crate::cloud_endpoint::token(config.cloud_api_token.as_deref())
        .ok_or_else(|| "No cloud token configured".to_string())?;

    let cloud_url = crate::cloud_endpoint::origin_or(config.cloud_url.as_deref(), "https://auravcs.com");
    let url = format!("{}/api/v1/live/messages",
        cloud_url.trim_end_matches('/'));

    let repo = repo_name();
    let branch = current_branch();

    let mut payload = json!({
        "repo_full_name": repo,
        "branch": branch,
        "message": message,
    });
    if let Some(recipient) = to {
        payload["to"] = json!(recipient);
    }

    let client = build_cloud_client();

    let resp = client.post(&url)
        .header("Authorization", format!("Bearer {}", token))
        .json(&payload)
        .send()
        .map_err(|e| format!("Cloud unreachable: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!("Cloud returned {}", resp.status()));
    }

    resp.json::<serde_json::Value>()
        .map_err(|e| format!("Invalid JSON response: {}", e))
}

/// Fetch recent team messages from Aura Cloud.
pub fn fetch_team_messages(limit: usize) -> Result<serde_json::Value, String> {
    let config = ConfigManager::load();
    let token = crate::cloud_endpoint::token(config.cloud_api_token.as_deref())
        .ok_or_else(|| "No cloud token configured".to_string())?;

    let cloud_url = crate::cloud_endpoint::origin_or(config.cloud_url.as_deref(), "https://auravcs.com");
    let repo = repo_name();
    let url = format!("{}/api/v1/live/messages?repo={}&limit={}",
        cloud_url.trim_end_matches('/'), repo, limit);

    let client = build_cloud_client();

    let resp = client.get(&url)
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .map_err(|e| format!("Cloud unreachable: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!("Cloud returned {}", resp.status()));
    }

    resp.json::<serde_json::Value>()
        .map_err(|e| format!("Invalid JSON response: {}", e))
}

/// Write the pushed bodies to this repo's local function history.
///
/// Never fails outward and never reports: this is a side record taken on the
/// way to the network, and a repo whose `.aura` cannot be written must still
/// be able to push.
fn record_locally(history: &crate::function_history::FunctionHistory, functions: &[SyncFunctionPayload]) {
    if functions.is_empty() {
        return;
    }
    let by = git_user();
    let at = crate::function_history::now_ms();
    let entries: Vec<crate::function_history::Entry> = functions
        .iter()
        // A sealed body is ciphertext this process may not be able to read
        // back, and an empty one is not a state worth restoring to.
        .filter(|f| !f.body.trim().is_empty())
        .map(|f| crate::function_history::Entry {
            file_path: f.file_path.clone(),
            function_name: f.function_name.clone(),
            function_kind: f.function_kind.clone(),
            content_hash: f.content_hash.clone(),
            body: f.body.clone(),
            recorded_at: at,
            recorded_by: by.clone(),
        })
        .collect();
    history.record(&entries);
}

/// Push function bodies to Aura Cloud for sync.
pub fn push_function_bodies(functions: &[SyncFunctionPayload]) -> Result<serde_json::Value, String> {
    // Keep a copy on the way past. These bodies are the only per-function
    // record Aura ever computes, and until this line they were extracted,
    // sent to the mothership and forgotten — so a rewind had nothing to
    // restore from but whole-file snapshots and git. Recording happens BEFORE
    // every gate below on purpose: writing a body next to the file it came
    // from sends nothing anywhere, so the privacy policy has no opinion about
    // it, and a repo with no cloud token still builds a history it can be
    // rewound from.
    record_locally(&crate::function_history::FunctionHistory::open(), functions);

    // AURA-15: function bodies are un-pushed CODE — only the `diffs` privacy
    // level may ship them off the box. Pull stays ungated (inbound leaks
    // nothing); only the outbound direction is policy-checked.
    let policy = crate::awareness::policy::load();
    if !policy.allows_code_sync() {
        return Err(format!(
            "privacy policy '{}' blocks function-body sync — run `aura radar privacy diffs` to allow sharing un-pushed code",
            policy.as_str()
        ));
    }

    let config = ConfigManager::load();
    let token = crate::cloud_endpoint::token(config.cloud_api_token.as_deref())
        .ok_or_else(|| "No cloud token configured".to_string())?;

    let cloud_url = crate::cloud_endpoint::origin_or(config.cloud_url.as_deref(), "https://auravcs.com");
    let url = format!("{}/api/v1/live/sync/push",
        cloud_url.trim_end_matches('/'));

    let repo = repo_name();
    let branch = current_branch();

    // W3: hydrate parent_hash from the last-pulled hash cache so the
    // server can detect stale-parent conflicts.
    let parent_cache = load_parent_hash_cache();
    let functions: Vec<SyncFunctionPayload> = functions.iter().map(|f| {
        let mut out = f.clone();
        if out.parent_hash.is_none() {
            let key = parent_hash_key(&f.file_path, &f.function_name);
            out.parent_hash = parent_cache.get(&key).cloned();
        }
        // WRK-03: every push carries its idempotency key, so the exact
        // payload parked in the outbox on failure re-identifies itself on
        // every retry instead of minting duplicates.
        if out.external_id.is_none() {
            out.external_id = Some(sync_external_id(
                &repo, &branch, &f.file_path, &f.function_name, &f.content_hash,
            ));
        }
        // W6: if the user has unlocked an org content key, seal the body
        // and clear the plaintext before it leaves the machine. Server
        // stores only ciphertext for E2E orgs.
        if let Some((ct, nonce, ver)) = crate::crypto::maybe_seal_body(out.body.as_bytes()) {
            out.body_ciphertext_b64 = Some(ct);
            out.body_nonce_b64 = Some(nonce);
            out.body_key_version = Some(ver);
            out.body.clear();
        }
        out
    }).collect();

    // W5: run build verification locally before attaching the push.
    // We give it a 30s budget; `skipped` is safe (no matching adapter).
    let build = crate::build_verify::verify(30);
    let force_red = std::env::var("AURA_FORCE_RED").is_ok();

    let payload = json!({
        "repo_full_name": repo,
        "branch": branch,
        "functions": functions,
        "build_status": build.status,
        "build_checks": build.checks,
        "force_red": force_red,
        // CAP-02: the push names the exact repo/checkout it came from via
        // the canonical scope manifest, instead of the server inferring it
        // from the repo string alone.
        "scope": crate::scope::scope_value(std::path::Path::new("."), "live-sync", None),
    });

    let client = build_cloud_client();

    // WRK-03: a transport failure (unreachable, 5xx) parks the exact payload
    // in the outbox before erroring, so the un-pushed code is recoverable and
    // the retry — daemon drain or `aura outbox --flush` — dedupes by
    // external_id instead of duplicating. Deliberate rejections (CONFLICT =
    // red build, other 4xx = poison) are NOT queued: retrying them verbatim
    // can never succeed.
    let resp = match client.post(&url)
        .header("Authorization", format!("Bearer {}", token))
        .json(&payload)
        .send()
    {
        Ok(r) => r,
        Err(e) => {
            return Err(match queue_failed_push(&payload) {
                Some(pending) => format!(
                    "Cloud unreachable: {} — push queued to outbox ({} pending; the daemon retries it, or run `aura outbox --flush`)",
                    e, pending
                ),
                None => format!("Cloud unreachable: {} — and queueing to the outbox failed; this push is NOT saved", e),
            });
        }
    };

    if resp.status() == reqwest::StatusCode::CONFLICT {
        return Err(
            "build verification red — push blocked. Fix failing checks or set AURA_FORCE_RED=1 to push anyway.".into(),
        );
    }
    let status = resp.status();
    if !status.is_success() {
        if status.is_server_error() {
            return Err(match queue_failed_push(&payload) {
                Some(pending) => format!(
                    "Cloud returned {} — push queued to outbox ({} pending; the daemon retries it, or run `aura outbox --flush`)",
                    status, pending
                ),
                None => format!("Cloud returned {} — and queueing to the outbox failed; this push is NOT saved", status),
            });
        }
        return Err(format!("Cloud returned {}", status));
    }

    resp.json::<serde_json::Value>()
        .map_err(|e| format!("Invalid JSON response: {}", e))
}

/// Pull function bodies from other developers since last cursor.
pub fn pull_function_bodies() -> Result<serde_json::Value, String> {
    pull_function_bodies_opts(false)
}

/// W5: `allow_red=true` asks the server to include rows the author flagged
/// as a broken build. Default false so `aura pull` keeps your tree green.
pub fn pull_function_bodies_opts(allow_red: bool) -> Result<serde_json::Value, String> {
    let config = ConfigManager::load();
    let token = crate::cloud_endpoint::token(config.cloud_api_token.as_deref())
        .ok_or_else(|| "No cloud token configured".to_string())?;

    let cloud_url = crate::cloud_endpoint::origin_or(config.cloud_url.as_deref(), "https://auravcs.com");
    let repo = repo_name();
    let branch = current_branch();
    let url = format!("{}/api/v1/live/sync/pull?repo={}&branch={}&allow_red={}",
        cloud_url.trim_end_matches('/'), repo, branch, allow_red);

    if std::env::var("AURA_TRACE").is_ok() {
        eprintln!("  [trace] pull GET {}", url);
    }

    let client = build_cloud_client();

    let resp = client.get(&url)
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .map_err(|e| format!("Cloud unreachable: {}", e))?;

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().unwrap_or_default();
        return Err(format!("Cloud returned {} — {}", status, body));
    }

    let body_text = resp.text()
        .map_err(|e| format!("Failed to read response body: {}", e))?;
    if std::env::var("AURA_TRACE").is_ok() {
        eprintln!("  [trace] pull response ({} bytes): {}",
            body_text.len(),
            &body_text[..body_text.len().min(400)]);
    }
    serde_json::from_str::<serde_json::Value>(&body_text)
        .map_err(|e| format!("Invalid JSON response: {}", e))
}

/// Get sync status from Aura Cloud, measuring now. For `aura sync status` and
/// the MCP sync-status tool, whose whole job is to answer what is pending.
pub fn fetch_sync_status() -> Result<serde_json::Value, String> {
    fetch_sync_status_within(Duration::from_secs(5))
}

/// Same answer, reused for a few seconds. The MCP `aura_status` tool calls
/// this right after the presence probe on every agent turn; with no cache and
/// no timeout of its own it inherited the client's 10s, so the one call every
/// agent makes first could sit for 13s before printing anything.
pub fn fetch_sync_status_cached() -> Result<serde_json::Value, String> {
    let cloud_url = match mothership_target() {
        Some((u, _)) => u,
        // Not configured: no key to cache under, and the call fails fast
        // anyway on the missing token.
        None => return fetch_sync_status_within(Duration::from_secs(3)),
    };
    let key = format!("sync|{}|{}|{}",
        cloud_url.trim_end_matches('/'), repo_name(), current_branch());
    let cache = ProbeCache::global();
    if let Some(hit) = cache.get(&key, PROBE_TTL_MS, PROBE_MISS_TTL_MS) {
        return if hit.ok {
            Ok(hit.value)
        } else {
            Err(hit.value.as_str().unwrap_or("Cloud unreachable").to_string())
        };
    }
    let result = fetch_sync_status_within(Duration::from_secs(3));
    match &result {
        Ok(v) => cache.put(&key, true, v.clone()),
        Err(e) => cache.put(&key, false, json!(e)),
    }
    result
}

fn fetch_sync_status_within(timeout: Duration) -> Result<serde_json::Value, String> {
    let config = ConfigManager::load();
    let token = crate::cloud_endpoint::token(config.cloud_api_token.as_deref())
        .ok_or_else(|| "No cloud token configured".to_string())?;

    let cloud_url = crate::cloud_endpoint::origin_or(config.cloud_url.as_deref(), "https://auravcs.com");
    let repo = repo_name();
    let branch = current_branch();
    let url = format!("{}/api/v1/live/sync/status?repo={}&branch={}",
        cloud_url.trim_end_matches('/'), repo, branch);

    let client = build_cloud_client();

    let resp = client.get(&url)
        .header("Authorization", format!("Bearer {}", token))
        .timeout(timeout)
        .send()
        .map_err(|e| format!("Cloud unreachable: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!("Cloud returned {}", resp.status()));
    }

    resp.json::<serde_json::Value>()
        .map_err(|e| format!("Invalid JSON response: {}", e))
}

// ── W3 parent-hash cache ──────────────────────────────────────────────────
// `.aura/live/parent_hashes.json` maps "<file_path>::<fn_name>" → last
// content_hash the server showed us. Written on pull, read on push so
// the server can detect stale-parent conflicts.

fn parent_hash_cache_path() -> std::path::PathBuf {
    std::path::PathBuf::from(".aura/live/parent_hashes.json")
}

pub fn parent_hash_key(file_path: &str, function_name: &str) -> String {
    format!("{}::{}", file_path, function_name)
}

pub fn load_parent_hash_cache() -> std::collections::HashMap<String, String> {
    let path = parent_hash_cache_path();
    match std::fs::read_to_string(&path) {
        Ok(s) => serde_json::from_str(&s).unwrap_or_default(),
        Err(_) => std::collections::HashMap::new(),
    }
}

pub fn save_parent_hash_cache(cache: &std::collections::HashMap<String, String>) {
    let path = parent_hash_cache_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(s) = serde_json::to_string(cache) {
        let _ = std::fs::write(&path, s);
    }
}

/// Record each pulled function's hash so subsequent pushes can cite it
/// as `parent_hash`.
pub fn update_parent_hash_cache_from_pull(functions: &[serde_json::Value]) {
    let mut cache = load_parent_hash_cache();
    for f in functions {
        let (Some(fp), Some(fn_name), Some(hash)) = (
            f["file_path"].as_str(),
            f["function_name"].as_str(),
            f["content_hash"].as_str(),
        ) else { continue };
        cache.insert(parent_hash_key(fp, fn_name), hash.to_string());
    }
    save_parent_hash_cache(&cache);
}

/// Payload for pushing function bodies to cloud.
#[derive(Clone, Default, serde::Serialize)]
pub struct SyncFunctionPayload {
    pub file_path: String,
    pub function_name: String,
    pub function_kind: String,
    pub content_hash: String,
    pub body: String,
    /// W6: populated when the repo's org has E2E enabled and the user has
    /// unlocked their wrapped content key. When present, `body` is empty
    /// and the server stores only ciphertext.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_ciphertext_b64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_nonce_b64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_key_version: Option<i32>,
    /// W3: hash the author based this edit on. Populated from the last
    /// pulled hash cache (`.aura/live/parent_hashes.json`) so the server
    /// can detect stale-parent conflicts on `sync_push`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_hash: Option<String>,
    /// WRK-03: deterministic idempotency key derived from
    /// (repo, branch, file_path, function_name, content_hash). The same
    /// logical push always carries the same id, so a retry — an outbox
    /// drain, a double-fired hook, a re-run command — is recognizable as
    /// a duplicate instead of minting a second row. Hydrated in
    /// `push_function_bodies` when the caller leaves it None.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
}

/// WRK-03: the idempotency key for one function push. Identity comes from
/// WHAT is pushed and from WHERE, never from when — so N transmissions of
/// the same body from the same place all carry the same id. Mirrors the
/// usage meter's external_id model (`usage_push.rs`), the one bridge whose
/// retries were already safe.
pub fn sync_external_id(
    repo: &str,
    branch: &str,
    file_path: &str,
    function_name: &str,
    content_hash: &str,
) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    // NUL separators: no concatenation of fields can collide with another
    // field split ("a"+"bc" vs "ab"+"c").
    for part in [repo, branch, file_path, function_name, content_hash] {
        h.update(part.as_bytes());
        h.update([0u8]);
    }
    let digest = hex::encode(h.finalize());
    format!("fnsync:{}", &digest[..32])
}

/// The set of external_ids inside a sync/push payload — the payload's
/// identity for dedupe purposes.
fn payload_external_ids(payload: &serde_json::Value) -> std::collections::BTreeSet<String> {
    payload["functions"]
        .as_array()
        .map(|fns| {
            fns.iter()
                .filter_map(|f| f["external_id"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// WRK-03: park a failed sync push in the file-backed outbox so un-pushed
/// code survives the outage (the daemon drains it, or `aura outbox --flush`
/// does). Dedupes by the payload's set of external_ids: N failed attempts
/// at the same push leave ONE queued entry, not N. Returns the number of
/// sync_push entries pending after queueing, or None when the enqueue
/// itself failed — in that case nothing durable exists and callers must
/// not claim otherwise.
pub fn queue_failed_push(payload: &serde_json::Value) -> Option<usize> {
    let ids = payload_external_ids(payload);
    let parked = crate::outbox::drain(Some(crate::outbox::OutboxKind::SyncPush));
    if !ids.is_empty()
        && parked
            .iter()
            .any(|e| payload_external_ids(&e.entry.body) == ids)
    {
        return Some(parked.len());
    }
    match crate::outbox::enqueue(crate::outbox::OutboxKind::SyncPush, payload.clone()) {
        Ok(_) => Some(parked.len() + 1),
        Err(_) => None,
    }
}

/// Extract the usable function body from a pulled record: prefer ciphertext if
/// present and the org content key is cached (E2E orgs), else the plaintext
/// `body`. Returns None when neither is available/usable.
pub fn pulled_body(func: &serde_json::Value) -> Option<String> {
    let decrypted: Option<String> = func["body_ciphertext_b64"].as_str().and_then(|ct_b64| {
        let nonce_b64 = func["body_nonce_b64"].as_str()?;
        let key_ver = func["body_key_version"].as_i64()? as i32;
        crate::crypto::decrypt_for_active(ct_b64, nonce_b64, key_ver).ok()
    });
    match decrypted {
        Some(s) => Some(s),
        None => match func["body"].as_str() {
            Some(b) if !b.is_empty() => Some(b.to_string()),
            _ => None,
        },
    }
}

/// Contain a peer-supplied file path before we ever write it to disk.
///
/// Sync and CRDT payloads carry a `file_path` chosen by a remote peer. Writing
/// that path verbatim let a malicious peer target `../../.git/hooks/pre-commit`
/// (arbitrary code execution on the victim's next commit) or any absolute path
/// outside the repo. This clamps the path to the repo working tree:
///   * absolute paths, drive prefixes and UNC roots are refused;
///   * any `..` component is refused (no traversal — belt-and-suspenders with
///     the final `starts_with` check below);
///   * anything under a `.git` directory is refused (hooks/config = RCE);
///   * the lexically-joined result must still resolve inside the repo root.
///
/// Returns the safe absolute path to write, or `None` if the path must be
/// rejected (the caller counts it as skipped). The path need not exist yet, so
/// this uses lexical normalisation rather than `canonicalize` on the target.
pub(crate) fn contain_sync_path(file_path: &str) -> Option<std::path::PathBuf> {
    use std::path::{Component, Path, PathBuf};

    let raw = Path::new(file_path);
    if raw.is_absolute() {
        return None;
    }
    // Live sync runs with the repo root as the working directory.
    let root = std::env::current_dir().ok()?.canonicalize().ok()?;

    let mut normalized = PathBuf::new();
    for component in raw.components() {
        match component {
            Component::Normal(segment) => {
                if segment.eq_ignore_ascii_case(".git") {
                    return None;
                }
                normalized.push(segment);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if normalized.as_os_str().is_empty() {
        return None;
    }

    let full = root.join(&normalized);
    if !full.starts_with(&root) {
        return None;
    }
    Some(full)
}

/// Apply pulled function bodies to local files using AST-level splice.
/// Returns (applied_count, skipped_count, conflicts).
///
/// When whole-file CRDT is the disk writer (`crdt_daemon::live_crdt_enabled`)
/// this runs in *detection-only* mode: the CRDT daemon already materialises
/// teammate edits, so we must not splice/write the same bytes — that double
/// write is the two-writer clobber. (Same-function semantic conflicts are
/// surfaced as durable ConflictedNodes from `try_auto_pull`'s dirty branch,
/// where the local node is known to have diverged.) Assumes peers run the same
/// unified engine; a peer that only pushes function bodies and never whole-file
/// CRDT ops would not have its edits applied in this mode.
pub fn apply_pulled_functions(
    functions: &[serde_json::Value],
) -> (usize, usize, Vec<String>) {
    let crdt_writer = crate::crdt_daemon::live_crdt_enabled();

    let mut applied = 0;
    let mut skipped = 0;
    let mut conflicts = Vec::new();

    for func in functions {
        let file_path = match func["file_path"].as_str() {
            Some(p) => p,
            None => { skipped += 1; continue; }
        };
        let function_name = match func["function_name"].as_str() {
            Some(n) => n,
            None => { skipped += 1; continue; }
        };
        let new_body_owned = match pulled_body(func) {
            Some(b) => b,
            None => { skipped += 1; continue; }
        };
        let new_body: &str = &new_body_owned;
        let pushed_by = func["pushed_by"].as_str().unwrap_or("unknown");

        // Detection-only when CRDT owns the bytes: the daemon already wrote
        // this edit. Count it as synced for the status line, never splice.
        if crdt_writer {
            applied += 1;
            continue;
        }

        // Contain the peer-supplied path before any filesystem write: reject
        // absolute paths, `..` traversal, and anything under `.git` (writing
        // `.git/hooks/*` would be code execution on the victim's next commit).
        let safe_path = match contain_sync_path(file_path) {
            Some(p) => p,
            None => {
                skipped += 1;
                continue;
            }
        };
        let path = safe_path.as_path();
        if !path.exists() {
            // File doesn't exist locally — create it with just this function
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(path, format!("{}\n", new_body));
            applied += 1;
            continue;
        }

        // Read current file
        let file_content = match std::fs::read_to_string(path) {
            Ok(c) => c,
            Err(_) => { skipped += 1; continue; }
        };

        // Snapshot before modifying
        let _ = crate::checkpoint::SnapshotStore::snapshot_file(file_path, "sync_pull", "aura-sync");

        // Try to find and replace the function in the file
        match splice_function(&file_content, function_name, new_body) {
            SpliceResult::Replaced(new_content) => {
                let _ = std::fs::write(path, &new_content);
                applied += 1;
            }
            SpliceResult::NotFound => {
                // Function doesn't exist locally — append it
                let mut content = file_content;
                if !content.ends_with('\n') {
                    content.push('\n');
                }
                content.push('\n');
                content.push_str(new_body);
                content.push('\n');
                let _ = std::fs::write(path, &content);
                applied += 1;
            }
            SpliceResult::Conflict(reason) => {
                conflicts.push(format!(
                    "{}::{} (from {}) — {}",
                    file_path, function_name, pushed_by, reason
                ));
                skipped += 1;
            }
        }
    }

    (applied, skipped, conflicts)
}

enum SpliceResult {
    Replaced(String),
    NotFound,
    Conflict(String),
}

pub(crate) fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The base declaration keywords we recognise. Visibility/qualifier words
/// (`pub`, `async`, `export`, `default`) always sit in front of one of these,
/// so matching the base keyword as a whole word covers `pub fn`, `async fn`,
/// `export const`, `export default function`, etc. without enumerating them.
pub(crate) const DEF_KEYWORDS: &[&str] = &[
    "fn", "function", "def", "class", "struct", "impl", "enum", "const", "let",
];

/// Does `trimmed` declare a symbol named exactly `name`?
///
/// This is a whole-token match, not a substring test: for `<kw> <name>` to
/// count, the keyword must sit on an identifier boundary on its left and the
/// name must be a whole token on its right. That distinction is the whole
/// point — `contains("fn handle")` is true of `fn handle_request(...)`, so the
/// old substring check would splice a pulled `handle` into its prefix sibling,
/// deleting an unrelated function and duplicating the target. Requiring the
/// character after the name to be a non-identifier char (`(`, `<`, `:`, `{`,
/// whitespace, or end-of-line) keeps `handle` from ever matching
/// `handle_request`, and the left boundary keeps `fn` from matching a `myfn`
/// suffix or the word inside a string/comment tail.
pub(crate) fn defines_symbol(trimmed: &str, name: &str) -> bool {
    if trimmed.starts_with("//") || trimmed.starts_with('*') || trimmed.starts_with('#') {
        return false;
    }
    for kw in DEF_KEYWORDS {
        let needle = format!("{} {}", kw, name);
        let mut search_start = 0;
        while let Some(rel) = trimmed[search_start..].find(&needle) {
            let p = search_start + rel;
            let end = p + needle.len();
            let left_ok = trimmed[..p].chars().next_back().map_or(true, |c| !is_ident_char(c));
            let right_ok = trimmed[end..].chars().next().map_or(true, |c| !is_ident_char(c));
            if left_ok && right_ok {
                return true;
            }
            search_start = p + 1;
        }
    }
    false
}

/// Find a function/class/struct by name in the file content and replace its body.
/// Uses simple brace-matching for languages with braces (Rust, JS, TS, Go, Java, etc.)
/// Public wrapper for splice_function — returns Ok(new_content) or Err(reason).
pub fn splice_function_public(file_content: &str, function_name: &str, new_body: &str) -> Result<String, String> {
    match splice_function(file_content, function_name, new_body) {
        SpliceResult::Replaced(content) => Ok(content),
        SpliceResult::NotFound => Err(format!("Function '{}' not found in file", function_name)),
        SpliceResult::Conflict(reason) => Err(reason),
    }
}

fn splice_function(file_content: &str, function_name: &str, new_body: &str) -> SpliceResult {
    // Strategy: Find the function signature line, then match braces to find the end
    let lines: Vec<&str> = file_content.lines().collect();

    // Look for the definition line whose declared symbol is exactly
    // `function_name` — a whole-token match, so a pulled `handle` lands on
    // `fn handle`, never on the earlier `fn handle_request`.
    let mut start_line = None;
    for (i, line) in lines.iter().enumerate() {
        if defines_symbol(line.trim(), function_name) {
            start_line = Some(i);
            break;
        }
    }

    let start = match start_line {
        Some(s) => s,
        None => return SpliceResult::NotFound,
    };

    // Find the end using brace matching
    let file_from_start = lines[start..].join("\n");
    let mut brace_depth = 0;
    let mut found_open = false;
    let mut end_offset = 0;

    for (i, ch) in file_from_start.char_indices() {
        match ch {
            '{' => {
                if !found_open {
                    found_open = true;
                }
                brace_depth += 1;
            }
            '}' => {
                brace_depth -= 1;
                if found_open && brace_depth == 0 {
                    end_offset = i + 1;
                    break;
                }
            }
            _ => {}
        }
    }

    if end_offset == 0 {
        // No matching braces found — might be a Python def or single-line
        // For Python: find the next line with equal or less indentation
        let start_indent = lines[start].len() - lines[start].trim_start().len();
        let mut end_line = start + 1;
        while end_line < lines.len() {
            let line = lines[end_line];
            if !line.trim().is_empty() {
                let indent = line.len() - line.trim_start().len();
                if indent <= start_indent {
                    break;
                }
            }
            end_line += 1;
        }

        // Replace lines[start..end_line] with new_body
        let mut result = String::new();
        for line in &lines[..start] {
            result.push_str(line);
            result.push('\n');
        }
        result.push_str(new_body);
        if !new_body.ends_with('\n') {
            result.push('\n');
        }
        for line in &lines[end_line..] {
            result.push_str(line);
            result.push('\n');
        }

        return SpliceResult::Replaced(result);
    }

    // Count lines consumed from start
    let consumed_text = &file_from_start[..end_offset];
    let consumed_lines = consumed_text.matches('\n').count();
    let end_line = start + consumed_lines + 1;

    // Replace lines[start..end_line] with new_body
    let mut result = String::new();
    for line in &lines[..start] {
        result.push_str(line);
        result.push('\n');
    }
    result.push_str(new_body);
    if !new_body.ends_with('\n') {
        result.push('\n');
    }
    if end_line < lines.len() {
        for line in &lines[end_line..] {
            result.push_str(line);
            result.push('\n');
        }
    }

    SpliceResult::Replaced(result)
}

/// Extract a function body from source text by identifier name.
/// Returns the full text of the function/struct/class definition.
pub fn extract_function_body(source: &str, function_name: &str) -> Option<String> {
    let lines: Vec<&str> = source.lines().collect();

    // Find the start line — same whole-token match the splice side uses, so
    // the push payload for `handle` carries `handle`'s body and not the text
    // of a prefix sibling like `handle_request`.
    let mut start_line = None;
    for (i, line) in lines.iter().enumerate() {
        if defines_symbol(line.trim(), function_name) {
            start_line = Some(i);
            break;
        }
    }

    let start = start_line?;

    // Find end using brace matching
    let file_from_start = lines[start..].join("\n");
    let mut brace_depth = 0;
    let mut found_open = false;
    let mut end_offset = 0;

    for (i, ch) in file_from_start.char_indices() {
        match ch {
            '{' => {
                if !found_open { found_open = true; }
                brace_depth += 1;
            }
            '}' => {
                brace_depth -= 1;
                if found_open && brace_depth == 0 {
                    end_offset = i + 1;
                    break;
                }
            }
            _ => {}
        }
    }

    if end_offset > 0 {
        Some(file_from_start[..end_offset].to_string())
    } else {
        // Python style — indentation based
        let start_indent = lines[start].len() - lines[start].trim_start().len();
        let mut end_line = start + 1;
        while end_line < lines.len() {
            let line = lines[end_line];
            if !line.trim().is_empty() {
                let indent = line.len() - line.trim_start().len();
                if indent <= start_indent {
                    break;
                }
            }
            end_line += 1;
        }
        Some(lines[start..end_line].join("\n"))
    }
}

// ─── Mothership Connectivity Check ─────────────────────────────────────────

/// What a connectivity probe answers, plus how old the answer is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MothershipStatus {
    pub online: bool,
    pub latency_ms: u64,
    pub peers: u64,
    /// 0 when this run measured it, non-zero when it came off the cache.
    /// Callers must say so rather than reprint a latency nobody measured.
    pub age_ms: u64,
}

const MOTHERSHIP_UNREACHABLE: MothershipStatus =
    MothershipStatus { online: false, latency_ms: 0, peers: 0, age_ms: 0 };

fn mothership_key(cloud_url: &str) -> String {
    format!("mothership|{}|{}", cloud_url.trim_end_matches('/'), repo_name())
}

/// Measure now, whatever the cache says. For the commands whose entire job is
/// to answer "can you reach the mothership at this moment" — `aura live`,
/// `aura live status`, `aura team status`.
pub fn check_mothership_fresh() -> MothershipStatus {
    let (cloud_url, token) = match mothership_target() {
        Some(t) => t,
        None => return MOTHERSHIP_UNREACHABLE,
    };
    let client = build_cloud_client();
    let start = std::time::Instant::now();
    let url = format!("{}/api/v1/live/presence?repo={}", cloud_url.trim_end_matches('/'), repo_name());
    let status = match client.get(&url)
        .header("Authorization", format!("Bearer {}", token))
        .timeout(Duration::from_secs(3))
        .send() {
        Ok(resp) if resp.status().is_success() => {
            let ms = start.elapsed().as_millis() as u64;
            let peers = resp.json::<serde_json::Value>()
                .ok()
                .and_then(|j| j["developers"].as_array().map(|a| a.len() as u64))
                .unwrap_or(0);
            MothershipStatus { online: true, latency_ms: ms, peers, age_ms: 0 }
        }
        _ => MOTHERSHIP_UNREACHABLE,
    };
    ProbeCache::global().put(&mothership_key(&cloud_url), status.online, json!({
        "latency_ms": status.latency_ms,
        "peers": status.peers,
    }));
    status
}

/// Reuse a probe from the last few seconds if there is one. For the callers
/// that print connectivity as a side note — `aura status` and the MCP status
/// tool, which run on every agent turn and every app refresh.
pub fn check_mothership_status() -> MothershipStatus {
    let cloud_url = match mothership_target() {
        Some((u, _)) => u,
        None => return MOTHERSHIP_UNREACHABLE,
    };
    if let Some(hit) = ProbeCache::global()
        .get(&mothership_key(&cloud_url), PROBE_TTL_MS, PROBE_MISS_TTL_MS)
    {
        return MothershipStatus {
            online: hit.ok,
            latency_ms: hit.value["latency_ms"].as_u64().unwrap_or(0),
            peers: hit.value["peers"].as_u64().unwrap_or(0),
            age_ms: hit.age_ms,
        };
    }
    check_mothership_fresh()
}

/// Quick connectivity probe. Returns (reachable, latency_ms, peer_count).
pub fn check_mothership() -> (bool, u64, u64) {
    let s = check_mothership_status();
    (s.online, s.latency_ms, s.peers)
}

/// Print a one-line mothership status, measuring it now. Returns true if online.
pub fn print_mothership_status_line() -> bool {
    mothership_target().is_some() && print_mothership_line(check_mothership_fresh())
}

/// Same line, but happy to reuse a recent probe. `aura status` is the first
/// thing every agent runs; it should not spend a network round trip on a line
/// it prints as context.
pub fn print_mothership_status_line_cached() -> bool {
    mothership_target().is_some() && print_mothership_line(check_mothership_status())
}

fn print_mothership_line(status: MothershipStatus) -> bool {
    if status.online {
        // Date the number when it is not this run's. Reprinting a cached
        // latency as if it were live would be a lie about a measurement.
        let latency = if status.age_ms >= 1000 {
            format!("{}ms, checked {}s ago", status.latency_ms, status.age_ms / 1000)
        } else {
            format!("{}ms", status.latency_ms)
        };
        println!("  {} Mothership: {} ({}, {} peer{})",
            "●".green(), "online".green().bold(), latency, status.peers,
            if status.peers == 1 { "" } else { "s" });
        true
    } else {
        println!("  {} Mothership: {} (buffering locally)",
            "●".red(), "offline".red().bold());
        false
    }
}

// ─── Sentinel Zones (P2P) ──────────────────────────────────────────────────
// Claiming lives in `team_zones::share_claim`, shared by the CLI and the MCP
// tool; what follows lists, checks and releases.

/// Turn a response into JSON, or into a sentence that says what went wrong:
/// signed out, not in the team, no access to this repo, or a cloud too old for
/// the route — see `team_zones::refusal`, which reads the body to tell them
/// apart.
fn decode_cloud_json(resp: reqwest::blocking::Response) -> Result<serde_json::Value, String> {
    crate::team_zones::refusal::read(resp).map_err(|r| r.message)
}

pub fn fetch_remote_zones() -> Result<serde_json::Value, String> {
    let config = ConfigManager::load();
    let token = crate::cloud_endpoint::token(config.cloud_api_token.as_deref())
        .ok_or_else(|| "No cloud token configured".to_string())?;
    let cloud_url = crate::cloud_endpoint::origin_or(config.cloud_url.as_deref(), "https://auravcs.com");
    let url = format!(
        "{}/api/v1/live/zones?repo={}",
        cloud_url.trim_end_matches('/'),
        crate::mcp::percent_encode_unreserved(&crate::team_zones::zone_repo()),
    );

    let client = build_cloud_client();
    let resp = client.get(&url)
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .map_err(|e| format!("Cloud unreachable: {}", e))?;
    decode_cloud_json(resp)
}

/// Ask the cloud whether someone else's zone covers `file_path`. Inside the
/// resident a recent answer is served from memory instead (at most
/// `resident::zones::FRESH_FOR` old); everywhere else this is one request.
pub fn check_remote_zone(file_path: &str) -> Result<serde_json::Value, String> {
    crate::resident::zones::answer(&zone_check_request(file_path)?)
}

/// The request a zone check for `file_path` sends, without sending it.
fn zone_check_request(file_path: &str) -> Result<crate::resident::zones::ZoneRequest, String> {
    let config = ConfigManager::load();
    let token = crate::cloud_endpoint::token(config.cloud_api_token.as_deref())
        .ok_or_else(|| "No cloud token configured".to_string())?;
    let cloud_url = crate::cloud_endpoint::origin_or(config.cloud_url.as_deref(), "https://auravcs.com");
    // Repo-relative, as zones are claimed: an absolute path names this
    // checkout, which no teammate's pattern can match.
    let url = zone_check_url(
        &cloud_url,
        &crate::team_zones::zone_repo(),
        &crate::worktree::paths::repo_relative(file_path),
    );
    Ok(crate::resident::zones::ZoneRequest {
        url,
        token,
        accept_invalid_certs: config.accept_self_signed,
    })
}

/// The zone check URL. Both values are encoded: a repo is `owner/name`, and a
/// file may hold `&`, `#`, `+` or a space, any of which would otherwise cut the
/// query short or change what the server reads.
pub(crate) fn zone_check_url(cloud_url: &str, repo: &str, file_path: &str) -> String {
    format!(
        "{}/api/v1/live/zones/check?repo={}&file_path={}",
        cloud_url.trim_end_matches('/'),
        crate::mcp::percent_encode_unreserved(repo),
        crate::mcp::percent_encode_unreserved(file_path),
    )
}

/// Send a zone check and read its answer.
pub(crate) fn send_zone_request(request: &crate::resident::zones::ZoneRequest) -> Result<serde_json::Value, String> {
    let client = cloud_client(request.accept_invalid_certs);
    let resp = client.get(&request.url)
        .header("Authorization", format!("Bearer {}", request.token))
        .send()
        .map_err(|e| format!("Cloud unreachable: {}", e))?;
    decode_cloud_json(resp)
}

pub fn delete_remote_zone(zone_id: &str) -> Result<serde_json::Value, String> {
    let config = ConfigManager::load();
    let token = crate::cloud_endpoint::token(config.cloud_api_token.as_deref())
        .ok_or_else(|| "No cloud token configured".to_string())?;
    let cloud_url = crate::cloud_endpoint::origin_or(config.cloud_url.as_deref(), "https://auravcs.com");
    let url = format!(
        "{}/api/v1/live/zones/{}",
        cloud_url.trim_end_matches('/'),
        crate::mcp::percent_encode_unreserved(zone_id),
    );

    let client = build_cloud_client();
    let resp = client.delete(&url)
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .map_err(|e| format!("Cloud unreachable: {}", e))?;
    released_or_not(decode_cloud_json(resp)?)
}

/// A release that removed nothing is not a release. The hosted cloud answers
/// 404 for that; a self-hosted `aura host` answers 200 with `deleted: false`,
/// which read as success here and printed "released on the team board" for a
/// zone that was never there.
fn released_or_not(answer: serde_json::Value) -> Result<serde_json::Value, String> {
    if answer.get("deleted").and_then(|d| d.as_bool()) == Some(false) {
        return Err("no zone by that id on the team board".to_string());
    }
    Ok(answer)
}

// ─── Team Knowledge (P2P) ──────────────────────────────────────────────────

pub fn store_team_knowledge(question: &str, answer: &str, category: Option<&str>, tags: &[String], source: &str) -> Result<serde_json::Value, String> {
    let config = ConfigManager::load();
    let token = crate::cloud_endpoint::token(config.cloud_api_token.as_deref())
        .ok_or_else(|| "No cloud token configured".to_string())?;
    let cloud_url = crate::cloud_endpoint::origin_or(config.cloud_url.as_deref(), "https://auravcs.com");
    let url = format!("{}/api/v1/live/knowledge", cloud_url.trim_end_matches('/'));

    let body = json!({
        "repo_full_name": repo_name(),
        "category": category.unwrap_or("general"),
        "question": question,
        "answer": answer,
        "source": source,
        "tags": tags,
    });

    let client = build_cloud_client();
    let resp = client.post(&url)
        .header("Authorization", format!("Bearer {}", token))
        .json(&body)
        .send()
        .map_err(|e| format!("Cloud unreachable: {}", e))?;
    resp.json::<serde_json::Value>()
        .map_err(|e| format!("Invalid response: {}", e))
}

pub fn query_team_knowledge(search: Option<&str>, category: Option<&str>, limit: usize) -> Result<serde_json::Value, String> {
    let config = ConfigManager::load();
    let token = crate::cloud_endpoint::token(config.cloud_api_token.as_deref())
        .ok_or_else(|| "No cloud token configured".to_string())?;
    let cloud_url = crate::cloud_endpoint::origin_or(config.cloud_url.as_deref(), "https://auravcs.com");

    let mut url = format!("{}/api/v1/live/knowledge?repo={}&limit={}",
        cloud_url.trim_end_matches('/'), repo_name(), limit);
    if let Some(q) = search { url.push_str(&format!("&search={}", q)); }
    if let Some(c) = category { url.push_str(&format!("&category={}", c)); }

    let client = build_cloud_client();
    let resp = client.get(&url)
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .map_err(|e| format!("Cloud unreachable: {}", e))?;
    resp.json::<serde_json::Value>()
        .map_err(|e| format!("Invalid response: {}", e))
}

pub fn upvote_team_knowledge(id: &str) -> Result<serde_json::Value, String> {
    let config = ConfigManager::load();
    let token = crate::cloud_endpoint::token(config.cloud_api_token.as_deref())
        .ok_or_else(|| "No cloud token configured".to_string())?;
    let cloud_url = crate::cloud_endpoint::origin_or(config.cloud_url.as_deref(), "https://auravcs.com");
    let url = format!("{}/api/v1/live/knowledge/{}/upvote", cloud_url.trim_end_matches('/'), id);

    let client = build_cloud_client();
    let resp = client.post(&url)
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .map_err(|e| format!("Cloud unreachable: {}", e))?;
    resp.json::<serde_json::Value>()
        .map_err(|e| format!("Invalid response: {}", e))
}

// ─── Cross-Branch Merge ────────────────────────────────────────────────────

/// Pull all function bodies from a different branch for merge.
pub fn pull_branch_for_merge(source_branch: &str) -> Result<serde_json::Value, String> {
    let config = ConfigManager::load();
    let token = crate::cloud_endpoint::token(config.cloud_api_token.as_deref())
        .ok_or_else(|| "No cloud token configured".to_string())?;
    let cloud_url = crate::cloud_endpoint::origin_or(config.cloud_url.as_deref(), "https://auravcs.com");
    let url = format!("{}/api/v1/live/merge?repo={}&source_branch={}",
        cloud_url.trim_end_matches('/'), repo_name(), source_branch);

    let client = build_cloud_client();
    let resp = client.get(&url)
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .map_err(|e| format!("Cloud unreachable: {}", e))?;
    if !resp.status().is_success() {
        return Err(format!("Cloud returned {}", resp.status()));
    }
    resp.json::<serde_json::Value>()
        .map_err(|e| format!("Invalid response: {}", e))
}

/// Merge result for a single function.
#[derive(Debug)]
pub enum MergeAction {
    /// Function only exists on source branch — auto-apply (new function)
    Add { file_path: String, function_name: String, body: String, pushed_by: String },
    /// Function exists on both, same content — skip
    Identical { file_path: String, function_name: String },
    /// Function exists on both, different content — conflict
    Conflict { file_path: String, function_name: String, local_body: String, remote_body: String, pushed_by: String },
    /// Function only exists locally — no action (local-only)
    LocalOnly { file_path: String, function_name: String },
}

/// Compare source branch functions against local files and classify each.
pub fn classify_merge(remote_functions: &[serde_json::Value]) -> Vec<MergeAction> {
    let mut actions = Vec::new();

    for func in remote_functions {
        let file_path = func["file_path"].as_str().unwrap_or("").to_string();
        let function_name = func["function_name"].as_str().unwrap_or("").to_string();
        let remote_body = func["body"].as_str().unwrap_or("").to_string();
        let remote_hash = func["content_hash"].as_str().unwrap_or("").to_string();
        let pushed_by = func["pushed_by"].as_str().unwrap_or("?").to_string();

        // Read local file and try to extract the same function
        if let Ok(local_source) = std::fs::read_to_string(&file_path) {
            if let Some(local_body) = extract_function_body(&local_source, &function_name) {
                // Function exists locally — compare
                use sha2::{Digest, Sha256};
                let mut hasher = Sha256::new();
                hasher.update(local_body.trim().as_bytes());
                let local_hash = hex::encode(hasher.finalize());

                if local_hash == remote_hash || local_body.trim() == remote_body.trim() {
                    actions.push(MergeAction::Identical { file_path, function_name });
                } else {
                    actions.push(MergeAction::Conflict {
                        file_path, function_name,
                        local_body, remote_body, pushed_by,
                    });
                }
            } else {
                // Function doesn't exist locally — it's new from source branch
                actions.push(MergeAction::Add {
                    file_path, function_name, body: remote_body, pushed_by,
                });
            }
        } else {
            // File doesn't exist locally — new file + function from source branch
            actions.push(MergeAction::Add {
                file_path, function_name, body: remote_body, pushed_by,
            });
        }
    }

    actions
}

// ─── Scaffold Push/Pull ────────────────────────────────────────────────────

#[derive(serde::Serialize)]
pub struct ScaffoldPushPayload {
    pub file_path: String,
    pub content_hash: String,
    pub content: String,
    pub file_type: String,
}

pub fn push_scaffolds(scaffolds: &[ScaffoldPushPayload]) -> Result<serde_json::Value, String> {
    if scaffolds.is_empty() { return Ok(json!({"pushed": 0})); }

    let config = ConfigManager::load();
    let token = crate::cloud_endpoint::token(config.cloud_api_token.as_deref())
        .ok_or_else(|| "No cloud token configured".to_string())?;
    let cloud_url = crate::cloud_endpoint::origin_or(config.cloud_url.as_deref(), "https://auravcs.com");
    let url = format!("{}/api/v1/live/scaffolds/push", cloud_url.trim_end_matches('/'));

    let payload = json!({
        "repo_full_name": repo_name(),
        "branch": current_branch(),
        "scaffolds": scaffolds,
    });

    let client = build_cloud_client();
    let resp = client.post(&url)
        .header("Authorization", format!("Bearer {}", token))
        .json(&payload)
        .send()
        .map_err(|e| format!("Cloud unreachable: {}", e))?;
    resp.json::<serde_json::Value>()
        .map_err(|e| format!("Invalid response: {}", e))
}

pub fn pull_scaffolds_from_team() -> Result<serde_json::Value, String> {
    let config = ConfigManager::load();
    let token = crate::cloud_endpoint::token(config.cloud_api_token.as_deref())
        .ok_or_else(|| "No cloud token configured".to_string())?;
    let cloud_url = crate::cloud_endpoint::origin_or(config.cloud_url.as_deref(), "https://auravcs.com");
    let url = format!("{}/api/v1/live/scaffolds/pull?repo={}&branch={}",
        cloud_url.trim_end_matches('/'), repo_name(), current_branch());

    let client = build_cloud_client();
    let resp = client.get(&url)
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .map_err(|e| format!("Cloud unreachable: {}", e))?;
    resp.json::<serde_json::Value>()
        .map_err(|e| format!("Invalid response: {}", e))
}

/// Public wrapper for repo_name from live_events (for use from main.rs).
pub fn repo_name_from_cwd() -> String {
    repo_name()
}

/// Check if cloud sync is configured and print status.
pub fn print_sync_status() {
    let config = ConfigManager::load();
    let has_token = crate::cloud_endpoint::token(config.cloud_api_token.as_deref()).is_some();

    if has_token {
        let url = crate::cloud_endpoint::origin_or(config.cloud_url.as_deref(), "https://auravcs.com");
        println!("  {} Cloud sync: {} ({})", "☁".cyan(), "enabled".green(), url.dimmed());
    } else {
        println!("  {} Cloud sync: {} (set token with {})",
            "☁".dimmed(),
            "offline".yellow(),
            "aura config set cloud-token <token>".cyan());
    }
}

/// Read the tail of `.aura/intent_log.jsonl` and return the most recent
/// prose intent — anything that's not the AST-diff fallback shape
/// ("N added/modified/removed: ..."). Returns None if the file is missing,
/// no entries exist within `max_age_secs`, or every entry is the
/// auto-generated summary shape. Used by `sync_events` to ensure dashboard
/// Intent Log rows render human-written narrative instead of AST diffs.
#[cfg(test)]
mod sync_idempotency_tests {
    use super::{payload_external_ids, queue_failed_push, sync_external_id};

    /// Run `f` with the process cwd inside `dir` — `queue_failed_push` and
    /// the outbox resolve `.aura` off the cwd, so this test can't avoid it.
    ///
    /// The cwd is process-global, so this holds the one shared lock for the
    /// duration — without it, a test in another module runs its git/store
    /// calls from this tempdir, and fails once the tempdir is reaped.
    /// `CwdGuard` restores the directory even if `f` panics.
    fn run_in<P: AsRef<std::path::Path>, F: FnOnce()>(dir: P, f: F) {
        let _lk = crate::TEST_CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _cwd = crate::worktree::testing::CwdGuard::enter();
        std::env::set_current_dir(dir.as_ref()).unwrap();
        f();
    }

    #[test]
    fn external_id_is_deterministic() {
        let a = sync_external_id("org/repo", "main", "src/lib.rs", "parse", "abc123");
        let b = sync_external_id("org/repo", "main", "src/lib.rs", "parse", "abc123");
        assert_eq!(a, b);
        assert!(a.starts_with("fnsync:"));
        assert_eq!(a.len(), "fnsync:".len() + 32);
    }

    #[test]
    fn external_id_separates_every_field() {
        let base = sync_external_id("org/repo", "main", "src/lib.rs", "parse", "abc123");
        // A different value in ANY field is a different push identity.
        for other in [
            sync_external_id("org/repo2", "main", "src/lib.rs", "parse", "abc123"),
            sync_external_id("org/repo", "dev", "src/lib.rs", "parse", "abc123"),
            sync_external_id("org/repo", "main", "src/main.rs", "parse", "abc123"),
            sync_external_id("org/repo", "main", "src/lib.rs", "render", "abc123"),
            sync_external_id("org/repo", "main", "src/lib.rs", "parse", "def456"),
            // Field-boundary shift must not collide (the NUL separators).
            sync_external_id("org/repo", "mainsrc", "/lib.rs", "parse", "abc123"),
        ] {
            assert_ne!(base, other);
        }
    }

    #[test]
    fn queue_failed_push_dedupes_identical_payloads() {
        let tmp = super::intent_tests::setup_tempdir();
        run_in(&tmp, || {
            let payload = serde_json::json!({
                "repo_full_name": "org/repo",
                "branch": "main",
                "functions": [
                    { "function_name": "parse", "external_id": "fnsync:aaaa" },
                    { "function_name": "render", "external_id": "fnsync:bbbb" },
                ],
            });

            // Three failed attempts at the same push → ONE parked entry.
            assert_eq!(queue_failed_push(&payload), Some(1));
            assert_eq!(queue_failed_push(&payload), Some(1));
            assert_eq!(queue_failed_push(&payload), Some(1));
            assert_eq!(
                crate::outbox::drain(Some(crate::outbox::OutboxKind::SyncPush)).len(),
                1
            );

            // A different push identity queues alongside it.
            let other = serde_json::json!({
                "repo_full_name": "org/repo",
                "branch": "main",
                "functions": [
                    { "function_name": "parse", "external_id": "fnsync:cccc" },
                ],
            });
            assert_eq!(queue_failed_push(&other), Some(2));
        });
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn payload_ids_read_the_functions_array() {
        let payload = serde_json::json!({
            "functions": [
                { "external_id": "fnsync:b" },
                { "external_id": "fnsync:a" },
                { "no_id_here": true },
            ],
        });
        let ids = payload_external_ids(&payload);
        assert_eq!(
            ids.into_iter().collect::<Vec<_>>(),
            vec!["fnsync:a".to_string(), "fnsync:b".to_string()]
        );
        assert!(payload_external_ids(&serde_json::json!({})).is_empty());
    }
}

#[cfg(test)]
mod intent_tests {
    use super::read_latest_intent_prose_in;
    use std::io::Write;

    // The reader takes its root explicitly, so these tests never touch the
    // process cwd — the old chdir-under-lock dance still raced any test
    // that chdirs without the lock, and the verdict flipped with
    // scheduling whenever the real repo had a fresh intent log.
    pub(super) fn setup_tempdir() -> std::path::PathBuf {
        // A per-process counter, not a clock: two parallel tests calling
        // this inside one clock tick got the SAME nanos value, shared a
        // dir, and the first `remove_dir_all` yanked the other's log
        // mid-test (seen as a None verdict in the full audit matrix).
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let tmp = std::env::temp_dir().join(format!(
            "aura-intent-prose-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        // A stale dir from a crashed prior run must not leak entries in.
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join(".aura")).unwrap();
        tmp
    }

    /// Run `f` with the process cwd inside `dir`.
    ///
    /// The cwd is process-global, so this holds the one shared lock for the
    /// duration — without it, a test in another module runs its git/store
    /// calls from this tempdir, and fails once the tempdir is reaped.
    /// `CwdGuard` restores the directory even if `f` panics.
    fn run_in<P: AsRef<std::path::Path>, F: FnOnce()>(dir: P, f: F) {
        let _lk = crate::TEST_CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _cwd = crate::worktree::testing::CwdGuard::enter();
        std::env::set_current_dir(dir.as_ref()).unwrap();
        f();
    }

    #[test]
    fn returns_most_recent_prose_skipping_fallback_shape() {
        let tmp = setup_tempdir();
        let path = tmp.join(".aura/intent_log.jsonl");
        let mut f = std::fs::File::create(&path).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        // Old prose entry (still within window).
        writeln!(f, "{}", marked("Rewired auth middleware", now - 60)).unwrap();
        // Newer fallback-shape summary — must be skipped.
        writeln!(f, "{}", marked("1 modified: foo in bar.rs", now - 10)).unwrap();
        // Newer still, but text nobody marked is never sent.
        writeln!(f, r#"{{"intent":"FAKE7731 what I typed","timestamp":{}}}"#, now - 5).unwrap();
        drop(f);

        let got = read_latest_intent_prose_in(&tmp, 30 * 60);
        assert_eq!(got.as_deref(), Some("Rewired auth middleware"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn returns_none_when_freshest_entry_is_stale() {
        let tmp = setup_tempdir();
        let path = tmp.join(".aura/intent_log.jsonl");
        let mut f = std::fs::File::create(&path).unwrap();
        writeln!(f, "{}", marked("Very old prose", 100)).unwrap();
        drop(f);

        assert!(read_latest_intent_prose_in(&tmp, 60).is_none());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn marked(intent: &str, timestamp: u64) -> serde_json::Value {
        let mut row = serde_json::json!({"intent": intent, "timestamp": timestamp});
        crate::text_policy::stamp(&mut row);
        row
    }

    #[test]
    fn a_millisecond_row_goes_stale_and_an_undated_one_is_not_sent() {
        let tmp = setup_tempdir();
        let log = tmp.join(".aura/intent_log.jsonl");
        std::fs::write(&log, format!("{}\n", marked("Old", 1_600_000_000_000))).unwrap();
        assert!(read_latest_intent_prose_in(&tmp, 60).is_none());
        std::fs::write(&log, format!("{}\n", marked("Undated", 0))).unwrap();
        assert!(read_latest_intent_prose_in(&tmp, 60).is_none());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn an_event_an_older_version_buffered_sends_none_of_its_text() {
        let mut event: crate::live_events::LiveEvent = serde_json::from_value(serde_json::json!({
            "event_id": "e", "timestamp": 1, "user": "u", "branch": "b", "repo": "r", "file_path": "a.rs",
            "changes": [{"name": "f", "kind": "function", "change_type": crate::live_events::ChangeType::Modified,
                "dependencies": [], "rationale": "FAKE7731", "summary": "FAKE7731"}],
        }))
        .unwrap();
        let change = event.changes[0].clone();
        assert_eq!(super::event_text(&event, &change, Some("marked")), (Some("marked".into()), None));
        assert_eq!(super::event_text(&event, &change, None), (None, None));

        event.text_checked = true;
        let kept = (Some("FAKE7731".to_string()), Some("FAKE7731".to_string()));
        assert_eq!(super::event_text(&event, &change, None), kept);
    }

    #[test]
    fn returns_none_when_log_missing() {
        let tmp = setup_tempdir();
        assert!(read_latest_intent_prose_in(&tmp, 3600).is_none());
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

pub fn read_latest_intent_prose(max_age_secs: u64) -> Option<String> {
    read_latest_intent_prose_in(std::path::Path::new("."), max_age_secs)
}

/// Root-explicit form. The cwd-based wrapper above serves the production
/// call site (which runs from the repo root); tests pass their tempdir
/// directly, so the verdict never depends on the process-global cwd — a
/// test elsewhere chdir-ing without the shared lock used to make these
/// reads land in the real repo and flip with scheduling.
pub fn read_latest_intent_prose_in(root: &std::path::Path, max_age_secs: u64) -> Option<String> {
    use std::io::{BufRead, BufReader};
    let path = root.join(".aura/intent_log.jsonl");
    let file = std::fs::File::open(path).ok()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    let fallback_shape =
        regex::Regex::new(r"^\s*\d+\s+(added|modified|removed|changed|deleted)").ok()?;

    let lines: Vec<String> = BufReader::new(file).lines().filter_map(|l| l.ok()).collect();
    for line in lines.iter().rev() {
        let v: serde_json::Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        // Some writers stamp milliseconds, which would never read as stale.
        let ts = match v["timestamp"].as_u64().unwrap_or(0) {
            ms if ms > 10_000_000_000 => ms / 1000,
            secs => secs,
        };
        if ts > 0 && now.saturating_sub(ts) > max_age_secs {
            return None; // freshest entry already stale → no override
        }
        if ts == 0 {
            continue; // no telling how old it is
        }
        // This text is sent, so only a marked row's will do.
        let Some(intent) = crate::text_policy::sendable_intent(&v) else {
            continue;
        };
        if fallback_shape.is_match(intent) {
            continue;
        }
        return Some(intent.to_string());
    }
    None
}

/// The text sent beside one change. An event buffered by an older version may
/// have had its text written from a prompt, so it keeps only the fallback.
fn event_text(
    event: &crate::live_events::LiveEvent,
    change: &crate::live_events::FunctionChange,
    latest_prose: Option<&str>,
) -> (Option<String>, Option<String>) {
    let (rationale, summary) = if event.text_checked {
        (change.rationale.clone(), change.summary.clone())
    } else {
        (None, None)
    };
    (rationale.or_else(|| latest_prose.map(str::to_string)), summary)
}

#[cfg(test)]
mod probe_cache_tests {
    use super::{Cached, ProbeCache, PROBE_MISS_TTL_MS, PROBE_TTL_MS, now_ms};
    use serde_json::json;

    /// A cache rooted in its own temp dir. Not `ProbeCache::global()` and no
    /// env var, so these run in parallel with each other and with anything
    /// else in the binary without touching the real ~/.aura/cache.
    fn cache() -> (ProbeCache, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        (ProbeCache { dir: Some(tmp.path().to_path_buf()) }, tmp)
    }

    fn value(hit: Option<Cached>) -> Option<serde_json::Value> {
        hit.map(|c| c.value)
    }

    #[test]
    fn a_recent_probe_comes_back_instead_of_the_network() {
        let (c, _tmp) = cache();
        c.put("mothership|x", true, json!({ "latency_ms": 42, "peers": 3 }));
        let hit = c.get("mothership|x", PROBE_TTL_MS, PROBE_MISS_TTL_MS).unwrap();
        assert!(hit.ok);
        assert_eq!(hit.value["latency_ms"], 42);
        assert_eq!(hit.value["peers"], 3);
    }

    #[test]
    fn a_probe_past_its_ttl_does_not() {
        let (c, _tmp) = cache();
        c.put_at("mothership|x", now_ms() - PROBE_TTL_MS - 1, true, json!({ "latency_ms": 42 }));
        assert!(value(c.get("mothership|x", PROBE_TTL_MS, PROBE_MISS_TTL_MS)).is_none());
    }

    #[test]
    fn a_failure_goes_stale_sooner_than_a_success() {
        // The whole point of the second TTL: at the same age, the "online"
        // answer is still good and the "offline" answer is not, because the
        // recovery is what someone is waiting to see.
        let (c, _tmp) = cache();
        let age = PROBE_MISS_TTL_MS + 1;
        assert!(age < PROBE_TTL_MS, "the miss TTL must be the shorter one");
        c.put_at("ok", now_ms() - age, true, json!({ "latency_ms": 42 }));
        c.put_at("bad", now_ms() - age, false, json!("Cloud unreachable"));
        assert!(value(c.get("ok", PROBE_TTL_MS, PROBE_MISS_TTL_MS)).is_some());
        assert!(value(c.get("bad", PROBE_TTL_MS, PROBE_MISS_TTL_MS)).is_none());
    }

    #[test]
    fn each_key_gets_its_own_answer() {
        // Keys carry the repo and branch. One repo's answer must never be
        // served for another's.
        let (c, _tmp) = cache();
        c.put("sync|repo-a|main", true, json!({ "pending_changes": 7 }));
        c.put("sync|repo-b|main", true, json!({ "pending_changes": 0 }));
        assert_eq!(c.get("sync|repo-a|main", PROBE_TTL_MS, PROBE_MISS_TTL_MS)
            .unwrap().value["pending_changes"], 7);
        assert_eq!(c.get("sync|repo-b|main", PROBE_TTL_MS, PROBE_MISS_TTL_MS)
            .unwrap().value["pending_changes"], 0);
        assert!(value(c.get("sync|repo-c|main", PROBE_TTL_MS, PROBE_MISS_TTL_MS)).is_none());
    }

    #[test]
    fn a_hit_reports_how_old_it_is() {
        let (c, _tmp) = cache();
        c.put_at("mothership|x", now_ms() - 4_000, true, json!({ "latency_ms": 42 }));
        let age = c.get("mothership|x", PROBE_TTL_MS, PROBE_MISS_TTL_MS).unwrap().age_ms;
        assert!((3_500..=6_000).contains(&age), "age was {}ms", age);
    }

    #[test]
    fn an_entry_stamped_in_the_future_is_ignored() {
        // A clock stepped by NTP or a laptop resumed from sleep would
        // otherwise leave an entry that never expires.
        let (c, _tmp) = cache();
        c.put_at("mothership|x", now_ms() + 60_000, true, json!({ "latency_ms": 42 }));
        assert!(value(c.get("mothership|x", PROBE_TTL_MS, PROBE_MISS_TTL_MS)).is_none());
    }

    #[test]
    fn a_disabled_cache_never_answers_and_never_writes() {
        let c = ProbeCache { dir: None };
        c.put("mothership|x", true, json!({ "latency_ms": 42 }));
        assert!(value(c.get("mothership|x", PROBE_TTL_MS, PROBE_MISS_TTL_MS)).is_none());
    }

    #[test]
    fn a_corrupt_entry_reads_as_a_miss_rather_than_a_panic() {
        let (c, _tmp) = cache();
        let path = c.path("mothership|x").unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ this is not json").unwrap();
        assert!(value(c.get("mothership|x", PROBE_TTL_MS, PROBE_MISS_TTL_MS)).is_none());
    }
}

/// A pull splices one named node back into a file. Naming it by a bare
/// substring made `handle` land on `handle_request` — the sibling was
/// destroyed and a duplicate definition emitted. Whole-token matching is the
/// fix; these pin it.
#[cfg(test)]
mod splice_tests {
    use super::{defines_symbol, extract_function_body, splice_function_public};

    #[test]
    fn defines_symbol_requires_a_whole_token() {
        // Exact name → match; prefix sibling → no match.
        assert!(defines_symbol("fn handle() {", "handle"));
        assert!(!defines_symbol("fn handle_request(req: Req) {", "handle"));
        // Qualifiers in front are covered via the base keyword.
        assert!(defines_symbol("pub fn handle(x: u8) {", "handle"));
        assert!(defines_symbol("pub async fn handle() {", "handle"));
        assert!(defines_symbol("export default function handle() {", "handle"));
        assert!(defines_symbol("export const handle = () => {", "handle"));
        // Left boundary: `fn` here is only the tail of `myfn`, so the
        // `fn handle` substring must not count; and a mention inside a
        // string/comment tail must not count either.
        assert!(!defines_symbol("xxfn handle() {", "handle"));
        assert!(!defines_symbol("// fn handle is deprecated", "handle"));
        assert!(!defines_symbol("let s = \"return fn handler\";", "handle"));
        // Generic/associated syntax after the name is still a boundary.
        assert!(defines_symbol("fn handle<T>(t: T) {", "handle"));
        assert!(defines_symbol("struct Handle {", "Handle"));
        assert!(!defines_symbol("struct HandleInner {", "Handle"));
    }

    #[test]
    fn splice_targets_the_named_function_not_a_prefix_sibling() {
        // handle_request is defined BEFORE handle. A pull for `handle` must
        // land on `fn handle`, leaving handle_request intact and not emitting
        // a duplicate definition.
        let src = "fn handle_request(req: Req) {\n    log(req);\n}\n\nfn handle() {\n    old();\n}\n";
        let out = splice_function_public(src, "handle", "fn handle() {\n    fresh();\n}").unwrap();
        assert!(out.contains("fn handle_request"), "prefix sibling was destroyed:\n{out}");
        assert!(out.contains("log(req)"), "sibling body was lost:\n{out}");
        assert!(out.contains("fresh()"), "target body was not spliced in:\n{out}");
        assert!(!out.contains("old()"), "stale target body survived:\n{out}");
        assert_eq!(out.matches("fn handle(").count(), 1, "duplicate definition emitted:\n{out}");
    }

    #[test]
    fn splice_still_replaces_the_exact_target() {
        let src = "fn a() {\n    one();\n}\n\nfn b() {\n    two();\n}\n";
        let out = splice_function_public(src, "b", "fn b() {\n    changed();\n}").unwrap();
        assert!(out.contains("fn a()") && out.contains("one()"), "unrelated fn changed:\n{out}");
        assert!(out.contains("changed()") && !out.contains("two()"), "target not replaced:\n{out}");
    }

    #[test]
    fn splice_reports_not_found_for_a_missing_symbol() {
        let src = "fn only_this() {\n    ok();\n}\n";
        assert!(splice_function_public(src, "handle", "fn handle() {}").is_err());
    }

    #[test]
    fn extract_returns_the_named_function_not_a_prefix_sibling() {
        let src = "fn handle_request() {\n    log();\n}\n\nfn handle() {\n    old();\n}\n";
        let body = extract_function_body(src, "handle").expect("handle body");
        assert!(body.contains("old()"), "extracted the wrong node: {body}");
        assert!(!body.contains("log()"), "leaked the prefix sibling's body: {body}");
    }
}

#[cfg(test)]
mod local_record_tests {
    use super::{record_locally, SyncFunctionPayload};
    use crate::function_history::FunctionHistory;

    fn payload(name: &str, body: &str, hash: &str) -> SyncFunctionPayload {
        SyncFunctionPayload {
            file_path: "src/auth.rs".into(),
            function_name: name.into(),
            function_kind: "function".into(),
            content_hash: hash.into(),
            body: body.into(),
            ..Default::default()
        }
    }

    #[test]
    fn every_pushed_body_is_kept_where_a_rewind_can_find_it() {
        let d = tempfile::tempdir().unwrap();
        let h = FunctionHistory::at(d.path());
        record_locally(
            &h,
            &[
                payload("verify", "fn verify() { old() }", "h1"),
                payload("sign", "fn sign() { old() }", "h2"),
            ],
        );

        let verify = h.differing("src/auth.rs", "verify", None);
        assert_eq!(verify.len(), 1);
        assert_eq!(verify[0].body, "fn verify() { old() }");
        assert_eq!(verify[0].content_hash, "h1");
        assert_eq!(h.differing("src/auth.rs", "sign", None).len(), 1);
    }

    #[test]
    fn a_body_that_was_sealed_or_is_empty_is_not_a_state_worth_keeping() {
        let d = tempfile::tempdir().unwrap();
        let h = FunctionHistory::at(d.path());
        // W6 seals the body into ciphertext and clears `body`. There is
        // nothing left there to restore a function to.
        let mut sealed = payload("verify", "", "h1");
        sealed.body_ciphertext_b64 = Some("Zm9v".into());
        record_locally(&h, &[sealed, payload("blank", "   \n ", "h2")]);

        assert!(h.differing("src/auth.rs", "verify", None).is_empty());
        assert!(h.differing("src/auth.rs", "blank", None).is_empty());
    }

    #[test]
    fn nothing_to_push_records_nothing_and_does_not_create_a_directory() {
        let d = tempfile::tempdir().unwrap();
        let inner = d.path().join("history");
        record_locally(&FunctionHistory::at(&inner), &[]);
        assert!(!inner.exists());
    }

    /// The whole point of recording here is that it happens whether or not
    /// the push is allowed to go anywhere. A privacy policy that refuses to
    /// ship code off the box has no opinion about a file written next to the
    /// code it came from, and a repo with no cloud token still deserves a
    /// history it can be rewound from. If either gate ever moves above the
    /// record, this is the test that says so.
    #[test]
    fn the_record_is_taken_before_every_gate_that_can_refuse_the_push() {
        let src = include_str!("live_sync.rs");
        let start = src
            .find("pub fn push_function_bodies(")
            .expect("push_function_bodies is still here");
        let body = &src[start..];

        let record = body.find("record_locally(").expect("the push still records locally");
        let privacy = body.find("allows_code_sync()").expect("the privacy gate is still here");
        let token = body.find("No cloud token configured").expect("the token check is still here");

        assert!(record < privacy, "the privacy gate must not decide whether a rewind has a history");
        assert!(record < token, "a repo with no cloud token still records its own function history");
    }
}

#[cfg(test)]
mod zone_url_tests {
    use super::{released_or_not, zone_check_url};

    #[test]
    fn a_zone_check_url_encodes_the_repo_and_the_file() {
        assert_eq!(
            zone_check_url("https://cloud.example/", "Owner/Repo", "src/auth/login.rs"),
            "https://cloud.example/api/v1/live/zones/check?repo=Owner%2FRepo&file_path=src%2Fauth%2Flogin.rs",
        );
        // Each of these would otherwise end the value early or change it.
        let url = zone_check_url("https://c", "o/r", "a b&file_path=x#y+z?.rs");
        assert_eq!(url, "https://c/api/v1/live/zones/check?repo=o%2Fr&file_path=a%20b%26file_path%3Dx%23y%2Bz%3F.rs");
        assert_eq!(url.matches('&').count(), 1, "one separator, the one between the two values");
    }

    #[test]
    fn a_release_that_removed_nothing_is_not_a_release() {
        assert!(released_or_not(serde_json::json!({"status": "ok", "deleted": false})).is_err());
        assert!(released_or_not(serde_json::json!({"status": "ok", "deleted": true})).is_ok());
        // An answer that does not say is taken at its word, as before.
        assert!(released_or_not(serde_json::json!({"status": "ok"})).is_ok());
    }
}

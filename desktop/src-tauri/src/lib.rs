//! Aura desktop shell — Tauri 2 entry point.
// build-marker: v0.2.3-icon-fix-20260516
//!
//! Each `cmd_*` module groups one slice of the IPC surface so the invoke
//! handler stays declarative. Adding a new command = add a `#[tauri::command]`
//! in the right module + register it in `generate_handler!` below.
//!
//! W1: aura_status (engine smoke test)
//! W2: cmd_files — list_dir / read_file / write_file / git_status / git_diff

mod agent_event_listener;
mod agent_installs;
mod agent_mutation_guard;
mod agent_policy;
mod agent_pty_tap;
mod agent_session_title;
mod api_spend;
mod aurawatch_agentcli;
mod aurawatch_inference;
// AWS request signing, shared by the Bedrock brain and the managed-place
// driver. Not behind either one's feature: two callers in two subsystems is
// what makes it a crate-level primitive rather than a brain's private helper.
mod aws_sigv4;
mod blocking;
mod child_reaper;
mod helper_budget;
mod cli_bridge;
mod fs_atomic;
mod text;
mod cmd_agent_auth;
mod cmd_agent_config_sync;
mod cmd_agent_history;
mod cmd_agent_skills;
mod cmd_brain;
mod acp_agents;
mod cmd_brain_chat;
mod cmd_agent_pty;
mod cmd_agent_stream;
mod cmd_agent_versions;
mod cmd_agents;
mod cmd_atlas;
mod cmd_aura;
mod cmd_aura_track;
mod cmd_aura_fs;
mod cmd_aurawatch;
mod cmd_browser;
mod cmd_capture;
mod cmd_carryover;
mod cmd_change_note;
mod cmd_change_summary;
mod change_warm;
mod cloud_endpoint;
mod cmd_symbol_impact;
mod cmd_commons_app;
mod cmd_changes;
mod cmd_cloud_auth;
mod cmd_cloud_admin;
mod cmd_aura_computer;
mod cmd_pair_computer;
mod cmd_cloud_github;
mod cmd_cloud_me_github;
mod cmd_cloud_billing;
mod cmd_cloud_jobs;
mod cmd_cloud_access;
mod cmd_cloud_members;
mod cmd_cloud_orgs;
mod cmd_cloud_runners;
mod cmd_cloud_team;
mod cmd_cloud_handoff;
mod cmd_editor_remote;
mod cmd_cloud_pokes;
mod cmd_cloud_agent_credentials;
mod cmd_cloud_agent_signin;
mod cloud_box_people;
mod cmd_cloud_box_chat;
mod cmd_cloud_moved;
mod cmd_cloud_box_brain;
mod cmd_cloud_box_history;
mod cmd_cloud_box_open;
mod cmd_cloud_workspaces;
mod cmd_cloud_workspace_live;
mod cmd_cloud_feedback;
mod cloud_turn_keys;
mod cmd_kg;
mod cmd_kg_features;
mod cmd_kg_flows;
mod cmd_chat_export;
mod claude_live_session;
mod cmd_claude_sessions;
mod cmd_claude_usage;
mod cmd_codex_sessions;
mod cmd_conflicts;
mod cmd_kimi_sessions;
mod cmd_opencode_sessions;
mod cmd_pi_sessions;
mod cmd_daemon;
mod cmd_device;
mod cmd_doctor_cli;
mod cmd_verify_intent;
mod cmd_editors;
mod cmd_branch_sync;
mod cmd_files;
// Pure readers of git's output, shared by the local commands and their
// remote-workspace twins (AURA-1306).
mod git_parse;
// AURA-1296 — "Reset chat → Also reset files".
mod cmd_reset_files;
mod cmd_integrations;
mod cmd_sample;
mod cmd_lane;
mod cmd_loop;
mod cmd_manager;
mod cmd_mcp_servers;
mod cmd_meta_plane;
mod cmd_repo_publish;
mod cmd_worktree_plane;
mod integrations;
mod jsonl_tail;
mod mcp_http_transport;
mod mcp_oauth;
mod cmd_memory;
mod cmd_mobile_waitlist;
mod cmd_models;
mod cmd_modes;
mod cmd_op;
mod cmd_orchestrator;
mod cmd_permission;
mod permission_bridge;
/// Aura's answer when a hosted agent asks to write a file or run a tool.
mod host_policy;
mod cmd_clipboard;
mod cmd_clips;
mod cmd_profiles;
mod clips_watch;
mod cloud_inbox;
mod cloud_org;
mod cloud_org_token;
mod cloud_session_sync;
mod cmd_lounge;
mod cmd_permission_socket;
mod cmd_plugin;
mod cmd_plugin_proxy;
mod cmd_plugin_realtime;
mod cmd_plugin_secrets;
mod cmd_projects;
mod cmd_prompts;
mod cmd_repo_identity;
mod cmd_repo_settings;
mod import;
mod recorded_reason;
mod repo_identity;
mod cmd_pr_rerun;
mod cmd_prs;
mod cmd_pr_merge_state;
mod cmd_native_term;
mod cmd_pty;
mod cmd_run;
mod run_sniff;
mod cmd_search;
mod cmd_sentinel;
mod cmd_session_live;
mod cmd_notes;
mod cmd_note_folders;
mod cmd_notes_sync;
mod cmd_page_comments;
mod cmd_openai_compat;
mod cmd_settings;
mod cmd_settings_prefs;
mod cmd_terminal_profiles;
mod cmd_soundboard;
mod cmd_taste;
mod cmd_tasks;
mod task_store;
mod cmd_tasks_activity;
mod cmd_tasks_sync;
mod cmd_tasks_bulk;
mod cmd_tasks_comments;
mod cmd_tasks_cycles;
mod cmd_tasks_modules;
mod cmd_tasks_relations;
mod cmd_team;
mod cmd_team_notes;
mod cmd_identity;
mod cmd_identity_avatar;
mod cmd_fallback_avatar;
mod notify;
mod cmd_dialog;
mod cmd_team_upload;
mod cmd_watcher;
mod cmd_window;
mod cmd_emoji;
mod cmd_workspace_launch;
mod cmd_workspace_scripts;
mod workspace_scripts;
mod cmd_automations;
mod cmd_mission;
mod cloudbox;
mod cmd_machines;
mod place_make;
mod place_roster;
mod cmd_remote;
mod cmd_remote_connect;
mod cmd_remote_devices;
mod cmd_remote_relay;
mod cmd_team_presence;
pub mod provisioner;
mod cmd_resources;
mod cmd_zones;
mod crash;
mod deep_link;
mod hud;
mod ide_bridge;
mod last_resort;
mod manager;
mod menu;
mod model_discovery;
mod os_notify;
mod tray;
mod op_log;
mod plugin_exchange;
mod plugin_host;
mod telemetry;
mod telemetry_guard;
mod pty_emit;
// Only macOS/iOS split the page into its own process, so only they can have
// it taken away; Tauri's hook does not exist elsewhere.
#[cfg(any(target_os = "macos", target_os = "ios"))]
mod renderer_recovery;
mod watchdog;
/// Keeps the Mac responsive while agents run: slows background agents Aura
/// started when the Mac is strained.
mod mac_governor;
mod watchdog_sample;
pub mod pty_daemon;
mod pty_io;
mod pty_reap;
mod secret_store;
pub mod spawn_dir;
#[cfg(test)]
mod test_home;
mod nested_repos;
mod warm_start;
mod worktree;
mod worktree_bring;
mod worktree_continue;
mod worktree_recover;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use aura_blockstore::{BlockFilter, BlockStore};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, Wry};

/// Set the moment the user picks a *real* quit (menu-bar "Quit Aura" or
/// ⌘Q). While false, closing the main window's red button only hides it to
/// the menu bar so the always-on-top HUD keeps working — see the
/// `on_window_event` handler in `run()`.
static QUITTING: AtomicBool = AtomicBool::new(false);

/// Tear the app down for good. Called from the tray's "Quit Aura" item.
pub fn request_quit(app: &AppHandle<Wry>) {
    QUITTING.store(true, Ordering::SeqCst);
    app.exit(0);
}

#[derive(Serialize)]
struct AuraStatus {
    db_path: String,
    initialized: bool,
    block_count: Option<usize>,
    schema_version: Option<i64>,
    channel: &'static str,
}

#[tauri::command]
async fn aura_status() -> AuraStatus {
    crate::blocking::run(move || {
        let db_path = default_db_path();
        let path_str = db_path.to_string_lossy().into_owned();

        if !db_path.exists() {
            return AuraStatus {
                db_path: path_str,
                initialized: false,
                block_count: None,
                schema_version: None,
                channel: "shell-w2",
            };
        }

        match BlockStore::open(&db_path) {
            Ok(store) => {
                let count = store
                    .list_blocks(&BlockFilter::default())
                    .map(|v| v.len())
                    .unwrap_or(0);
                AuraStatus {
                    db_path: path_str,
                    initialized: true,
                    block_count: Some(count),
                    schema_version: Some(aura_blockstore::SCHEMA_USER_VERSION as i64),
                    channel: "shell-w2",
                }
            }
            Err(_) => AuraStatus {
                db_path: path_str,
                initialized: false,
                block_count: None,
                schema_version: None,
                channel: "shell-w2",
            },
        }
    })
    .await
}

fn default_db_path() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME") {
        let mut p = PathBuf::from(home);
        p.push(".aura");
        p.push("store.db");
        p
    } else {
        PathBuf::from(".aura/store.db")
    }
}

/// GUI apps on macOS launched from Finder/Dock don't inherit the user's
/// shell PATH, so spawning `claude`/`gemini`/`ollama` fails with "binary
/// missing in PATH" even when those tools work fine in a terminal. Fix:
/// before any subprocess spawn, exec the user's login shell once and
/// adopt its PATH. No-op on Linux/Windows where launchers inherit env.
#[cfg(target_os = "macos")]
fn fix_path_for_gui_macos() {
    use std::process::Command;
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());
    // AURA-1297: a GUI app never sees the login shell's GitHub Enterprise
    // settings, so `gh` inside the app would silently talk to github.com.
    // Read PATH plus GH_HOST / GH_ENTERPRISE_TOKEN / GH_TOKEN in one shell
    // spawn and import any that are set there but not here.
    const GH_VARS: [&str; 3] = ["GH_HOST", "GH_ENTERPRISE_TOKEN", "GH_TOKEN"];
    let Ok(out) = Command::new(&shell)
        .args([
            "-ilc",
            r#"printf '%s\n' "$PATH" "$GH_HOST" "$GH_ENTERPRISE_TOKEN" "$GH_TOKEN""#,
        ])
        .output()
    else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut lines = stdout.lines().map(str::trim);
    let p = lines.next().unwrap_or("").to_string();
    for (key, value) in GH_VARS.iter().zip(lines) {
        let already = std::env::var(key).map(|v| !v.trim().is_empty()).unwrap_or(false);
        if !value.is_empty() && !already {
            std::env::set_var(key, value);
        }
    }
    // end AURA-1297
    if p.is_empty() {
        return;
    }
    let current = std::env::var("PATH").unwrap_or_default();
    // Merge: prefer login PATH order, append any GUI-only entries we don't
    // already have so we don't accidentally drop /usr/bin etc.
    let mut seen: std::collections::HashSet<&str> = p.split(':').collect();
    let mut merged = p.clone();
    for seg in current.split(':') {
        if !seg.is_empty() && !seen.contains(seg) {
            merged.push(':');
            merged.push_str(seg);
            seen.insert(seg);
        }
    }
    std::env::set_var("PATH", merged);
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // First, before a runtime or a window exists: a thread inherits the signal
    // mask of whoever created it, so this is the only moment at which blocking
    // SIGCHLD here covers every thread the app will go on to spawn.
    child_reaper::confine_sigchld();

    // Capture panics from any thread into ~/.aura/aura-shell-crashes/<ts>.json
    // before the renderer dies. Frontend reads them on next launch.
    crash::install_panic_hook();

    #[cfg(target_os = "macos")]
    fix_path_for_gui_macos();

    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        // `aura://session/<id>` from outside the app — the console's "Resume
        // in app" has been writing that link since it shipped, and until now
        // nothing here answered it.
        .plugin(tauri_plugin_deep_link::init())
        .manage(deep_link::Pending::default())
        .manage(cmd_pty::PtyRegistry::new())
        .manage(cmd_agent_pty::AgentPtyRegistry::new())
        .manage(workspace_scripts::ScriptRegistry::default())
        .manage(agent_mutation_guard::GuardRegistry::new())
        .manage(agent_mutation_guard::EditorWriteTracker::new())
        .manage(cmd_daemon::DaemonHandle::new())
        .manage(cmd_watcher::WatcherRegistry::new())
        .manage(change_warm::CommitWatchRegistry::new())
        .manage(cmd_aura::AuraLiveRegistry::new())
        .manage(cmd_aurawatch::WatchRegistry::new())
        .manage(cmd_agent_stream::ChildRegistry::new())
        .manage(acp_agents::AcpAgents::load())
        .manage(cmd_permission::PermissionRegistry::new())
        .manage(cli_bridge::BridgeRegistry::new())
        .manage(cmd_manager::ManagerRuntime::new())
        .manage(cmd_projects::ProjectRegistryHandle::new())
        .manage(cmd_prompts::PromptStore::new())
        .manage(std::sync::Arc::new(agent_event_listener::AgentEventListenerState::default()))
        .manage(std::sync::Arc::new(agent_event_listener::GateRegistry::new()))
        .manage(cmd_agent_versions::AgentVersionStore::new())
        .manage(cmd_remote::RemoteState::default())
        .manage(cmd_remote_relay::RemoteRelayState::default())
        .manage(cmd_session_live::SessionLiveState::new())
        .manage(cmd_plugin::build_state(None))
        .manage(cmd_openai_compat::OpenAiCompatRegistry::new())
        .manage(cmd_brain_chat::BrainStreamRegistry::new())
        .manage(cmd_browser::BrowserManager::new())
        .manage(cmd_native_term::NativeTermManager::new())
        .manage(std::sync::Arc::new(ide_bridge::IdeBridgeState::new()))
        .manage(std::sync::Arc::new(
            crate::manager::dispatcher::DispatcherState::new(),
        ));

    // macOS and iOS draw the page in a process of their own, which the kernel
    // is free to kill when the machine runs out of memory — leaving this
    // process alive behind a blank window and no crash report anywhere.
    // Tauri's default is to leave it blank. See `renderer_recovery`.
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    let builder =
        builder.on_web_content_process_terminate(renderer_recovery::on_renderer_terminated);

    builder
        .setup(|app| {
            // Native menubar (macOS) + the `menu:<id>` router every platform
            // needs for the HUD's popup menus. `menu::install` owns that split
            // — on Linux/Windows an app-wide menu becomes a second bar drawn
            // INSIDE our window, so only the router goes on there.
            menu::install(app)?;
            // Attach Aura's gate to hosted agents before any brain can be
            // built. An agent whose writes reached disk before this ran
            // would be the one edit nobody snapshotted, so it goes first.
            host_policy::install(app.handle());
            // Refresh the fleet agent-CLI config policy in the background so the
            // NEXT agent spawn sees the latest remote rules (this run uses the
            // last cache or the built-in floor). Best-effort: offline / non-200
            // is a no-op. See `agent_policy` for the repair this enforces (e.g.
            // codex `service_tier = "priority"` → `flex`).
            tauri::async_runtime::spawn(async {
                agent_policy::refresh_remote().await;
            });
            // A sign-in token is minted for one org. If the app was left acting
            // as another (an org switch on an older build only moved the
            // name), every org-scoped call is refused with a bare 403 and Home,
            // Billing and Connected GitHub all lock. Put them back in step
            // before the first window asks for anything.
            tauri::async_runtime::spawn(async {
                if let Err(e) = cloud_org_token::mend().await {
                    tracing::warn!(target: "cloud::org", "token and org not reconciled at start: {e}");
                }
            });
            // Work out which `aura` on this machine we can actually talk to,
            // before anything asks. The probe costs two subprocess spawns and
            // the answer is cached for the process, so paying it on a startup
            // thread keeps it off whichever passthrough happens to run first.
            // The log line is the record of which binary a session used —
            // "it ran the old one in /usr/local/bin" is otherwise invisible.
            std::thread::spawn(|| {
                let bin = crate::agent_event_listener::resolve_aura_bin();
                tracing::info!(bin = %bin, "resolved aura CLI");
            });
            // A saved brain choice that names a brain this build no longer
            // offers is dropped from the file once, so the next turn runs on
            // the first agent or key the user has set up and the file says so.
            std::thread::spawn(|| {
                match crate::manager::brain::settings::migrate_retired_providers() {
                    Ok(true) => tracing::info!("dropped a retired brain from brain settings"),
                    Ok(false) => {}
                    Err(e) => tracing::warn!(error = %e, "brain settings migration skipped"),
                }
            });
            // Menu-bar (tray) presence + the ⌃⌘A floating HUD. The tray
            // keeps Aura resident in the menu bar so the always-on-top HUD
            // can be summoned even when the main window is hidden; the
            // global shortcut is registered from Rust so it fires
            // regardless of which app is focused. Both degrade gracefully
            // (warn + continue) so a tray/shortcut failure never blocks
            // the rest of startup.
            if let Err(e) = tray::build(app) {
                tracing::warn!(error = %e, "menu-bar tray init failed");
            }
            // Notification Center: install the delegate and register the chat
            // Reply category before anything can post. Doing this at startup is
            // also what puts Aura in System Settings › Notifications at all —
            // the old plugin path never registered, so there was no row and no
            // switch, which is why team messages arrived in silence.
            os_notify::init(app.handle());
            // A copy made by any path can say when its build has arrived.
            warm_start::install(app.handle());
            // Claim `aura://` and start collecting. Installed after the
            // window exists so a link that launched the app can bring it
            // forward, and before anything long-running so a cold-start URL
            // is already waiting when the webview asks.
            deep_link::install(app.handle());
            // Seed the HUD master switch from persisted Settings BEFORE the
            // ⌃⌘A shortcut is live, so a user who turned the HUD off stays off
            // across restarts (the tray + shortcut register unconditionally;
            // the gate lives in hud::toggle/show).
            // Watch the main thread. A frozen window is the one failure the
            // app used to handle worse than a crash — no report, no toast, and
            // Force Quit as the only way out. See `watchdog.rs` for the AppKit
            // deadlock that motivates it.
            watchdog::install(app.handle());
            mac_governor::install(app.handle());
            hud::seed_enabled(cmd_settings_prefs::load_app_settings().hud.enabled);
            hud::register_shortcut(app);
            // macOS window vibrancy: give the MAIN window a frosted
            // NSVisualEffectView backing so the translucent sidebar column
            // reads as live desktop-blur glass, while editor/chat/diff panes
            // keep solid backgrounds. The React side flags
            // `document.documentElement.vibrancy` (main window + macOS only) so
            // styles.css punches the shell wrappers transparent. If the frost
            // or that class is absent, the opaque shell simply covers it —
            // the window can never render black or see-through.
            #[cfg(target_os = "macos")]
            if let Some(win) = app.get_webview_window("main") {
                hud::apply_main_window_vibrancy(&win);
            }
            // Boot the UNIX-socket server that the aura-shell-mcp shim
            // talks to. Single listener for the whole shell — every
            // claude process spawned via cmd_agent_stream points at it.
            cmd_permission_socket::start(app.handle().clone());
            // Advertise Aura as an IDE that coding-agent CLIs can drive, so an
            // agent in a tab can open files and put a proposed change in front
            // of you as a real diff instead of pasting it as terminal text.
            // Best-effort: if the port or the lock file is unavailable the
            // agent simply runs without tab control, which is where it was
            // before this existed.
            {
                let handle = app.handle().clone();
                let bridge = app
                    .state::<std::sync::Arc<ide_bridge::IdeBridgeState>>()
                    .inner()
                    .clone();
                tauri::async_runtime::spawn(async move {
                    if let Err(e) = ide_bridge::start(handle, bridge).await {
                        tracing::warn!("ide bridge did not start: {e}");
                    }
                });
            }
            // Stash the app handle on the Manager runtime so sessions
            // re-loaded from disk after a restart can spawn their own
            // tick loops without requiring an active Tauri command.
            app.state::<cmd_manager::ManagerRuntime>()
                .set_app(app.handle().clone());
            // Watch the user's screenshot output dir (macOS default
            // ~/Desktop, plus the configured location if different)
            // and copy any new system screenshot into ~/.aura/clips/
            // automatically. Saves the user from "screenshot, then
            // paste into Aura" — the file just appears in the tray
            // ready to drag.
            clips_watch::start(app.handle().clone());
            // The return leg of a cloud handover. When a chat sends work to a
            // machine it stamps its own session id on the board row; this
            // watches those rows and puts a note back in the conversation when
            // the work settles — the branch and commit it landed on, or the
            // runner's own reason for stopping. Without it the conversation
            // that handed the work over is the one place the outcome never
            // reaches. Silent whenever the board can't be read (signed out,
            // offline): a watcher that can't ask must not guess.
            manager::brain::handback::start(app.handle().clone());
            // Boot the loopback HTTP listener for the OSC 777 fallback
            // channel (T2.3). Bind happens in tokio so this returns
            // immediately; the URL appears on the managed state once
            // bound, and `cmd_agent_pty::agent_pty_open` reads it
            // lazily per spawn.
            {
                let app_for_listener = app.handle().clone();
                let state = app
                    .state::<std::sync::Arc<agent_event_listener::AgentEventListenerState>>()
                    .inner()
                    .clone();
                let gates = app
                    .state::<std::sync::Arc<agent_event_listener::GateRegistry>>()
                    .inner()
                    .clone();
                tauri::async_runtime::spawn(async move {
                    agent_event_listener::spawn(app_for_listener, state, gates).await;
                });
            }
            // Jira pull-mirror background poller. Wakes every 5 min, runs
            // `integrations_jira_sync_now` across every configured
            // mirror, and emits `aura:integrations:jira:synced` so the
            // settings tab can refresh its "Last synced" chip without a
            // user-triggered refetch. Errors are logged at warn level
            // and never surfaced to the renderer — the user-driven
            // "Sync now" button is the canonical surface for diagnosis.
            {
                let app_for_poller = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    // Brief warmup so a fresh launch doesn't race the
                    // keychain unlock / state-file write that the first
                    // OAuth flow performs.
                    tokio::time::sleep(std::time::Duration::from_secs(20)).await;
                    loop {
                        // Auto-discovery pass — only fires when the user
                        // turned on auto-mirror. Picks up newly-created
                        // Jira projects so they start syncing on the
                        // *next* cycle (this cycle's `sync_now` already
                        // covers their backlog of issues).
                        if let Err(e) =
                            cmd_integrations::integrations_jira_auto_discover_tick().await
                        {
                            tracing::warn!(error = %e, "jira auto-discovery skipped");
                        }
                        match cmd_integrations::integrations_jira_sync_now(None).await {
                            Ok(outcomes) if !outcomes.is_empty() => {
                                let _ = app_for_poller
                                    .emit("aura:integrations:jira:synced", &outcomes);
                            }
                            Ok(_) => { /* nothing to sync — quiet */ }
                            Err(e) => tracing::warn!(error = %e, "jira poll cycle failed"),
                        }
                        tokio::time::sleep(std::time::Duration::from_secs(300)).await;
                    }
                });
            }
            // The idle sweep: stop the machines Aura made that nobody is using.
            //
            // A timer rather than an event, because the thing being detected is
            // the ABSENCE of activity and nothing emits that. Almost every pass
            // ends in the `0600` machine book with nothing dialled — this
            // laptop, the boxes you brought and everything opened recently are
            // ruled out from a file on disk — so the cost of running it every
            // five minutes on an install with no managed machines is a read of a
            // small JSON file.
            //
            // The warmup is longer than the others' on purpose: a member who
            // just launched the app is about to open something, and a sweep that
            // fired first would stop the machine they were reaching for.
            //
            // Failures are logged and never shown. The sweep is a bill-saving
            // background chore, and a toast about a cloud that refused a stop is
            // a toast about somebody else's afternoon; the Sleep control on the
            // place itself is where a person asks and gets told.
            {
                let app_for_sweep = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(120)).await;
                    loop {
                        match manager::brain::place_sleep::places_sleep_idle().await {
                            Ok(slept) if !slept.is_empty() => {
                                tracing::info!(count = slept.len(), "put idle places to sleep");
                                // So every open roster, rail and panel redraws
                                // the place as asleep at the moment it becomes
                                // asleep, rather than the next time somebody
                                // tries to reach it and gets nothing.
                                let _ = app_for_sweep.emit("aura:places:slept", &slept);
                            }
                            Ok(_) => { /* nothing idle — the ordinary pass */ }
                            Err(e) => tracing::warn!(error = %e, "idle sweep skipped"),
                        }
                        tokio::time::sleep(manager::brain::place_sleep::SWEEP_EVERY).await;
                    }
                });
            }
            // Anonymous product telemetry: record this launch and forward any
            // crash reports queued from a previous run. Fully consent-gated and
            // key-gated inside telemetry::on_startup — a no-op until the user
            // has answered the first-run prompt (and a no-op forever in builds
            // with no PostHog key baked in).
            telemetry::on_startup();

            // Automations scheduler: a single restart-safe background task that
            // fires each enabled "When → do that" recipe across the user's open
            // projects while Aura is on. Runs through the same real Crew / notes
            // / tasks / reviewer paths the rest of the app uses.
            cmd_automations::spawn_scheduler(app.handle().clone());

            // Laptop presence: a single always-on beacon so this desktop
            // shows up in the phone's "Your laptops" list (online/offline +
            // one-tap connect / wake). Independent of the relay — it runs
            // whenever the app is open. No-op until the user signs in to
            // cloud, and self-heals if the cloud predates the feature.
            cmd_remote_devices::spawn_presence_heartbeat(app.handle().clone());

            // Team presence: the OTHER heartbeat — this person to their
            // teammates, not this machine to its owner. Until now the only
            // writer of `live_sessions` was a foreground `aura live`, so every
            // team's "Online now" panel read zero forever even though everyone
            // had Aura open. Advertises the active project only.
            cmd_team_presence::spawn_team_presence_heartbeat(app.handle().clone());

            // Session sync: continuously publish live interactive agent
            // sessions (Claude Code, Gemini, Codex, Cursor) to the cloud so the
            // paired phone's Workspaces feed shows them. The Manager path only
            // registered its own sessions; agent-PTY tabs had no cloud
            // registration, so a Claude session on the desktop never surfaced
            // on mobile. No-op until signed in; drops closed sessions via the
            // cloud's own staleness filter.
            cloud_session_sync::spawn_session_heartbeat(app.handle().clone());

            // Roster sync: push every registered project as a bare repo row so
            // the phone's repo switcher is populated from all workspaces the
            // user has opened — not just ones with a live session this run.
            // Replaces the hand-run backfill; idempotent + unmetered + a no-op
            // when signed out. `projects_register` keeps it fresh per open.
            cloud_session_sync::spawn_roster_sync();

            // Transcript backfill: seed recently-active Manager sessions' earlier
            // turns to the cloud once, so a paired phone opening a session shows
            // its history instead of "No transcript synced yet". Runs after the
            // heartbeat/roster ticks so the cloud rows exist; each session passes
            // a cloud-empty guard, so it's a no-op for anything already synced and
            // signed-out end to end.
            cmd_manager::spawn_startup_transcript_backfill(app.handle().clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            aura_status,
            os_notify::os_notify,
            os_notify::os_notify_available,
            deep_link::deep_link_take,
            cmd_automations::automations_list,
            cmd_automations::automation_create,
            cmd_automations::automation_update,
            cmd_automations::automation_delete,
            cmd_automations::automation_run_now,
            cmd_automations::automation_set_enabled,
            cmd_mission::mission_state,
            cmd_atlas::read_atlas,
            cmd_files::list_dir,
            cmd_files::read_file,
            cmd_files::read_file_base64,
            cmd_files::write_file,
            cmd_files::fs_create_file,
            cmd_files::fs_create_folder,
            cmd_files::fs_rename,
            cmd_files::fs_delete,
            cmd_files::fs_reveal_in_finder,
            cmd_editors::editors_list,
            cmd_editors::editors_icons,
            cmd_editors::editor_open,
            cmd_files::fs_find_files,
            cmd_search::fs_grep_content,
            cmd_search::fs_replace_in_files,
            cmd_search::fs_grep_symbol,
            cmd_search::app_bundle_location,
            cmd_files::git_status,
            cmd_files::git_diff,
            cmd_files::git_diff_at_commit,
            cmd_files::git_diff_base,
            cmd_files::home_dir,
            cmd_files::current_dir,
            cmd_files::git_branch,
            cmd_files::git_branches,
            cmd_files::git_branches_rich,
            cmd_files::git_checkout,
            cmd_files::git_create_branch,
            cmd_files::git_remote_origin,
            cmd_repo_identity::repo_identity_get,
            cmd_repo_identity::repo_identity_bind,
            cmd_files::git_last_commit_age,
            cmd_files::git_show_head,
            cmd_files::git_blame_lines,
            cmd_files::git_stage,
            cmd_files::git_unstage,
            cmd_files::git_commit,
            cmd_files::git_discard,
            // AURA-1296
            cmd_reset_files::git_reset_files,
            cmd_files::git_status_v2,
            cmd_files::git_commit_file_stats,
            cmd_files::git_show_commit,
            cmd_files::git_worktree_list,
            cmd_files::git_worktree_add,
            cmd_files::git_worktree_rebase,
            cmd_files::git_worktree_remove,
            cmd_files::git_branch_diff_files,
            cmd_files::git_branch_diff_file,
            cmd_files::git_merge_branch,
            cmd_files::git_push,
            cmd_files::git_pull,
            cmd_files::git_fetch,
            cmd_files::git_sync,
            cmd_files::git_clone,
            cmd_files::git_init,
            cmd_files::scaffold_template,
            cmd_sample::seed_sample_project,
            cmd_files::git_ahead_behind,
            cmd_branch_sync::git_target_sync,
            cmd_branch_sync::git_fast_forward,
            cmd_pr_merge_state::pr_merge_state,
            cmd_window::window_set_traffic_light_position,
            cmd_window::window_set_traffic_lights_hidden,
            cmd_window::window_start_drag,
            cmd_emoji::open_system_emoji_picker,
            cmd_dialog::dialog_pick,
            cmd_commons_app::commons_app_fetch,
            worktree::worktree_resolve_ref,
            worktree::worktree_create_managed,
            worktree::worktree_remove_managed,
            nested_repos::nested_repos_list,
            nested_repos::nested_repos_dirty,
            worktree::worktree_resolve_path,
            worktree_bring::worktree_bring,
            worktree_recover::worktree_scan_lost,
            worktree_recover::worktree_reattach,
            worktree_recover::worktree_prune_ghosts,
            cmd_workspace_launch::workspace_launch,
            cmd_workspace_scripts::workspace_scripts_state,
            warm_start::workspace_warm_state,
            cmd_workspace_scripts::workspace_script_log,
            cmd_workspace_scripts::workspace_script_run,
            cmd_workspace_scripts::workspace_script_stop,
            cmd_workspace_scripts::workspace_archive_script,
            cmd_lane::lane_spawn,
            cmd_lane::lane_list,
            cmd_lane::lane_discard,
            cmd_agent_versions::agents_versions_get,
            agent_installs::agents_installs_get,
            pty_daemon::pty_daemon_ping,
            pty_daemon::pty_daemon_enabled,
            cmd_agents::agent_discover,
            cmd_agents::agents_list,
            cmd_agents::agents_reload,
            cmd_agent_skills::agent_skills_list,
            cmd_agents::agent_send,
            cmd_agents::agent_send_streaming,
            cmd_agent_pty::agent_pty_open,
            cmd_agent_pty::agent_pty_list,
            cmd_agent_pty::agent_pty_send_prompt,
            cmd_agent_pty::agent_pty_write,
            cmd_agent_pty::agent_pty_resize,
            cmd_agent_pty::agent_pty_replay,
            cmd_agent_pty::agent_pty_replay_bytes,
            cmd_agent_pty::agent_pty_title,
            cmd_agent_pty::agent_pty_history,
            cmd_agent_pty::agent_pty_is_alive,
            cmd_agent_pty::agent_pty_idle_status,
            cmd_agent_pty::agent_pty_close,
            cmd_agent_pty::pty_list_alive,
            cmd_agent_pty::pty_pre_relaunch_signal,
            cmd_profiles::agent_profile_list,
            cmd_profiles::agent_profile_create,
            cmd_profiles::agent_profile_delete,
            cmd_profiles::git_profile_list,
            cmd_profiles::git_profile_upsert,
            cmd_profiles::git_profile_delete,
            cmd_profiles::workspace_profile_get,
            cmd_profiles::workspace_profile_set,
            cmd_agent_stream::agent_stream_send,
            acp_agents::acp_agents_list,
            acp_agents::acp_agent_install,
            acp_agents::acp_agent_uninstall,
            acp_agents::acp_agent_sessions,
            acp_agents::acp_agent_forget_sign_in,
            cmd_agent_stream::agent_stream_interrupt,
            cmd_permission::permission_respond,
            cmd_permission::permission_list_pending,
            cmd_chat_export::chat_export_to_claude_code,
            cmd_chat_export::chat_export_for_agent,
            cmd_codex_sessions::codex_latest_session,
            cmd_codex_sessions::codex_rollout_read,
            cmd_kimi_sessions::kimi_wire_read,
            cmd_opencode_sessions::opencode_latest_session,
            cmd_opencode_sessions::opencode_record_read,
            cmd_pi_sessions::pi_latest_session,
            cmd_pi_sessions::pi_session_read,
            cmd_claude_sessions::claude_list_sessions,
            cmd_claude_sessions::claude_load_session,
            cmd_claude_sessions::claude_session_watch,
            cmd_claude_sessions::claude_session_unwatch,
            claude_live_session::agent_pty_claude_session,
            cmd_claude_usage::claude_usage_snapshot,
            cmd_agent_history::agent_history_preroll,
            cmd_pty::pty_open,
            cmd_pty::pty_write,
            cmd_pty::pty_resize,
            cmd_pty::pty_close,
            cmd_pty::pty_replay_bytes,
            cmd_pty::pty_recent_commands,
            cmd_pty::pty_list_alive_plain,
            cmd_pty::scrollback::pty_scrollback_save,
            cmd_pty::scrollback::pty_scrollback_load,
            cmd_pty::scrollback::pty_scrollback_prune,
            cmd_terminal_profiles::terminal_profile_list,
            cmd_terminal_profiles::terminal_profile_get,
            cmd_terminal_profiles::terminal_profile_default,
            cmd_terminal_profiles::terminal_profile_set_default,
            cmd_aura::aura_recent_blocks,
            cmd_aura::aura_cli,
            cmd_capture::aura_capture_status,
            cmd_aura::aura_live_start,
            cmd_aura::aura_live_stop,
            cmd_aura::aura_live_status,
            cmd_aura::aura_live_peers,
            cmd_aura::aura_radar,
            cmd_aura::aura_log_intent,
            cmd_aura::aura_intent_recent,
            cmd_aura::aura_ask,
            cmd_aura::aura_intent_coverage,
            cmd_aura::aura_intent_attribute,
            cmd_aura::aura_intent_split,
            cmd_aura::aura_intent_merge,
            cmd_aura::aura_strict_mode,
            cmd_aura::aura_grants_pending,
            cmd_aura::aura_grant_revoke,
            cmd_aura::aura_snapshot,
            cmd_op::aura_op_recent,
            cmd_op::aura_undo_last,
            cmd_aura_fs::aura_list_waves,
            cmd_aura_fs::aura_read_impacts,
            cmd_aura_fs::aura_resolve_impact,
            cmd_aura_fs::aura_list_snapshots,
            cmd_aura_fs::aura_read_orchestrate,
            cmd_aura_fs::aura_list_conflicts,
            cmd_conflicts::aura_conflicts_list,
            cmd_conflicts::aura_conflicts_record,
            cmd_conflicts::aura_conflicts_resolve,
            cmd_changes::aura_changes_resolve,
            cmd_changes::aura_changes_list,
            cmd_change_note::aura_change_note,
            cmd_change_note::resolve_pr_range,
            cmd_change_note::aura_change_note_cancel,
            cmd_symbol_impact::aura_symbol_impact,
            cmd_kg::aura_kg_build,
            cmd_kg::aura_kg_load,
            cmd_kg::aura_kg_ensure,
            cmd_kg::aura_kg_view,
            cmd_kg::aura_kg_explain,
            cmd_kg::aura_kg_path,
            cmd_kg_features::aura_kg_features,
            cmd_kg_flows::aura_kg_flows,
            cmd_aura_fs::git_diff_stats,
            cmd_aura_fs::git_diff_stats_batch,
            cmd_aura_fs::git_diff_stats_per_file,
            cmd_run::run_detect,
            cmd_aura_fs::cli_detect,
            cmd_doctor_cli::aura_cli_version_check,
            cmd_doctor_cli::aura_cli_install_bundled,
            cmd_doctor_cli::aura_doctor_json,
            cmd_verify_intent::verify_intent_staged,
            cmd_verify_intent::intent_contract_show,
            cmd_verify_intent::restore_deleted_symbol,
            cmd_verify_intent::approve_symbol_removal,
            cmd_verify_intent::recorded_test_summary,
            cmd_agent_auth::claude_auth_status,
            cmd_agent_auth::claude_auth_login,
            cmd_agent_auth::claude_auth_logout,
            cmd_agent_auth::codex_auth_status,
            cmd_agent_auth::codex_auth_login,
            cmd_agent_auth::codex_auth_login_api_key,
            cmd_agent_auth::open_macos_privacy_pane,
            cmd_aura_fs::aura_read_intent_log,
            cmd_aura_fs::aura_read_intent_log_v2,
            cmd_aura_fs::aura_count_intents_today,
            cmd_aura_fs::aura_count_snapshots_today,
            cmd_aura_fs::aura_list_snapshots_v2,
            cmd_aura_fs::aura_read_snapshot,
            cmd_aura_fs::aura_read_audit_log_v2,
            cmd_aura_fs::aura_count_audit_unacked,
            cmd_aura_fs::aura_usage_summary,
            cmd_aura_fs::git_recent_commits,
            cmd_aura_fs::git_commit_graph,
            cmd_aura_fs::git_contributors,
            cmd_aura_fs::aura_semantic_outline,
            cmd_tasks::tasks_list,
            cmd_tasks::tasks_create,
            cmd_tasks::tasks_update,
            cmd_tasks::tasks_step_set,
            cmd_tasks::tasks_delete,
            cmd_tasks::tasks_upsert_external,
            cmd_tasks_sync::tasks_sync_poll,
            cmd_mcp_servers::mcp_servers_discover_agents,
            cmd_mcp_servers::mcp_servers_import_discovered,
            cmd_tasks::sprints_list,
            cmd_tasks::sprints_create,
            cmd_tasks::sprints_update,
            cmd_tasks::sprints_delete,
            cmd_tasks::tasks_mint_bead,
            cmd_tasks::task_views_list,
            cmd_tasks::task_views_upsert,
            cmd_tasks::task_views_delete,
            cmd_tasks::task_views_rename,
            cmd_tasks::task_states_list,
            cmd_tasks::task_states_upsert,
            cmd_tasks::task_states_delete,
            cmd_tasks::task_labels_list,
            cmd_tasks::task_labels_upsert,
            cmd_tasks::task_labels_delete,
            // OO.4 — Plane-style Cycles + Modules registered here so the
            // backend matches the OO.4 frontend wrappers + the new
            // OO.5 features can reach them. The OO.4 commit itself
            // shipped the `.rs` files but missed the registration.
            cmd_tasks_cycles::tasks_cycles_list,
            cmd_tasks_cycles::tasks_cycles_upsert,
            cmd_tasks_cycles::tasks_cycles_delete,
            cmd_tasks_cycles::tasks_cycle_assign,
            cmd_tasks_cycles::tasks_cycle_unassign,
            cmd_tasks_cycles::tasks_cycle_close,
            cmd_tasks_modules::tasks_modules_list,
            cmd_tasks_modules::tasks_modules_upsert,
            cmd_tasks_modules::tasks_modules_delete,
            cmd_tasks_modules::tasks_module_assign,
            cmd_tasks_modules::tasks_module_unassign,
            // OO.5 — Plane-parity Relations + sub-issues + activity
            // log + comments + bulk operations. Activity is emitted
            // implicitly from cmd_tasks / cmd_tasks_comments /
            // cmd_tasks_relations / cmd_tasks_bulk — `tasks_activity_*`
            // is the read surface for that append-only log.
            cmd_tasks::tasks_subtree,
            cmd_tasks_relations::tasks_relations_list,
            cmd_tasks_relations::tasks_relations_create,
            cmd_tasks_relations::tasks_relations_delete,
            cmd_tasks_relations::tasks_relations_for_task,
            cmd_tasks_activity::tasks_activity_list,
            cmd_tasks_activity::tasks_activity_clear,
            cmd_tasks_comments::tasks_comments_list,
            cmd_tasks_comments::tasks_comments_create,
            cmd_tasks_comments::tasks_comments_update,
            cmd_tasks_comments::tasks_comments_delete,
            cmd_tasks_bulk::tasks_bulk_state_change,
            cmd_tasks_bulk::tasks_bulk_assign,
            cmd_tasks_bulk::tasks_bulk_label,
            cmd_tasks_bulk::tasks_bulk_archive,
            cmd_tasks_bulk::tasks_bulk_delete,
            cmd_notes::notes_list,
            cmd_notes::notes_read,
            cmd_notes::notes_write,
            cmd_notes::notes_delete,
            cmd_notes::notes_backlinks,
            cmd_notes::notes_search,
            cmd_notes::notes_archive,
            cmd_notes::notes_set_parent,
            cmd_note_folders::note_folders_list,
            cmd_note_folders::note_folder_create,
            cmd_note_folders::note_folder_rename,
            cmd_note_folders::note_folder_set_color,
            cmd_note_folders::note_folder_reorder,
            cmd_note_folders::note_folder_delete,
            cmd_note_folders::note_set_folder,
            cmd_page_comments::page_comments_list,
            cmd_page_comments::page_comments_add,
            cmd_page_comments::page_comments_resolve,
            cmd_page_comments::page_comments_delete,
            cmd_notes_sync::pages_sync_poll,
            cmd_brain::brain_list_descriptors,
            cmd_brain::brain_session_surface,
            cmd_brain::brain_set_session_mode,
            cmd_brain::brain_get_settings,
            cmd_brain::brain_set_active,
            cmd_brain::brain_set_auto_route,
            cmd_brain::brain_keychain_set,
            cmd_brain::brain_keychain_delete,
            cmd_brain::brain_keychain_has,
            api_spend::brain_api_spend,
            cmd_brain::brain_upsert_provider,
            cmd_brain::brain_remove_provider,
            cmd_brain::brain_configure_cloud,
            cmd_brain::brain_cloud_config_get,
            cmd_brain::manager_list_brains,
            cmd_models::agent_models_list,
            cmd_brain_chat::brain_active_info,
            cmd_brain_chat::brain_chat_turn,
            manager::brain::linked_dirs::linked_dirs_missing,
            cmd_carryover::brain_carryover,
            cmd_brain_chat::brain_chat_cancel,
            cmd_browser::browser_open,
            cmd_browser::browser_navigate,
            cmd_browser::browser_set_bounds,
            cmd_browser::browser_show,
            cmd_browser::browser_hide,
            cmd_browser::browser_back,
            cmd_browser::browser_forward,
            cmd_browser::browser_reload,
            cmd_browser::browser_close,
            cmd_browser::browser_extract,
            cmd_browser::browser_eval,
            cmd_browser::browser_eval_read,
            cmd_browser::browser_reparent,
            cmd_native_term::native_term_open,
            cmd_native_term::attach::native_term_attach,
            cmd_native_term::native_term_set_bounds,
            cmd_native_term::native_term_set_appearance,
            cmd_native_term::native_term_write,
            cmd_native_term::native_term_paste,
            cmd_native_term::native_term_scroll,
            cmd_native_term::native_term_focus,
            cmd_native_term::native_term_select,
            cmd_native_term::native_term_copy,
            cmd_native_term::native_term_context,
            cmd_native_term::native_term_clear,
            cmd_native_term::native_term_select_all,
            cmd_native_term::native_term_find,
            cmd_native_term::native_term_find_step,
            cmd_native_term::native_term_find_clear,
            cmd_native_term::native_term_close,
            ide_bridge::ide_bridge_status,
            ide_bridge::ide_bridge_respond,
            cmd_orchestrator::orchestrator_dispatch_wave,
            cmd_orchestrator::orchestrator_lane_status,
            cmd_orchestrator::orchestrator_cancel_lane,
            cmd_orchestrator::orchestrator_list_active,
            cmd_orchestrator::orchestrator_wave_status,
            cmd_team::team_load,
            cmd_team::team_sync_collaborators,
            cmd_team::repo_github_owner,
            cmd_repo_settings::repo_worktree_settings_get,
            cmd_repo_settings::repo_worktree_settings_set,
            import::import_sources_detect,
            import::import_source_scan,
            import::import_run,
            cmd_team::team_identity,
            cmd_team::team_claim,
            cmd_identity::identity_status,
            cmd_identity::identity_status_all,
            cmd_identity::git_identity_set,
            // Self-picked profile photos (email-keyed, local; falls back to the
            // GitHub avatar then the animal monogram when a person has none).
            cmd_identity_avatar::identity_avatars_get,
            cmd_identity_avatar::identity_avatar_set_from_path,
            cmd_identity_avatar::identity_avatar_clear,
            // Generated portraits for people with no picture at all — fetched
            // once, then owned by this machine (see cmd_fallback_avatar.rs for
            // why they can't simply be linked).
            cmd_fallback_avatar::fallback_avatar_cached,
            cmd_fallback_avatar::fallback_avatar_fetch,
            cmd_team::team_set_admin,
            cmd_team::team_transfer_admin,
            cmd_team::identity_override_get,
            cmd_team::identity_override_set,
            cmd_team::identity_override_clear,
            cmd_team::team_alias_add,
            cmd_team::team_alias_remove,
            cmd_team::canonical_handle_for_email,
            // Duplicate-member suggest + confirm/reject (weak-signal identity
            // reconciliation the auto-merge is too conservative to do alone).
            cmd_team::team_identity_suggest_duplicates,
            cmd_team::team_identity_confirm_duplicate,
            cmd_team::team_identity_reject_duplicate,
            cmd_team::team_status_get,
            cmd_team::team_status_set,
            cmd_team::team_voice_set,
            cmd_team::team_channel_create,
            cmd_team::team_channel_update,
            cmd_team::team_channel_member_add,
            cmd_team::team_channel_member_remove,
            cmd_team::team_channel_admin_set,
            cmd_team::team_channel_tab_add,
            cmd_team::team_channel_tab_remove,
            cmd_team::team_channel_delete,
            cmd_team::chat_list,
            cmd_team::chat_send,
            cmd_team::chat_thread,
            cmd_team::chat_outbox_status,
            cmd_team::chat_resend,
            cmd_team::chat_subscribe_since,
            cmd_team::chat_outbox_drain_kickoff,
            cmd_team::chat_doctor,
            cmd_team::cloud_room_origin,
            cmd_team::cloud_room_token,
            cmd_team_notes::channel_notes_read,
            cmd_team_notes::channel_notes_write,
            cmd_team_notes::team_notes_read,
            cmd_team_notes::team_notes_write,
            cmd_team_notes::notes_feed_list,
            cmd_team_notes::notes_feed_add,
            cmd_team_notes::notes_feed_delete,
            cmd_team_upload::chat_upload_attachment,
            cmd_team_upload::chat_upload_attachment_bytes,
            cmd_team_upload::chat_upload_voice_note,
            cmd_soundboard::soundboard_list,
            cmd_soundboard::soundboard_upload,
            cmd_soundboard::soundboard_read,
            cmd_soundboard::soundboard_delete,
            cmd_cloud_auth::cloud_auth_start,
            cmd_cloud_auth::cloud_auth_poll,
            cmd_cloud_auth::cloud_auth_status,
            cmd_cloud_auth::cloud_auth_logout,
            cmd_cloud_auth::cloud_org_invite,
            cmd_cloud_members::cloud_org_members,
            cmd_cloud_members::cloud_me,
            cmd_cloud_members::cloud_org_member_set_role,
            cmd_cloud_members::cloud_org_member_remove,
            cmd_cloud_members::cloud_repo_member_add,
            cmd_cloud_access::cloud_access_list,
            cmd_cloud_access::cloud_access_grant,
            cmd_cloud_access::cloud_access_revoke,
            cmd_cloud_orgs::cloud_orgs,
            cmd_cloud_orgs::cloud_org_switch,
            cmd_cloud_orgs::cloud_repos,
            cmd_cloud_auth::cloud_pair_create,
            cmd_cloud_admin::cloud_api_keys,
            cmd_cloud_admin::cloud_api_key_create,
            cmd_cloud_admin::cloud_api_key_revoke,
            cmd_cloud_admin::cloud_billing_checkout,
            cmd_cloud_admin::cloud_billing_portal,
            cmd_cloud_admin::cloud_org_create,
            cmd_aura_computer::aura_computer_status,
            cmd_aura_computer::aura_computer_start,
            cmd_aura_computer::aura_computer_resize,
            cmd_aura_computer::aura_computer_wake,
            cmd_aura_computer::aura_computer_retry,
            cmd_pair_computer::pair_computer_start,
            cmd_pair_computer::pair_computer_status,
            cmd_pair_computer::pair_computer_cancel,
            cmd_pair_computer::pair_this_computer,
            cmd_cloud_github::cloud_github_installations,
            cmd_cloud_github::cloud_github_connect_start,
            cmd_cloud_github::cloud_github_connect_ticket,
            cmd_cloud_github::cloud_github_connect,
            cmd_cloud_github::cloud_github_remove,
            cmd_cloud_me_github::cloud_my_github,
            cmd_cloud_me_github::cloud_my_github_connect_start,
            cmd_cloud_me_github::cloud_my_github_connect_ticket,
            cmd_cloud_me_github::cloud_my_github_disconnect,
            cmd_cloud_me_github::cloud_my_github_repos,
            cmd_cloud_billing::cloud_billing_status,
            cmd_cloud_billing::cloud_billing_usage_by_member,
            cmd_cloud_box_chat::cloud_box_link,
            cmd_cloud_box_chat::cloud_box_lease,
            cmd_cloud_box_chat::cloud_box_turn,
            cmd_cloud_moved::cloud_workspace_moved,
            cmd_cloud_box_brain::cloud_box_chat_attach,
            cmd_cloud_box_brain::cloud_box_chat_people,
            cmd_cloud_box_brain::cloud_box_chat_release,
            cmd_cloud_box_brain::cloud_box_chat_models,
            cmd_cloud_box_history::cloud_box_chat_answers,
            cmd_cloud_box_history::cloud_box_chat_backfill,
            cmd_cloud_workspace_live::cloud_workspace_watch,
            cmd_cloud_workspace_live::cloud_workspace_unwatch,
            cmd_cloud_feedback::cloud_feedback_read,
            cmd_cloud_feedback::cloud_reaction_add,
            cmd_cloud_feedback::cloud_reaction_remove,
            cmd_cloud_feedback::cloud_comment_create,
            cmd_cloud_feedback::cloud_comment_edit,
            cmd_cloud_feedback::cloud_comment_delete,
            cmd_cloud_feedback::cloud_comment_resolve,
            cmd_cloud_feedback::cloud_comment_reopen,
            cloud_turn_keys::cloud_box_turn_ids,
            cmd_cloud_box_brain::cloud_box_chat_end,
            cmd_cloud_box_open::cloud_box_chat_open,
            cmd_cloud_workspaces::cloud_workspaces_list,
            cmd_cloud_workspaces::cloud_workspace_create,
            cmd_cloud_workspaces::cloud_repo_open_pulls,
            worktree_continue::git_continue_branch_here,
            cmd_cloud_workspaces::cloud_workspace_set_state,
            cmd_cloud_workspaces::cloud_workspace_rename,
            cmd_cloud_workspaces::cloud_workspace_messages,
            cmd_cloud_workspaces::cloud_workspace_changes,
            cmd_cloud_workspaces::cloud_workspace_prompt,
            cmd_cloud_workspaces::cloud_public_models,
            cmd_cloud_team::cloud_presence_beacon,
            cmd_cloud_team::cloud_presence_list,
            cmd_cloud_team::cloud_workspace_access,
            cmd_cloud_team::cloud_workspace_access_set,
            cmd_cloud_team::cloud_workspace_follow,
            cmd_cloud_team::cloud_following,
            cmd_cloud_team::cloud_mentions,
            cmd_cloud_team::cloud_mentions_read,
            cmd_cloud_handoff::cloud_workspace_reassign,
            cmd_cloud_handoff::cloud_workspace_pull_request,
            cmd_cloud_handoff::cloud_workspace_pull_request_create,
            cmd_cloud_handoff::cloud_workspace_pull_request_ready,
            cmd_editor_remote::machine_remote_editors,
            cmd_editor_remote::machine_open_in_editor,
            cmd_cloud_pokes::cloud_member_poke,
            cmd_cloud_pokes::cloud_pokes,
            cmd_cloud_pokes::cloud_poke_settings,
            cmd_cloud_pokes::cloud_poke_settings_set,
            cmd_cloud_agent_credentials::cloud_agent_credentials_list,
            cmd_cloud_agent_credentials::cloud_agent_credential_save,
            cmd_cloud_agent_signin::cloud_agent_signin_start,
            cmd_cloud_agent_signin::cloud_agent_signin_status,
            cmd_cloud_agent_signin::cloud_agent_signin_code,
            cmd_cloud_agent_signin::cloud_agent_signin_cancel,
            cmd_cloud_agent_credentials::cloud_agent_credential_remove,
            cmd_cloud_agent_credentials::cloud_agent_selection_set,
            cmd_cloud_agent_credentials::cloud_env_vars_list,
            cmd_cloud_agent_credentials::cloud_env_var_save,
            cmd_cloud_agent_credentials::cloud_env_var_remove,
            cmd_cloud_workspaces::cloud_routines_list,
            cmd_cloud_workspaces::cloud_routine_create,
            cmd_cloud_workspaces::cloud_routine_delete,
            cmd_cloud_workspaces::cloud_routine_run,
            cmd_cloud_runners::cloud_runners,
            cmd_cloud_runners::cloud_runner_remove,
            cmd_cloud_runners::cloud_runner_file,
            cmd_cloud_runners::cloud_runner_rename,
            cmd_cloud_jobs::cloud_job_states,
            cmd_cloud_jobs::cloud_jobs_for_repo,
            cmd_cloud_jobs::cloud_jobs_list,
            cmd_cloud_jobs::cloud_jobs_all,
            cmd_mobile_waitlist::mobile_waitlist_status,
            cmd_mobile_waitlist::mobile_waitlist_join,
            cmd_device::device_identity,
            cmd_device::device_identity_for_repo,
            cmd_device::device_update,
            cmd_device::device_room_id,
            cmd_device::aura_global_room_id,
            cmd_daemon::daemon_status,
            cmd_daemon::daemon_spawn,
            cmd_daemon::daemon_list_sessions,
            cmd_daemon::daemon_open_session,
            cmd_daemon::daemon_close_session,
            cmd_daemon::daemon_handover,
            cmd_daemon::daemon_claim_zone,
            cmd_daemon::daemon_send_message,
            cmd_daemon::daemon_list_blocks,
            cmd_sentinel::sentinel_inbox,
            cmd_sentinel::sentinel_agents,
            cmd_sentinel::sentinel_send,
            cmd_sentinel::sentinel_mark_read,
            cmd_zones::zone_list,
            cmd_zones::zone_claim,
            cmd_zones::zone_release,
            cmd_zones::aura_zones_json,
            cmd_taste::aura_taste_rules,
            cmd_resources::resource_snapshot,
            mac_governor::governor_set_focus,
            mac_governor::governor_full_speed,
            cmd_resources::helper_stop,
            cmd_watcher::watch_repo,
            cmd_watcher::unwatch_repo,
            agent_mutation_guard::agent_guard_start,
            agent_mutation_guard::agent_guard_stop,
            agent_mutation_guard::agent_guard_revert_from_snapshot,
            agent_mutation_guard::agent_guard_accept_with_intent,
            agent_mutation_guard::agent_guard_self_heal_nudge,
            agent_mutation_guard::agent_guard_intent_covers,
            cmd_aura_track::aura_ensure_tracked,
            cmd_aura_track::aura_git_init_and_track,
            cmd_aurawatch::aurawatch_start,
            cmd_aurawatch::aurawatch_stop,
            cmd_aurawatch::aurawatch_set_mode,
            cmd_aurawatch::aurawatch_set_backend,
            cmd_aurawatch::aurawatch_status,
            cmd_aurawatch::aurawatch_detect,
            cmd_change_summary::summarize_file_change,
            cmd_change_summary::explain_change,
            cmd_change_summary::explain_change_diff,
            cmd_change_summary::explain_symbols,
            cmd_change_summary::prewarm_change_summaries,
            change_warm::watch_commits,
            change_warm::unwatch_commits,
            cmd_aurawatch::aurawatch_nudge_accept,
            cmd_aurawatch::aurawatch_nudge_dismiss,
            cmd_manager::manager_start,
            cmd_manager::manager_chat_start,
            cmd_manager::manager_import_agent_session,
            cmd_manager::manager_fork_session,
            cmd_loop::loop_ready_view,
            cmd_loop::loop_sync_board,
            cmd_loop::loop_run_native,
            cmd_loop::loop_set_status,
            cmd_meta_plane::meta_plane_log,
            cmd_meta_plane::meta_plane_verify,
            cmd_worktree_plane::worktree_plane,
            cmd_worktree_plane::worktree_say,
            cmd_repo_publish::repo_state,
            cmd_repo_publish::repo_hosts,
            cmd_repo_publish::repo_name_free,
            cmd_repo_publish::repo_publish,
            cmd_loop::loop_pause,
            cmd_loop::loop_resume,
            cmd_loop::loop_runs,
            cmd_loop::loop_crews,
            cmd_loop::loop_crew_spawn,
            cmd_loop::loop_plan_goal,
            cmd_loop::loop_plan_order,
            cmd_loop::loop_review,
            cmd_loop::loop_attach_targets,
            cmd_loop::loop_cloud_sync,
            cmd_loop::loop_cloud_send,
            cmd_remote_connect::runner_provision,
            cmd_machines::machines_list,
            cmd_machines::machine_save,
            cmd_machines::machine_touch,
            cmd_machines::machine_set_project,
            cmd_machines::machine_set_branch,
            cmd_machines::machine_forget,
            place_roster::places_list,
            place_roster::across::places_list_all,
            place_make::place_make_offer,
            place_make::place_make,
            cloudbox::box_sessions,
            cloudbox::box_projects,
            cloudbox::place_capabilities,
            cloudbox::box_start,
            cloudbox::box_stop,
            cloudbox::box_clone,
            manager::brain::place_open::place_boot,
            manager::brain::place_env::place_env_state,
            manager::brain::place_env::place_env_apply,
            manager::brain::place_egress::place_agent_phase,
            manager::brain::place_egress::place_egress_report,
            manager::brain::place_drift::place_drift,
            manager::brain::place_account::place_member_account,
            manager::brain::place_account::member_account_login,
            manager::brain::place_toolchain::place_toolchain,
            manager::brain::place_toolbox::place_install_for_me,
            manager::brain::place_base::place_team_base,
            manager::brain::place_base::place_team_base_warm,
            manager::brain::place_git::place_push_credential,
            manager::brain::place_agent_key::place_agent_key,
            manager::brain::place_forward::place_forwarding,
            manager::brain::place_forward::place_forward_set,
            manager::brain::place_forward::place_forward_release,
            // AURA-1294 — ports on a place, brought to localhost here
            manager::brain::place_ports::place_ports_list,
            manager::brain::place_ports::place_port_forward,
            manager::brain::place_ports::place_port_release,
            manager::brain::place_ports::place_ports_forwarded,
            manager::brain::place_ports::place_ports_policy,
            manager::brain::place_ports::place_ports_policy_set,
            // end AURA-1294
            // AURA-1306 — files, changes and git for a workspace at a place
            manager::brain::place_work::fs::place_fs_list,
            manager::brain::place_work::fs::place_fs_read,
            manager::brain::place_work::fs::place_fs_write,
            manager::brain::place_work::fs::place_fs_create_file,
            manager::brain::place_work::fs::place_fs_create_folder,
            manager::brain::place_work::fs::place_fs_rename,
            manager::brain::place_work::fs::place_fs_delete,
            manager::brain::place_work::fs::place_fs_find_files,
            manager::brain::place_work::git::place_git_status_v2,
            manager::brain::place_work::git::place_git_diff,
            manager::brain::place_work::git::place_git_diff_at_commit,
            manager::brain::place_work::git::place_git_diff_base,
            manager::brain::place_work::git::place_git_diff_stats_per_file,
            manager::brain::place_work::git::place_git_branch,
            manager::brain::place_work::git::place_git_branches,
            manager::brain::place_work::git::place_git_branches_rich,
            manager::brain::place_work::git::place_git_ahead_behind,
            manager::brain::place_work::git::place_git_show_commit,
            manager::brain::place_work::git::place_git_show_head,
            manager::brain::place_work::git::place_git_remote_origin,
            // AURA-1309 — the History rail and the "can these tabs open here?" probe
            manager::brain::place_work::git::place_git_commit_graph,
            manager::brain::place_work::ready::place_work_ready,
            manager::brain::place_work::stats::place_work_stats,
            manager::brain::place_work::copy_out::place_work_copy_out,
            manager::brain::place_work::git_ops::place_git_stage,
            manager::brain::place_work::git_ops::place_git_unstage,
            manager::brain::place_work::git_ops::place_git_discard,
            manager::brain::place_work::git_ops::place_git_commit,
            manager::brain::place_work::git_ops::place_git_push,
            manager::brain::place_work::git_ops::place_git_pull,
            manager::brain::place_work::git_ops::place_git_fetch,
            manager::brain::place_work::git_ops::place_git_checkout,
            manager::brain::place_work::git_ops::place_git_create_branch,
            manager::brain::place_work::git_ops::place_git_reset_files,
            // end AURA-1306
            // AURA-1307 — "how do I run this?", asked of the checkout on the machine
            manager::brain::place_work::run::place_run_detect,
            // AURA-1308 — a session's scrollback, read off the machine
            manager::brain::place_capture::place_session_capture,
            manager::brain::place_chat::place_chat_start,
            manager::brain::place_chat::place_chat_status,
            manager::brain::place_chat::place_chat_stop,
            manager::brain::place_sleep::place_sleeping,
            manager::brain::place_sleep::place_sleep,
            manager::brain::place_sleep::places_sleep_idle,
            manager::brain::place_wake::place_wake,
            manager::brain::place_wake::place_waking,
            manager::brain::place_grant::place_grant_offer,
            manager::brain::place_grant::place_grant_link,
            manager::brain::place_grant::place_grant_unlink,
            manager::brain::place_author::place_author,
            manager::brain::place_author::place_author_adopt,
            manager::brain::place_forge::place_git_forge,
            manager::brain::place_secrets::place_secret_list,
            manager::brain::place_secrets::place_secret_put,
            manager::brain::place_secrets::place_secret_forget,
            manager::brain::place_secrets::place_secret_boot,
            cmd_manager::manager_status,
            cmd_manager::manager_memory_health,
            cmd_manager::manager_subagent_monitor,
            cmd_manager::manager_list,
            cmd_manager::manager_search,
            cmd_manager::manager_load_transcript,
            cmd_manager::manager_session_changeset,
            cmd_manager::manager_resume,
            cmd_manager::manager_pause,
            cmd_manager::manager_cancel,
            cmd_manager::manager_override,
            cmd_manager::manager_complete_manual,
            cmd_manager::manager_preview_prompt,
            cmd_manager::manager_append_chat,
            cmd_manager::manager_chat,
            cmd_manager::manager_chat_edit_resend,
            cmd_manager::manager_answer_question,
            cmd_manager::manager_decide_plan,
            cmd_manager::manager_approve_plan,
            cmd_manager::manager_brain_info,
            cmd_manager::manager_brain_detect,
            cmd_manager::manager_set_brain_override,
            manager::view_note::manager_set_view,
            cmd_manager::manager_rename,
            cmd_manager::manager_set_tasks,
            cmd_manager::manager_rate_task,
            cmd_manager::task_worktree::manager_remove_task_worktree,
            cmd_manager::manager_override_todo_agent,
            cmd_projects::projects_register,
            cmd_projects::projects_list,
            cmd_projects::projects_get,
            cmd_prompts::prompts_list,
            cmd_prompts::prompts_save,
            cmd_prompts::prompts_delete,
            cmd_prompts::prompts_record_use,
            cmd_prs::pr_list,
            cmd_prs::github_issue_list,
            cmd_prs::pr_create,
            cmd_prs::pr_edit,
            cmd_prs::aura_review_json,
            cmd_prs::pr_whoami,
            cmd_prs::pr_labels_list,
            cmd_prs::pr_labels_set,
            cmd_prs::pr_update,
            cmd_prs::pr_detail,
            cmd_prs::pr_checks,
            cmd_pr_rerun::pr_rerun_failed_checks,
            cmd_prs::pr_vercel_status,
            cmd_prs::pr_comments_list,
            cmd_prs::pr_comment_post,
            cmd_prs::pr_comment_post_issue,
            cmd_prs::pr_comment_reply,
            cmd_prs::pr_comment_resolve,
            cmd_prs::pr_reaction_add,
            cmd_prs::pr_reaction_remove,
            cmd_prs::pr_approve,
            cmd_prs::pr_request_changes,
            cmd_prs::pr_comment_review,
            cmd_prs::pr_merge,
            cmd_prs::pr_stack,
            cmd_settings::settings_load,
            cmd_settings::settings_set_provider_key,
            cmd_settings::settings_set_active_provider,
            cmd_settings::settings_set_telemetry,
            cmd_settings::settings_set_dev_mode,
            cmd_settings::settings_set_local_embeddings,
            cmd_settings::settings_set_worktree_base,
            cmd_settings::settings_enable_strict_unlocked,
            cmd_settings::settings_disable_strict_unlocked,
            cmd_settings::settings_agents_toml_list,
            cmd_settings::settings_agents_toml_upsert,
            cmd_settings::settings_agents_toml_remove,
            cmd_agent_config_sync::settings_agent_configs_status,
            cmd_agent_config_sync::settings_agent_configs_push,
            cmd_agent_config_sync::settings_agent_configs_pull,
            cmd_settings::settings_telemetry_show,
            cmd_settings::settings_telemetry_clear,
            cmd_settings_prefs::settings_prefs_load,
            cmd_settings_prefs::settings_prefs_save,
            cmd_clips::clips_list,
            cmd_clips::clips_save_image,
            cmd_clips::clips_save_file,
            cmd_clips::clips_read_dataurl,
            cmd_clips::clips_copy_image_to_os,
            cmd_clips::clipboard_has_image,
            cmd_clipboard::clipboard_read_text,
            cmd_clipboard::clipboard_write_text,
            cmd_clips::clips_remove,
            cmd_clips::clips_clear,
            cmd_remote::remote_start,
            cmd_remote::remote_stop,
            cmd_remote::remote_status,
            cmd_remote::remote_set_snapshot,
            cmd_remote_relay::remote_relay_start,
            cmd_remote_relay::remote_relay_stop,
            cmd_remote_relay::remote_relay_status,
            cmd_session_live::session::session_live_share,
            cmd_session_live::session::session_live_share_create,
            cmd_session_live::session::session_live_share_revoke,
            cmd_session_live::session::session_live_share_status,
            cmd_session_live::session::session_live_join_preview,
            cmd_session_live::session::session_live_unshare,
            cmd_session_live::session::session_live_preview,
            cmd_session_live::session::session_live_join,
            cmd_session_live::session::session_live_set_access,
            cmd_session_live::session::session_live_leave,
            cmd_session_live::session::session_live_status,
            cmd_session_live::frames::session_live_send,
            cmd_session_live::frames::session_live_say,
            cmd_session_live::frames::session_live_impact,
            cmd_session_live::frames::session_live_set_state,
            cmd_session_live::frames::session_live_typing,
            cmd_session_live::frames::session_live_cursor,
            cmd_session_live::tunnel::session_live_tunnel_open,
            cmd_session_live::tunnel::session_live_tunnel_close,
            cmd_session_live::tunnel::session_live_tunnels,
            cmd_session_live::files::session_live_list_files,
            cmd_session_live::files::session_live_read_file,
            cmd_memory::aura_memory_view,
            cmd_memory::aura_memory_write_entry,
            cmd_memory::aura_memory_update_entry,
            cmd_memory::aura_memory_import_claude_code,
            cmd_memory::aura_memory_forget_entry,
            cmd_memory::aura_session_list,
            cmd_memory::aura_session_read,
            crash::aura_crash_reports_list,
            crash::aura_crash_report_read,
            crash::aura_crash_reports_clear,
            telemetry::telemetry_consent_get,
            telemetry::telemetry_set_consent,
            telemetry::telemetry_track,
            telemetry::telemetry_track_once,
            cmd_plugin::plugin_list,
            cmd_plugin::plugin_rescan,
            cmd_plugin::plugin_enable,
            cmd_plugin::plugin_disable,
            cmd_plugin::plugin_contributes,
            cmd_plugin_secrets::plugin_secrets_status,
            cmd_plugin_secrets::plugin_secret_set,
            cmd_plugin_secrets::plugin_secret_clear,
            cmd_plugin_proxy::plugin_asset_read,
            cmd_plugin_proxy::plugin_proxy_fs_read,
            cmd_plugin_proxy::plugin_proxy_net_fetch,
            cmd_plugin_proxy::plugin_kv_get,
            cmd_plugin_proxy::plugin_kv_set,
            plugin_exchange::plugin_exchange_publish,
            plugin_exchange::plugin_exchange_poll,
            plugin_exchange::plugin_exchange_list,
            plugin_exchange::plugin_exchange_install,
            plugin_exchange::plugin_exchange_trust,
            plugin_exchange::plugin_exchange_unpublish,
            cmd_plugin_realtime::plugin_rt_send,
            cmd_plugin_realtime::plugin_rt_poll,
            cmd_lounge::lounge_react,
            cmd_lounge::lounge_reactions,
            cmd_openai_compat::openai_compat_profiles_list,
            cmd_openai_compat::openai_compat_profile_save,
            cmd_openai_compat::openai_compat_profile_remove,
            cmd_openai_compat::openai_compat_test,
            cmd_openai_compat::openai_compat_chat,
            cmd_openai_compat::openai_compat_cancel,
            cmd_mcp_servers::mcp_servers_list,
            cmd_mcp_servers::mcp_servers_add,
            cmd_mcp_servers::mcp_servers_remove,
            cmd_mcp_servers::mcp_servers_toggle,
            cmd_mcp_servers::mcp_servers_update_env,
            cmd_mcp_servers::mcp_servers_auth_run,
            cmd_mcp_servers::mcp_servers_oauth_start,
            cmd_mcp_servers::mcp_servers_oauth_clear,
            cmd_mcp_servers::mcp_servers_update_url,
            cmd_mcp_servers::mcp_tools_list,
            cmd_mcp_servers::mcp_tool_invoke,
            cmd_integrations::integrations_jira_connect,
            cmd_integrations::integrations_jira_cancel,
            cmd_integrations::integrations_jira_status,
            cmd_integrations::integrations_jira_disconnect,
            cmd_integrations::integrations_jira_projects,
            cmd_integrations::integrations_jira_mirror_set,
            cmd_integrations::integrations_jira_mirror_unset,
            cmd_integrations::integrations_jira_sync_now,
            cmd_integrations::integrations_jira_backfill,
            cmd_integrations::integrations_jira_auto_mirror_enable,
            cmd_integrations::integrations_jira_auto_mirror_disable,
            cmd_integrations::integrations_linear_connect,
            cmd_integrations::integrations_linear_cancel,
            cmd_integrations::integrations_linear_status,
            cmd_integrations::integrations_linear_disconnect,
            cmd_integrations::integrations_list,
            cmd_integrations::integrations_beads_preview,
            cmd_integrations::integrations_beads_import,
            cmd_integrations::integrations_jira_users_list,
            cmd_integrations::integrations_jira_users_reconcile,
            cmd_integrations::integrations_jira_users_link,
            cmd_integrations::integrations_jira_users_unlink,
            cmd_modes::modes_marketplace_list,
            cmd_modes::modes_marketplace_refresh,
            cmd_modes::modes_install_from_url,
            cmd_modes::modes_list_installed,
            cmd_modes::modes_uninstall,
            cmd_modes::modes_edit,
            cmd_modes::modes_publish_to_gist,
            cmd_modes::modes_search,
            cmd_modes::modes_enable,
            cmd_modes::modes_disable,
            cmd_modes::modes_check_updates,
            cmd_modes::modes_validate_yaml,
            agent_event_listener::agent_gate_resolve,
            hud::hud_toggle,
            hud::hud_show,
            hud::hud_hide,
            hud::hud_resize,
            hud::hud_set_mode,
            hud::hud_set_opacity,
            hud::hud_set_enabled,
            hud::hud_workspace_menu,
            hud::hud_agents_menu,
            hud::hud_menu,
        ])
        .on_window_event(|window, event| {
            // Menu-bar-app behaviour: the main window's red close button
            // hides it instead of quitting, so the app stays resident and
            // the always-on-top HUD keeps publishing/receiving. A real
            // quit (tray "Quit Aura" or ⌘Q) flips `QUITTING` first and
            // exits at the app level without ever issuing CloseRequested
            // here. Popout/HUD windows close normally.
            if window.label() == "main" {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    if !QUITTING.load(Ordering::SeqCst) {
                        api.prevent_close();
                        let _ = window.hide();
                        watchdog::set_main_hidden(true);
                    }
                }
                if let tauri::WindowEvent::Focused(true) = event {
                    watchdog::set_main_hidden(false);
                }
            } else if window.label() == hud::HUD_LABEL {
                // Persist wherever the user drags the HUD so it reopens there
                // next summon (kept per-monitor by `reveal`).
                if let tauri::WindowEvent::Moved(_) = event {
                    hud::on_hud_moved(window);
                }
            }
            // A closed popout no longer shows its workspace.
            if let tauri::WindowEvent::Destroyed = event {
                mac_governor::forget_window(window.label());
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| match event {
            // ExitRequested fires when the user ⌘Q's or closes the last
            // window; Exit fires after the runtime's last cleanup step. We
            // tear down on both — every step of it is idempotent.
            tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit => teardown(app),
            // Clicking the Dock icon of an app with no visible window. The
            // close button above only *hides* the main window, so without
            // this the app is resident, running, and unreachable by the one
            // gesture every macOS user tries first — the tray's "Open Aura"
            // was the only way back, and an app you cannot reopen reads as
            // an app that crashed.
            #[cfg(target_os = "macos")]
            tauri::RunEvent::Reopen { .. } => tray::show_main(app),
            _ => {}
        });
}

/// Everything that has to happen before this process goes away: reap the
/// children we spawned, tell live-session peers the host is leaving, stop
/// advertising as an IDE.
///
/// Called from the quit path, and from `watchdog.rs` when the main thread has
/// wedged and there is no quit path left to run — which is why none of it may
/// touch the main thread. Every step is idempotent, so running it twice (quit
/// raises both `ExitRequested` and `Exit`) is free.
pub fn teardown(app: &AppHandle<Wry>) {
    // How long this launch lasted. Sent before the teardown below so a slow
    // kill_all can't eat the quit.
    telemetry::on_shutdown();
    // Agents slowed for a strained Mac go back to full speed first: a
    // daemon-hosted one outlives this process, and must not outlive it slowed.
    mac_governor::restore_all();
    // Coding-agent CLIs must not outlive the shell.
    if let Some(reg) = app.try_state::<cmd_agent_pty::AgentPtyRegistry>() {
        reg.kill_all();
    }
    // Plain terminals too. Daemon-backed plain sessions are intentionally left
    // running — surviving a restart is the whole point of the daemon — so this
    // only reaps in-process children.
    if let Some(reg) = app.try_state::<cmd_pty::PtyRegistry>() {
        reg.kill_all();
    }
    // Headless agent turns. These are not PTY-backed, so neither registry
    // above knew about them, and nothing else reaped them: `kill_on_drop` runs
    // when a tokio `Child` is dropped and process exit drops nothing. A
    // `claude -p …` turn was found still running with PPID 1 after Aura was
    // quit.
    if let Some(reg) = app.try_state::<cmd_agent_stream::ChildRegistry>() {
        reg.kill_all();
    }
    // Last net: the manager brain's chat CLIs and the crew loop runner have no
    // Tauri-state registry of their own — they are owned by whichever task
    // spawned them. Anything still in the tracking book here is something no
    // owner got to.
    let left = child_reaper::sweep();
    if left > 0 {
        tracing::info!(count = left, "stopped children at quit");
    }
    // Tell anyone sharing a live session that the host is going away, rather
    // than leaving them on a frozen transcript until the server times the
    // socket out. Sends queued frames only — no network round-trip here.
    tauri::async_runtime::block_on(cmd_session_live::shutdown_all(app));
    // Stop advertising as an IDE. A lock file that outlives the process points
    // the next agent at a dead port.
    ide_bridge::shutdown(app);
}

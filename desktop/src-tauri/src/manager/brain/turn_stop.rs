//! Stopping a chat turn on the legacy route, so that it has really stopped.
//!
//! Stop aborts the turn's task and waits for it to unwind. That is what ends
//! the API tool loop, hands the CLI to its [`TreeGuard`], and means nothing
//! from the old turn can be saved over the session afterwards. A turn still
//! being prepared has no task to abort, so each Stop is counted too, and a
//! turn that saw one while it got ready never starts. A turn asked for while
//! Stop is finishing waits for it, then starts from what Stop saved.
//!
//! A CLI is asked to exit before it is killed, never killed at once. Claude
//! runs each command in a process group of its own: only Claude can take those
//! down, and it needs the moment between SIGTERM and SIGKILL to do it. That
//! rules out `kill_on_drop` here, which is an immediate SIGKILL.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use tauri::async_runtime::JoinHandle;
use tokio::sync::{Mutex as Gate, OwnedMutexGuard};

use crate::child_reaper::TreeGuard;
use crate::manager::ManagerSession;

#[derive(Default)]
struct Book {
    running: HashMap<String, Vec<(u64, JoinHandle<()>)>>,
    /// How many times each session has been stopped.
    stops: HashMap<String, u64>,
    /// Held while a session is being stopped.
    gates: HashMap<String, Arc<Gate<()>>>,
}

impl Book {
    fn gate(&mut self, session_id: &str) -> Arc<Gate<()>> {
        self.gates.entry(session_id.to_string()).or_default().clone()
    }

    fn stops_of(&self, session_id: &str) -> u64 {
        self.stops.get(session_id).copied().unwrap_or(0)
    }

    fn count_stop(&mut self, session_id: &str) {
        *self.stops.entry(session_id.to_string()).or_default() += 1;
    }
}

static BOOK: LazyLock<Mutex<Book>> = LazyLock::new(|| Mutex::new(Book::default()));
static NEXT: AtomicU64 = AtomicU64::new(0);

fn book() -> MutexGuard<'static, Book> {
    BOOK.lock().unwrap_or_else(|held| held.into_inner())
}

/// A turn being prepared. Take it before the first await of the preparation.
pub(crate) struct Starting {
    session: String,
    stops: u64,
}

pub(crate) async fn starting(session_id: &str) -> Starting {
    let gate = book().gate(session_id);
    let _no_stop_finishing = gate.lock().await;
    Starting { session: session_id.to_string(), stops: book().stops_of(session_id) }
}

/// Held by a Stop until nothing of the old turn can be reached: turns asked
/// for meanwhile wait, so none starts on state that is about to be dropped.
pub(crate) async fn stopping(session_id: &str) -> OwnedMutexGuard<()> {
    let gate = book().gate(session_id);
    gate.lock_owned().await
}

impl Starting {
    /// Whether the session was stopped since the preparation began.
    pub(crate) fn stopped(&self) -> bool {
        book().stops_of(&self.session) != self.stops
    }

    /// Run the turn where [`stop`] can end it, unless it was stopped already.
    /// Says whether it ran. A session may have several at once.
    pub(crate) fn run(self, turn: impl Future<Output = ()> + Send + 'static) -> bool {
        // Held across the spawn, so a Stop can't fall between the check and
        // the entry, and a turn that ends at once still finds its entry.
        let mut held = book();
        if held.stops_of(&self.session) != self.stops {
            return false;
        }
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let session = self.session.clone();
        let handle = tauri::async_runtime::spawn(async move {
            turn.await;
            let mut held = book();
            if let Some(turns) = held.running.get_mut(&session) {
                turns.retain(|(other, _)| *other != id);
                if turns.is_empty() {
                    held.running.remove(&session);
                }
            }
        });
        held.running.entry(self.session).or_default().push((id, handle));
        true
    }
}

/// Count a Stop that ends its turn by other means, as the native route does.
pub(crate) fn mark_stopped(session_id: &str) {
    book().count_stop(session_id);
}

/// End the turns running for a session now, and keep any being prepared from
/// starting. Returns once they have unwound, saying whether any was running.
pub(crate) async fn stop(session_id: &str) -> bool {
    let turns = {
        let mut held = book();
        held.count_stop(session_id);
        held.running.remove(session_id).unwrap_or_default()
    };
    for (_, handle) in &turns {
        handle.abort();
    }
    let mut stopped = false;
    for (_, handle) in turns {
        stopped |= handle.await.is_err();
    }
    stopped
}

/// Start a chat CLI that Stop can end cleanly. Declare the guard after the
/// child, or hold it alongside, and disarm it once the child has been waited on.
pub(super) fn spawn_cli(
    cmd: &mut tokio::process::Command,
) -> std::io::Result<(tokio::process::Child, TreeGuard)> {
    cmd.stdin(std::process::Stdio::null()).kill_on_drop(false);
    crate::child_reaper::own_process_group(cmd);
    let child = cmd.spawn()?;
    let tree = TreeGuard::named(child.id(), "manager chat turn");
    Ok((child, tree))
}

/// What a turn has shown and not yet saved. A stopped turn saves it as it
/// unwinds, so words the person watched arrive don't vanish.
pub(super) struct Shown {
    state: Arc<Mutex<ManagerSession>>,
    pub(super) text: String,
}

impl Shown {
    pub(super) fn new(state: &Arc<Mutex<ManagerSession>>) -> Self {
        Self { state: state.clone(), text: String::new() }
    }
}

impl Drop for Shown {
    fn drop(&mut self) {
        // A second panic while unwinding from a first would abort the app.
        if self.text.trim().is_empty() || std::thread::panicking() {
            return;
        }
        super::legacy::append_assistant(&self.state, std::mem::take(&mut self.text));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> Arc<Mutex<ManagerSession>> {
        Arc::new(Mutex::new(ManagerSession::new(
            "s".to_string(),
            "objective".to_string(),
            Vec::new(),
            Vec::new(),
        )))
    }

    #[test]
    fn stopping_keeps_what_was_shown_and_nothing_is_written_after() {
        tauri::async_runtime::block_on(async {
            let state = session();
            let in_turn = state.clone();
            let (shown_tx, shown_rx) = tokio::sync::oneshot::channel();
            starting("stop-keeps-text").await.run(async move {
                let mut shown = Shown::new(&in_turn);
                shown.text.push_str("half an answer");
                let _ = shown_tx.send(());
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                shown.text.push_str(" and the rest");
            });
            shown_rx.await.unwrap();

            assert!(stop("stop-keeps-text").await);
            let saved: Vec<String> =
                state.lock().unwrap().chat.iter().map(|turn| turn.text.clone()).collect();
            assert_eq!(saved.last().map(String::as_str), Some("half an answer"));

            tokio::time::sleep(std::time::Duration::from_millis(450)).await;
            assert_eq!(state.lock().unwrap().chat.len(), saved.len(), "a stopped turn wrote again");
        });
    }

    #[test]
    fn stop_ends_every_turn_of_that_session_and_no_other() {
        tauri::async_runtime::block_on(async {
            starting("stop-two").await.run(std::future::pending());
            starting("stop-two").await.run(std::future::pending());
            starting("stop-other").await.run(std::future::pending());

            assert!(stop("stop-two").await);
            assert!(!stop("stop-two").await, "nothing was left to stop");
            assert!(stop("stop-other").await, "another session's turn was stopped too");
        });
    }

    #[test]
    fn a_finished_turn_is_not_there_to_stop() {
        tauri::async_runtime::block_on(async {
            let (done_tx, done_rx) = tokio::sync::oneshot::channel();
            starting("stop-finished").await.run(async move {
                let _ = done_tx.send(());
            });
            done_rx.await.unwrap();
            for _ in 0..100 {
                if !book().running.contains_key("stop-finished") {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            panic!("a finished turn stayed in the book");
        });
    }

    #[test]
    fn a_turn_stopped_while_it_was_being_prepared_never_starts() {
        tauri::async_runtime::block_on(async {
            let preparing = starting("stop-preparing").await;
            assert!(!stop("stop-preparing").await, "nothing was running yet");
            assert!(preparing.stopped());
            assert!(!preparing.run(std::future::pending()), "it started after Stop");
            assert!(!book().running.contains_key("stop-preparing"));

            let next = starting("stop-preparing").await;
            assert!(next.run(std::future::pending()), "a message sent after Stop must run");
            assert!(stop("stop-preparing").await);
        });
    }

    #[test]
    fn a_native_stop_is_seen_by_a_turn_being_prepared() {
        tauri::async_runtime::block_on(async {
            let preparing = starting("stop-native").await;
            assert!(!preparing.stopped());
            mark_stopped("stop-native");
            assert!(preparing.stopped());
        });
    }

    #[test]
    fn a_message_sent_while_stop_finishes_waits_for_it_and_then_runs() {
        tauri::async_runtime::block_on(async {
            let finishing = stopping("stop-window").await;
            assert!(!stop("stop-window").await);

            let sent = starting("stop-window");
            tokio::pin!(sent);
            let wait = std::time::Duration::from_millis(50);
            assert!(tokio::time::timeout(wait, &mut sent).await.is_err(), "it didn't wait for Stop");

            drop(finishing);
            assert!(sent.await.run(std::future::pending()), "it was lost to a Stop that came first");
            assert!(stop("stop-window").await);
        });
    }

    /// Claude's shape: the command is in a group of its own, and only its
    /// parent takes it down, on SIGTERM. An immediate SIGKILL leaves it alive.
    #[cfg(unix)]
    #[test]
    fn stop_lets_the_cli_take_down_a_command_outside_its_group() {
        tauri::async_runtime::block_on(async {
            let dir = std::env::temp_dir().join(format!("aura-turn-stop-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let ready = dir.join("ready");
            let script = format!(
                "set -m; sleep 30 & c=$!; trap 'kill $c; exit 0' TERM; echo $$ $c > '{}'; wait",
                ready.display()
            );
            starting("stop-grandchild").await.run(async move {
                let mut cmd = tokio::process::Command::new("/bin/sh");
                cmd.args(["-c", &script])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                let (mut child, mut tree) = spawn_cli(&mut cmd).unwrap();
                let _ = child.wait().await;
                tree.disarm();
            });

            let mut pids: Vec<u32> = Vec::new();
            for _ in 0..500 {
                if let Ok(text) = std::fs::read_to_string(&ready) {
                    pids = text.split_whitespace().filter_map(|word| word.parse().ok()).collect();
                    if pids.len() == 2 {
                        break;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert_eq!(pids.len(), 2, "the stand-in CLI never started its command");

            assert!(stop("stop-grandchild").await);
            let mut left = pids.clone();
            for _ in 0..500 {
                left.retain(|pid| crate::child_reaper::alive(*pid));
                if left.is_empty() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            for pid in &left {
                crate::child_reaper::terminate_tree(*pid);
            }
            let _ = std::fs::remove_dir_all(&dir);
            assert!(left.is_empty(), "still running after Stop: {left:?}");
        });
    }

    /// The CLI has exited, but a command it started in its own group still
    /// holds its output open, so the turn is still reading. Stop drops the
    /// turn's `Child`, and that collects the CLI on the spot.
    #[cfg(unix)]
    #[test]
    fn stop_ends_what_an_exited_cli_left_holding_its_output() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        tauri::async_runtime::block_on(async {
            let dir = std::env::temp_dir().join(format!("aura-turn-leftover-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let ready = dir.join("ready");
            let script = format!("sleep 30 & echo $! > '{}'; exit 0", ready.display());
            let (pid_tx, pid_rx) = tokio::sync::oneshot::channel();
            starting("stop-leftover").await.run(async move {
                let mut cmd = tokio::process::Command::new("/bin/sh");
                cmd.args(["-c", &script])
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::null());
                let (mut child, mut tree) = spawn_cli(&mut cmd).unwrap();
                let _ = pid_tx.send(child.id().unwrap());
                let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
                while let Ok(Some(_)) = lines.next_line().await {}
                let _ = child.wait().await;
                tree.disarm();
            });
            let cli = pid_rx.await.unwrap();

            let mut leftover = None;
            for _ in 0..500 {
                leftover = std::fs::read_to_string(&ready)
                    .ok()
                    .and_then(|text| text.trim().parse::<u32>().ok());
                if leftover.is_some() && !crate::child_reaper::alive(cli) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            let leftover = leftover.expect("the stand-in CLI never started its command");
            assert!(!crate::child_reaper::alive(cli), "precondition: the stand-in CLI never exited");
            assert!(crate::child_reaper::alive(leftover), "precondition: its command already ended");

            assert!(stop("stop-leftover").await);
            let mut ended = false;
            for _ in 0..300 {
                if !crate::child_reaper::alive(leftover) {
                    ended = true;
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            if !ended {
                crate::child_reaper::terminate_tree(leftover);
            }
            let _ = std::fs::remove_dir_all(&dir);
            assert!(ended, "what the exited CLI started kept running after Stop");
        });
    }
}

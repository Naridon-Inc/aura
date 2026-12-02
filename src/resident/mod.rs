//! The resident: one warm Aura process per user per machine that answers the
//! commands hooks run on every agent tool call.
//!
//! Every Edit an agent makes starts `aura validate-tool`, `aura live check
//! --file`, `aura snapshot-file`, `aura live check` and `aura log-intent`, each
//! a fresh process. Starting one costs a few milliseconds. What cost more was
//! what each did again from nothing: the zone check asked the cloud on every
//! edit (half a second, for an answer that only changes when somebody claims
//! a zone), and the edit gate parsed a file the previous call had just parsed.
//!
//! How a command is answered here:
//!
//! - The client is the same `aura` binary. Before anything else loads, it
//!   connects to a Unix socket in a directory only this user can enter and
//!   hands over its argv, environment and umask, plus its stdin, stdout,
//!   stderr and working directory as open file descriptors.
//! - The resident forks a child for the request. The child takes those
//!   descriptors as its own, takes the environment, and runs the same
//!   `run_cli` an in-process command runs. Output goes straight to wherever
//!   the client's would have gone, so it is the same bytes by construction,
//!   and the exit status (or the signal) comes back for the client to end
//!   with.
//! - The resident itself is single-threaded and never touches the network,
//!   TLS or a system framework. That is what makes forking it safe on macOS;
//!   anything needing those runs in a child.
//! - Warm state lives in the resident's memory and reaches every child for
//!   free through the fork: recent zone answers ([`zones`]) and the symbol
//!   outlines of recently gated sources ([`outlines`]). Children send back
//!   what they learned over a pipe after the client has its answer.
//!
//! When the resident is missing, crashed, busy, or a different build, the
//! client runs the command itself exactly as before, and the first such
//! client starts a resident in the background for the next one. A resident
//! that has nothing to do for a few minutes exits.

use std::ffi::OsString;

mod child;
pub(crate) mod client;
pub(crate) mod outlines;
mod place;
mod report;
pub(crate) mod server;
mod wire;
pub(crate) mod zones;

/// argv[1] that makes this binary the resident instead of the CLI.
const RESIDENT_ARG: &str = "__resident";

/// Set to `0` (or `off`) to never forward and never start a resident.
const OPT_OUT_ENV: &str = "AURA_RESIDENT";

/// Set in every child the resident runs. An `aura` started from inside one
/// runs in-process, so a capture can never wait in line behind itself.
const CHILD_ENV: &str = "AURA_RESIDENT_CHILD";

/// True when this process was started to be the resident.
pub(crate) fn is_resident_invocation(args: &[OsString]) -> bool {
    args.get(1).is_some_and(|a| a == RESIDENT_ARG)
}

/// How the resident schedules a forwarded command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lane {
    /// Something an agent's tool call is waiting on, or that is cheap:
    /// started at once, or refused so the client runs it itself.
    Now,
    /// `log-intent`: nobody waits on it, so captures of one repository run
    /// one at a time instead of piling up beside each other.
    Capture,
}

/// The lane for a command line, or `None` when it is not one hooks run on
/// every tool call. Only the exact shapes hooks use are matched; anything
/// else, including a global flag before the subcommand, runs in-process.
fn lane_for(args: &[OsString]) -> Option<Lane> {
    let word = |i: usize| args.get(i).and_then(|a| a.to_str());
    match word(1)? {
        "validate-tool" | "snapshot-file" | "beat" => Some(Lane::Now),
        "live" if word(2) == Some("check") => Some(Lane::Now),
        "checks" if word(2) == Some("hook") => Some(Lane::Now),
        "log-intent" => Some(Lane::Capture),
        _ => None,
    }
}

/// Ask the resident to run `repo`'s queued checks once this command has
/// answered. False outside a child of the resident: the caller starts a
/// drainer of its own.
pub(crate) fn want_checks(repo: &std::path::Path) -> bool {
    if !report::is_open() {
        return false;
    }
    report::queue(report::Report::ChecksWanted { repo: repo.to_path_buf() });
    true
}

/// True when forwarding is switched off for this process.
fn opted_out() -> bool {
    if std::env::var_os(CHILD_ENV).is_some() {
        return true;
    }
    matches!(
        std::env::var(OPT_OUT_ENV).as_deref(),
        Ok("0") | Ok("off") | Ok("false") | Ok("no")
    )
}

#[cfg(test)]
mod tests {
    use super::{lane_for, Lane};
    use std::ffi::OsString;

    fn args(words: &[&str]) -> Vec<OsString> {
        std::iter::once("aura").chain(words.iter().copied()).map(OsString::from).collect()
    }

    #[test]
    fn only_the_commands_hooks_run_are_forwarded() {
        assert_eq!(lane_for(&args(&["validate-tool"])), Some(Lane::Now));
        assert_eq!(lane_for(&args(&["live", "check"])), Some(Lane::Now));
        assert_eq!(lane_for(&args(&["live", "check", "--file", "a.rs"])), Some(Lane::Now));
        assert_eq!(lane_for(&args(&["snapshot-file", "a.rs"])), Some(Lane::Now));
        assert_eq!(lane_for(&args(&["beat", "--session", "s"])), Some(Lane::Now));
        assert_eq!(lane_for(&args(&["log-intent", "why"])), Some(Lane::Capture));
        assert_eq!(lane_for(&args(&["checks", "hook"])), Some(Lane::Now));

        assert_eq!(lane_for(&args(&[])), None);
        assert_eq!(lane_for(&args(&["live", "sync", "push"])), None);
        assert_eq!(lane_for(&args(&["status"])), None);
        assert_eq!(lane_for(&args(&["mcp"])), None);
        assert_eq!(lane_for(&args(&["checks", "run"])), None);
        assert_eq!(lane_for(&args(&["checks", "drain", "--repo", "r"])), None);
        assert_eq!(lane_for(&args(&["--accessible", "validate-tool"])), None);
    }
}

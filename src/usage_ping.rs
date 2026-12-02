//! Whether this run sends the anonymous usage ping.
//!
//! The ping went out on every command: a thread and a network request each
//! time a hook, the resident, git's hooks or the merge driver started `aura`
//! — tens of thousands a week, from machines where nobody typed a command.
//! None of them ever landed: `http://api.auravcs.com/telemetry` answers 301,
//! the client re-sends as a GET, and the API has no such route, so it is a
//! 404 (measured Oct 2026: about 55k posts, zero stored). The request lines
//! in the web server's log are the only trace they leave.
//!
//! So the ping now goes out only for a person at a terminal running a
//! command they can see in `--help` or `aura commands` — the runs the count
//! was meant to be of. Consent is checked where it always was
//! (`is_telemetry_enabled`).

use std::io::IsTerminal;

/// Commands that git or an agent's hooks run, which are not otherwise known
/// as hook-launched: the merge driver, the CRDT reconcile after a merge, and
/// the transcript and subagent pushes the agent hooks start in the
/// background.
const MACHINE_RUN: &[&str] = &["merge-driver", "crdt", "transcript-sync", "subagents"];

/// The name the command table gives every hidden subcommand.
const HIDDEN: &str = "internal_command";

/// Set in the resident's per-request child (see `resident`).
const RESIDENT_CHILD: &str = "AURA_RESIDENT_CHILD";

/// Should this run of `command` send the ping? `hook_launched` is whether
/// the command line is one hooks run (`hook_limits::plan_for`).
pub fn wanted(command: &str, hook_launched: bool) -> bool {
    decide(command, hook_launched, std::io::stderr().is_terminal(), std::env::var_os(RESIDENT_CHILD).is_some())
}

fn decide(command: &str, hook_launched: bool, at_terminal: bool, resident_child: bool) -> bool {
    at_terminal && !resident_child && !hook_launched && command != HIDDEN && !MACHINE_RUN.contains(&command)
}

#[cfg(test)]
mod tests {
    use super::decide;

    #[test]
    fn only_a_person_at_a_terminal_running_a_visible_command_is_counted() {
        assert!(decide("status", false, true, false));
        assert!(decide("log", false, true, false));

        assert!(!decide("status", false, false, false), "no terminal: a script, an app or a hook");
        assert!(!decide("status", false, true, true), "the resident's child answers for a hook");
        assert!(!decide("capture-context", true, true, false), "git's pre-commit, even at a terminal");
        assert!(!decide("log-intent", true, true, false));
        assert!(!decide("internal_command", false, true, false), "hidden subcommands");
        for machine in ["merge-driver", "crdt", "transcript-sync", "subagents"] {
            assert!(!decide(machine, false, true, false), "{machine}");
        }
    }
}

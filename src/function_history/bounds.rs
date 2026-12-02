//! What a recording run writes and what a full log gives up.
//!
//! Both decisions are made from each old line's name, hash and time alone —
//! a [`Stamp`] — so a run never parses the bodies it is not going to change.

use std::collections::{HashMap, HashSet};

use serde::Deserialize;

use super::{Entry, FunctionHistory};

/// What deciding "is this new?" needs from an old line. Everything else on
/// the line — the body above all — is skipped by the parser, not read.
#[derive(Deserialize)]
pub(super) struct Stamp {
    function_name: String,
    #[serde(default)]
    content_hash: String,
    #[serde(default)]
    recorded_at: u64,
}

/// The entries of `group` that are not already the recorded state of their
/// function, in the order given.
///
/// For a name one node has, that is the old rule exactly: new unless the
/// newest recorded entry for the name has the same hash. A name several nodes
/// share is compared as a set: a member is new unless its hash is among the
/// newest recorded entries for that name, as many of them as the batch has
/// members. Compared one at a time, a struct and its `impl` each saw the
/// other's hash as "the newest" and both were written on every run.
pub(super) fn new_states<'e>(stamps: &[Option<Stamp>], group: &[&'e Entry]) -> Vec<&'e Entry> {
    // Each name's distinct hashes in this batch, in batch order.
    let mut members: HashMap<&str, Vec<&str>> = HashMap::new();
    for e in group {
        let hashes = members.entry(e.function_name.as_str()).or_default();
        if !hashes.contains(&e.content_hash.as_str()) {
            hashes.push(e.content_hash.as_str());
        }
    }

    // For each name, the newest recorded hashes, as many as it has members.
    let mut recent: HashMap<&str, Vec<&str>> = HashMap::new();
    for stamp in stamps.iter().rev().flatten() {
        let Some(wanted) = members.get(stamp.function_name.as_str()).map(Vec::len) else {
            continue;
        };
        let seen = recent.entry(stamp.function_name.as_str()).or_default();
        if seen.len() < wanted {
            seen.push(stamp.content_hash.as_str());
        }
    }

    let mut taken: HashSet<(&str, &str)> = HashSet::new();
    group
        .iter()
        .copied()
        .filter(|e| {
            let key = (e.function_name.as_str(), e.content_hash.as_str());
            if !taken.insert(key) {
                return false;
            }
            let already = recent
                .get(e.function_name.as_str())
                .is_some_and(|hashes| hashes.contains(&e.content_hash.as_str()));
            !already
        })
        .collect()
}

/// Which old lines survive a prune that makes room for `new_lines`.
///
/// A line that is a function's latest recorded state — the lines of that
/// name written by its newest run — goes last; superseded states and lines
/// that no longer parse go first, oldest first. Dropping a latest state
/// would make the next capture write it again, and a bound that keeps
/// dropping latest states would rewrite them on every run.
pub(super) fn lines_to_keep(old_lines: &[&str], stamps: &[Option<Stamp>], new_lines: &[String]) -> Vec<bool> {
    let mut newest_run: HashMap<&str, u64> = HashMap::new();
    for stamp in stamps.iter().flatten() {
        let at = newest_run.entry(stamp.function_name.as_str()).or_insert(0);
        *at = (*at).max(stamp.recorded_at);
    }
    let latest: Vec<bool> = stamps
        .iter()
        .map(|stamp| {
            stamp.as_ref().is_some_and(|s| {
                newest_run.get(s.function_name.as_str()) == Some(&s.recorded_at)
            })
        })
        .collect();

    let mut keep = vec![true; old_lines.len()];
    let mut lines = old_lines.len() + new_lines.len();
    let mut bytes: usize = old_lines.iter().map(|l| l.len() + 1).sum::<usize>()
        + new_lines.iter().map(|l| l.len() + 1).sum::<usize>();
    let over = |lines: usize, bytes: usize| {
        lines > FunctionHistory::MAX_PER_FILE || bytes > FunctionHistory::MAX_BYTES_PER_FILE
    };
    for drop_latest in [false, true] {
        for i in 0..old_lines.len() {
            if !over(lines, bytes) {
                return keep;
            }
            if keep[i] && latest[i] == drop_latest {
                keep[i] = false;
                lines -= 1;
                bytes -= old_lines[i].len() + 1;
            }
        }
    }
    keep
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{Duration, SystemTime};

    use crate::function_history::{Entry, FunctionHistory};

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("temp dir")
    }

    fn entry(name: &str, hash: &str, body: &str, at: u64) -> Entry {
        Entry {
            file_path: "src/auth.rs".into(),
            function_name: name.into(),
            function_kind: "function".into(),
            content_hash: hash.into(),
            body: body.into(),
            recorded_at: at,
            recorded_by: "claude".into(),
        }
    }

    fn kinded(name: &str, kind: &str, hash: &str, body: &str, at: u64) -> Entry {
        let mut e = entry(name, hash, body, at);
        e.function_kind = kind.into();
        e
    }

    fn log_lines(d: &tempfile::TempDir) -> usize {
        fs::read_to_string(d.path().join("src__auth.rs.jsonl"))
            .map(|t| t.lines().filter(|l| !l.trim().is_empty()).count())
            .unwrap_or(0)
    }

    #[test]
    fn a_struct_and_its_impl_recorded_again_unchanged_write_nothing() {
        let d = dir();
        let h = FunctionHistory::at(d.path());
        let run = |at| {
            vec![
                kinded("Server", "struct_item", "s1", "struct Server;", at),
                kinded("Server", "impl_item", "i1", "impl Server {}", at),
            ]
        };
        assert_eq!(h.record(&run(1)), 2);
        assert_eq!(h.record(&run(2)), 0, "the pair took turns being new before");
        assert_eq!(h.record(&run(3)), 0);
        assert_eq!(log_lines(&d), 2);
    }

    #[test]
    fn two_helpers_with_one_name_settle_instead_of_alternating() {
        let d = dir();
        let h = FunctionHistory::at(d.path());
        let run = |at| {
            vec![
                entry("capture_stdout", "c1", "fn capture_stdout() { a }", at),
                entry("capture_stdout", "c2", "fn capture_stdout() { b }", at),
            ]
        };
        assert_eq!(h.record(&run(1)), 2);
        for at in 2..6 {
            assert_eq!(h.record(&run(at)), 0);
        }
        assert_eq!(log_lines(&d), 2);
    }

    #[test]
    fn only_the_member_that_changed_is_written_again() {
        let d = dir();
        let h = FunctionHistory::at(d.path());
        h.record(&[
            kinded("Server", "struct_item", "s1", "struct Server;", 1),
            kinded("Server", "impl_item", "i1", "impl Server {}", 1),
        ]);
        let written = h.record(&[
            kinded("Server", "struct_item", "s1", "struct Server;", 2),
            kinded("Server", "impl_item", "i2", "impl Server { fn x() {} }", 2),
        ]);
        assert_eq!(written, 1, "the struct did not change");
        let candidates = h.differing("src/auth.rs", "Server", Some("impl Server { fn x() {} }"));
        assert!(candidates.iter().any(|e| e.content_hash == "i1"), "the old impl is a candidate");
    }

    #[test]
    fn a_body_that_went_back_to_an_earlier_state_is_recorded_as_the_newest() {
        let d = dir();
        let h = FunctionHistory::at(d.path());
        h.record(&[entry("verify", "h1", "fn verify() { a() }", 1)]);
        h.record(&[entry("verify", "h2", "fn verify() { b() }", 2)]);
        assert_eq!(h.record(&[entry("verify", "h1", "fn verify() { a() }", 3)]), 1);
        assert_eq!(h.entries_for("src/auth.rs")[0].content_hash, "h1");
    }

    #[test]
    fn a_log_of_large_bodies_stops_at_its_byte_bound_and_keeps_the_newest() {
        let d = dir();
        let h = FunctionHistory::at(d.path());
        let big = "x".repeat(400 * 1024);
        for i in 0..40u64 {
            h.record(&[entry("huge", &format!("h{i}"), &format!("fn huge() {{ {big} {i} }}"), i)]);
        }
        let size = fs::metadata(d.path().join("src__auth.rs.jsonl")).unwrap().len() as usize;
        assert!(size <= FunctionHistory::MAX_BYTES_PER_FILE, "log is {size} bytes");
        let back = h.entries_for("src/auth.rs");
        assert_eq!(back[0].content_hash, "h39", "the newest state survives the byte bound");
        assert!(back.len() < 40, "older states were given up");
    }

    #[test]
    fn a_function_nobody_touched_keeps_its_only_state_while_a_busy_one_churns() {
        let d = dir();
        let h = FunctionHistory::at(d.path());
        h.record(&[entry("steady", "s1", "fn steady() {}", 1)]);
        for i in 0..(FunctionHistory::MAX_PER_FILE as u64 + 30) {
            h.record(&[entry("busy", &format!("b{i}"), &format!("fn busy() {{ {i} }}"), 2 + i)]);
        }
        let back = h.entries_for("src/auth.rs");
        assert_eq!(back.len(), FunctionHistory::MAX_PER_FILE);
        assert!(
            back.iter().any(|e| e.function_name == "steady"),
            "a latest state goes after every superseded one, or the next run writes it again"
        );
        assert_eq!(h.record(&[entry("steady", "s1", "fn steady() {}", 999)]), 0);
    }

    #[test]
    fn a_temporary_left_by_a_stopped_capture_is_cleaned_up_and_a_live_one_is_not() {
        let d = dir();
        let h = FunctionHistory::at(d.path());
        let abandoned = d.path().join("src__auth.rs.jsonl.4242.1.tmp");
        let legacy = d.path().join("src__auth.rs.jsonl.tmp");
        let live = d.path().join("src__auth.rs.jsonl.4343.2.tmp");
        let other_log = d.path().join("src__other.rs.jsonl.4242.1.tmp");
        for p in [&abandoned, &legacy, &live, &other_log] {
            fs::write(p, "partial").unwrap();
        }
        let long_ago = SystemTime::now() - Duration::from_secs(3600);
        for p in [&abandoned, &legacy, &other_log] {
            fs::File::options().write(true).open(p).unwrap().set_modified(long_ago).unwrap();
        }
        for i in 0..(FunctionHistory::MAX_PER_FILE as u64 + 1) {
            h.record(&[entry("verify", &format!("h{i}"), "fn verify() {}", i)]);
        }
        assert!(!abandoned.exists(), "an old temporary of this log is removed");
        assert!(!legacy.exists(), "so is the fixed name older builds used");
        assert!(live.exists(), "a recent one may still be being written");
        assert!(other_log.exists(), "another log's temporaries are its own business");
        let left: Vec<String> = fs::read_dir(d.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert_eq!(left.len(), 2, "pruning leaves no temporary of its own behind: {left:?}");
    }

    #[test]
    fn recording_reads_names_and_hashes_but_copies_old_bodies_through_untouched() {
        let d = dir();
        let h = FunctionHistory::at(d.path());
        let odd = "fn verify() { \"quoted\" \\ \u{e9} \n tab\t }";
        h.record(&[entry("verify", "h1", odd, 1)]);
        for i in 0..(FunctionHistory::MAX_PER_FILE as u64) {
            h.record(&[entry("other", &format!("o{i}"), "fn other() {}", 2 + i)]);
        }
        let kept = h.entries_for_symbol("verify");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].body, odd, "a pruned rewrite keeps every old line byte for byte");
    }
}

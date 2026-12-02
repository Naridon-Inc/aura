use super::*;
use crate::checkpoint::{CheckpointData, CheckpointStore};
use git2::{Oid, Repository, Signature, Time};
use std::time::Duration;

const REF: &str = CheckpointStore::NOTES_REF;

fn checkpoint(id: &str, at: u64, padding: usize) -> CheckpointData {
    CheckpointData {
        id: id.to_string(),
        agent_id: "a".into(),
        intent: "x".repeat(padding),
        ast_nodes: Vec::new(),
        timestamp: at,
        intent_vector: None,
        intent_vector_model: None,
        env_fingerprint: None,
        file_oids: Default::default(),
        scope: None,
    }
}

fn repo(commits: usize) -> (tempfile::TempDir, Repository, Vec<Oid>) {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    let mut out: Vec<Oid> = Vec::new();
    {
        let sig = Signature::new("t", "t@t", &Time::new(1_700_000_000, 0)).unwrap();
        for i in 0..commits {
            let mut tb = repo.treebuilder(None).unwrap();
            tb.insert("f", repo.blob(format!("{i}").as_bytes()).unwrap(), 0o100644).unwrap();
            let tree = repo.find_tree(tb.write().unwrap()).unwrap();
            let parent = out.last().map(|o| repo.find_commit(*o).unwrap());
            let parents: Vec<&git2::Commit> = parent.iter().collect();
            out.push(repo.commit(Some("HEAD"), &sig, &sig, &format!("c{i}"), &tree, &parents).unwrap());
        }
    }
    (dir, repo, out)
}

fn note(repo: &Repository, on: Oid, cp: &CheckpointData) {
    CheckpointStore::add_note(repo, &repo.find_commit(on).unwrap(), cp).unwrap();
}

fn unbounded() -> ReadBudget {
    ReadBudget {
        max_checkpoints: usize::MAX,
        max_note_bytes: u64::MAX,
        max_total_bytes: u64::MAX,
        deadline: None,
        oversized: Oversized::Stop,
    }
}

fn ids(repo: &Repository, budget: &ReadBudget) -> (Vec<String>, WalkReport) {
    let mut seen = Vec::new();
    let report = walk_recent(repo, REF, budget, |n| match n.header() {
        Ok(h) => {
            seen.push(h.id);
            Visit::Used
        }
        Err(_) => Visit::Unreadable,
    });
    (seen, report)
}

#[test]
fn notes_arrive_newest_write_first_and_an_overwritten_one_only_once() {
    let (_d, repo, c) = repo(3);
    note(&repo, c[0], &checkpoint("first", 1, 0));
    note(&repo, c[1], &checkpoint("second", 2, 0));
    note(&repo, c[2], &checkpoint("third", 3, 0));
    // Re-checkpointing commit 0 is the newest write; its old version is still
    // in the log further back and must not be read as a fourth checkpoint.
    note(&repo, c[0], &checkpoint("first-again", 4, 0));

    let (seen, report) = ids(&repo, &unbounded());
    assert_eq!(seen, vec!["first-again", "third", "second"]);
    assert_eq!(report.total, 3);
    assert_eq!(report.used, 3);
    assert_eq!(report.stop, WalkStop::Complete);
    assert!(report.is_whole());
    assert_eq!(report.shortfall(false), None);
}

#[test]
fn an_unbounded_walk_reads_exactly_the_notes_the_full_scan_reads() {
    let (_d, repo, c) = repo(6);
    for (i, commit) in c.iter().enumerate() {
        note(&repo, *commit, &checkpoint(&format!("cp{i}"), 10 + i as u64, i * 10));
    }
    note(&repo, c[2], &checkpoint("cp2-rewritten", 99, 0));
    let (mut seen, _) = ids(&repo, &unbounded());
    let mut all: Vec<String> = CheckpointStore::get_all_checkpoints(&repo).unwrap().into_iter().map(|c| c.id).collect();
    seen.sort();
    all.sort();
    assert_eq!(seen, all);
}

#[test]
fn the_count_limit_stops_after_that_many_used_notes() {
    let (_d, repo, c) = repo(3);
    for (i, commit) in c.iter().enumerate() {
        note(&repo, *commit, &checkpoint(&format!("cp{i}"), i as u64, 0));
    }
    let (seen, report) = ids(&repo, &ReadBudget { max_checkpoints: 2, ..unbounded() });
    assert_eq!(seen, vec!["cp2", "cp1"]);
    assert_eq!(report.stop, WalkStop::Count);
    assert_eq!(report.shortfall(true), None, "a fixed window is a whole answer");
    assert_eq!(
        report.shortfall(false).as_deref(),
        Some("Read the newest 2 of 3 checkpoints; stopped because the read limit was reached.")
    );
}

#[test]
fn an_oversized_newest_note_stops_the_walk_before_anything_is_read() {
    let (_d, repo, c) = repo(2);
    note(&repo, c[0], &checkpoint("small", 1, 0));
    note(&repo, c[1], &checkpoint("big", 2, 5_000));
    let mut visited = 0;
    let report = walk_recent(&repo, REF, &ReadBudget { max_note_bytes: 1_000, ..unbounded() }, |_| {
        visited += 1;
        Visit::Used
    });
    assert_eq!(visited, 0, "an older note must not stand in for the newest");
    assert!(matches!(report.stop, WalkStop::NoteTooLarge { bytes } if bytes > 5_000));
    assert!(report.newest_too_large().is_some());
    assert_eq!(report.bytes_read, 0);
}

#[test]
fn skipping_oversized_notes_counts_them_and_tells_later_notes() {
    let (_d, repo, c) = repo(3);
    note(&repo, c[0], &checkpoint("old", 1, 0));
    note(&repo, c[1], &checkpoint("big", 2, 5_000));
    note(&repo, c[2], &checkpoint("new", 3, 0));
    let mut seen = Vec::new();
    let report = walk_recent(
        &repo,
        REF,
        &ReadBudget { max_note_bytes: 1_000, oversized: Oversized::Skip, ..unbounded() },
        |n| {
            seen.push((n.header().unwrap().id, n.skipped_before));
            Visit::Used
        },
    );
    assert_eq!(seen, vec![("new".to_string(), 0), ("old".to_string(), 1)]);
    assert_eq!(report.skipped_oversized, 1);
    assert_eq!(report.stop, WalkStop::Complete);
    assert!(!report.is_whole());
    assert_eq!(
        report.shortfall(false).as_deref(),
        Some("Read 2 of 3 checkpoints; 1 note over the per-note limit was skipped.")
    );
}

#[test]
fn the_total_byte_limit_and_the_deadline_each_stop_the_walk() {
    let (_d, repo, c) = repo(3);
    for (i, commit) in c.iter().enumerate() {
        note(&repo, *commit, &checkpoint(&format!("cp{i}"), i as u64, 400));
    }
    let (seen, report) = ids(&repo, &ReadBudget { max_total_bytes: 900, ..unbounded() });
    assert_eq!(seen.len(), 1, "the second note would pass the total");
    assert_eq!(report.stop, WalkStop::TotalBytes);

    let past = Instant::now() - Duration::from_millis(1);
    let (seen, report) = ids(&repo, &ReadBudget { deadline: Some(past), ..unbounded() });
    assert!(seen.is_empty());
    assert_eq!(report.stop, WalkStop::Deadline);
    assert!(report.shortfall(false).unwrap().contains("time limit"));
}

#[test]
fn a_visitor_that_has_enough_ends_the_walk_whole() {
    let (_d, repo, c) = repo(3);
    for (i, commit) in c.iter().enumerate() {
        note(&repo, *commit, &checkpoint(&format!("cp{i}"), i as u64, 0));
    }
    let mut visited = 0;
    let report = walk_recent(&repo, REF, &unbounded(), |_| {
        visited += 1;
        Visit::Enough
    });
    assert_eq!(visited, 1);
    assert_eq!(report.stop, WalkStop::Satisfied);
    assert!(report.is_whole());
}

#[test]
fn an_unreadable_note_does_not_count_toward_the_limit() {
    let (_d, repo, c) = repo(3);
    note(&repo, c[0], &checkpoint("cp0", 1, 0));
    note(&repo, c[1], &checkpoint("cp1", 2, 0));
    let sig = Signature::now("t", "t@t").unwrap();
    repo.note(&sig, &sig, Some(REF), c[2], "not a checkpoint", true).unwrap();
    let (seen, report) = ids(&repo, &ReadBudget { max_checkpoints: 2, ..unbounded() });
    assert_eq!(seen, vec!["cp1", "cp0"]);
    assert_eq!(report.unreadable, 1);
}

#[test]
fn notes_the_caller_already_read_are_counted_but_not_inflated() {
    let (_d, repo, c) = repo(2);
    note(&repo, c[0], &checkpoint("cp0", 1, 0));
    note(&repo, c[1], &checkpoint("cp1", 2, 5_000));
    let newest = repo.find_note(Some(REF), c[1]).unwrap().id();
    let mut seen = Vec::new();
    let report = walk_recent_except(&repo, REF, &ReadBudget { max_note_bytes: 1_000, ..unbounded() }, &[newest], |n| {
        seen.push(n.header().unwrap().id);
        Visit::Used
    });
    assert_eq!(seen, vec!["cp0"]);
    assert_eq!(report.used, 2);
    assert_eq!(report.stop, WalkStop::Complete);
}

#[test]
fn an_empty_store_is_a_complete_answer() {
    let (_d, repo, _) = repo(1);
    let (seen, report) = ids(&repo, &unbounded());
    assert!(seen.is_empty());
    assert_eq!(report.total, 0);
    assert!(report.is_whole());
}

fn node_in(file: &str, name: &str, padding: usize) -> crate::models::AstNode {
    serde_json::from_value(serde_json::json!({
        "node_id": format!("{file}:{name}"),
        "kind": "function_item",
        "identifier": name,
        "content_hash": format!("h-{file}-{name}"),
        "children": [],
        "dependencies": [],
        "derived_from": null,
        "file_path": file,
        "doc_comment": "d".repeat(padding),
    }))
    .unwrap()
}

/// A note in the form every build before save points wrote: the whole
/// checkpoint as one JSON blob.
fn legacy_note(repo: &Repository, on: Oid, cp: &CheckpointData) {
    let sig = Signature::now("t", "t@t").unwrap();
    let text = serde_json::to_string(cp).unwrap();
    repo.note(&sig, &sig, Some(REF), on, &text, true).unwrap();
}

#[test]
fn legacy_notes_and_save_points_are_walked_together_newest_first() {
    let (_d, repo, c) = repo(3);
    legacy_note(&repo, c[0], &checkpoint("legacy-old", 1, 0));
    note(&repo, c[1], &checkpoint("save-point", 2, 0));
    legacy_note(&repo, c[2], &checkpoint("legacy-new", 3, 0));
    let mut forms = Vec::new();
    let report = walk_recent(&repo, REF, &unbounded(), |n| {
        forms.push((n.header().unwrap().id, n.point.is_legacy()));
        Visit::Used
    });
    assert_eq!(
        forms,
        vec![
            ("legacy-new".to_string(), true),
            ("save-point".to_string(), false),
            ("legacy-old".to_string(), true)
        ]
    );
    assert_eq!(report.used, 3);
}

#[test]
fn a_save_point_is_held_to_the_per_note_limit_file_by_file() {
    let (_d, repo, c) = repo(1);
    let mut cp = checkpoint("pieces", 1, 0);
    cp.ast_nodes = vec![node_in("small.rs", "a", 0), node_in("big.rs", "b", 5_000)];
    note(&repo, c[0], &cp);

    // Stopping: the oversized file ends the read, and the walk with it.
    let mut got: Vec<String> = Vec::new();
    let report = walk_recent(&repo, REF, &ReadBudget { max_note_bytes: 2_000, ..unbounded() }, |n| {
        match n.nodes::<crate::models::AstNode>(&mut |node| {
            got.push(node.identifier.unwrap_or_default());
            NodeFlow::More
        }) {
            Ok(_) => Visit::Used,
            Err(_) => Visit::Unreadable,
        }
    });
    assert!(matches!(report.stop, WalkStop::NoteTooLarge { bytes } if bytes > 5_000));
    assert_eq!(report.used, 0, "a half-read note is not used when the visitor says so");

    // Skipping: the small file is read, the big one is counted.
    let mut got: Vec<String> = Vec::new();
    let report = walk_recent(
        &repo,
        REF,
        &ReadBudget { max_note_bytes: 2_000, oversized: Oversized::Skip, ..unbounded() },
        |n| {
            n.nodes::<crate::models::AstNode>(&mut |node| {
                got.push(node.identifier.unwrap_or_default());
                NodeFlow::More
            })
            .unwrap();
            Visit::Used
        },
    );
    assert_eq!(got, vec!["a".to_string()]);
    assert_eq!(report.skipped_pieces, 1);
    assert_eq!(report.used, 1);
    assert!(!report.is_whole());
    assert!(report.shortfall(false).unwrap().contains("1 file over the per-note limit was left out"));
}

#[test]
fn the_pieces_a_save_point_reads_count_toward_the_walk_total() {
    let (_d, repo, c) = repo(2);
    let mut old = checkpoint("old", 1, 0);
    old.ast_nodes = vec![node_in("a.rs", "a", 3_000)];
    note(&repo, c[0], &old);
    let mut new = checkpoint("new", 2, 0);
    new.ast_nodes = vec![node_in("b.rs", "b", 3_000)];
    note(&repo, c[1], &new);
    let mut used = Vec::new();
    let report = walk_recent(&repo, REF, &ReadBudget { max_total_bytes: 5_000, ..unbounded() }, |n| {
        match n.point.load(n.budget) {
            Ok(cp) => {
                used.push(cp.id);
                Visit::Used
            }
            Err(_) => Visit::Unreadable,
        }
    });
    assert_eq!(used, vec!["new".to_string()]);
    assert_eq!(report.stop, WalkStop::TotalBytes);
    assert!(report.bytes_read > 3_000);
}

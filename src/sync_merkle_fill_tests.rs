//! The capped graph batch reaches every node over several syncs.

use std::collections::BTreeSet;
use std::convert::Infallible;

use super::super::cursor::FillCursor;
use super::{MerkleNode, MerkleSelector};

fn node(id: &str) -> MerkleNode {
    MerkleNode {
        node_id: id.to_string(),
        kind: "function".into(),
        identifier: None,
        content_hash: format!("h-{id}"),
        children: Vec::new(),
        file_path: Some("src/lib.rs".into()),
    }
}

fn graph(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("n:{i:05}")).collect()
}

/// One sync: `changed` first, then a fill from `all`. The ids sent, and
/// where the fill stopped.
fn sync(cap: usize, after: Option<String>, changed: &[&str], all: &[String]) -> (BTreeSet<String>, Option<String>) {
    let mut select = MerkleSelector::new(cap).filling_after(after);
    let fed: Result<(), Infallible> = select.feed(|_, sink| {
        for id in changed {
            sink(node(id));
        }
        Ok(())
    });
    let Ok(()) = fed;
    if !select.is_full() {
        let fed: Result<(), Infallible> = select.feed_fill(|_, sink| {
            // Reversed, so the cut cannot lean on the order nodes arrive in.
            for id in all.iter().rev() {
                sink(node(id));
            }
            Ok(())
        });
        let Ok(()) = fed;
    }
    let stopped = select.fill_stopped();
    let sent = select.finish().0.iter().map(|r| r["node_id"].as_str().unwrap().to_string()).collect();
    (sent, stopped)
}

#[test]
fn an_unchanged_graph_over_the_cap_is_whole_after_enough_syncs() {
    let all = graph(5_000);
    let mut cloud = BTreeSet::new();
    let mut after = None;
    for _ in 0..3 {
        let (sent, stopped) = sync(2_000, after.clone(), &[], &all);
        assert_eq!(sent.len(), 2_000);
        cloud.extend(sent);
        after = stopped.or(after);
    }
    assert_eq!(cloud.len(), 5_000);
}

#[test]
fn a_fill_past_the_last_id_wraps_to_the_first() {
    let (sent, stopped) = sync(4, Some("n:00007".into()), &[], &graph(10));
    let want: BTreeSet<String> = ["n:00008", "n:00009", "n:00000", "n:00001"].map(String::from).into();
    assert_eq!(sent, want);
    assert_eq!(stopped.as_deref(), Some("n:00001"));
}

#[test]
fn what_changed_is_sent_whatever_the_position_and_does_not_move_it() {
    let (sent, stopped) = sync(4, Some("n:00004".into()), &["n:00000"], &graph(10));
    let want: BTreeSet<String> = ["n:00000", "n:00005", "n:00006", "n:00007"].map(String::from).into();
    assert_eq!(sent, want);
    assert_eq!(stopped.as_deref(), Some("n:00007"));

    // A batch that is all changes leaves the fill where it was.
    let (sent, stopped) = sync(2, Some("n:00004".into()), &["n:00000", "n:00001"], &graph(10));
    assert_eq!(sent.len(), 2);
    assert_eq!(stopped, None);
}

#[test]
fn the_same_position_sends_the_same_batch() {
    let all = graph(50);
    let first = sync(7, Some("n:00020".into()), &[], &all);
    assert_eq!(first, sync(7, Some("n:00020".into()), &[], &all));
}

#[test]
fn a_graph_under_the_cap_is_sent_whole_from_any_position() {
    let all = graph(10);
    let (sent, stopped) = sync(10, Some("n:00003".into()), &[], &all);
    assert_eq!(sent.len(), 10);
    assert_eq!(stopped, None);
}

#[test]
fn only_the_first_fill_continues_from_the_last_sync() {
    let mut select = MerkleSelector::new(3).filling_after(Some("b".into()));
    for ids in [vec!["c"], vec!["a", "d", "e"]] {
        let fed: Result<(), Infallible> = select.feed_fill(|_, sink| {
            for id in &ids {
                sink(node(id));
            }
            Ok(())
        });
        let Ok(()) = fed;
    }
    assert_eq!(select.fill_stopped(), None);
    let rows = select.finish().0;
    let sent: Vec<&str> = rows.iter().map(|r| r["node_id"].as_str().unwrap()).collect();
    assert_eq!(sent, ["a", "c", "d"]);
}

#[test]
fn the_position_is_kept_for_each_cloud_and_repository() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = git2::Repository::init(tmp.path()).unwrap();
    let here = FillCursor::open(Some(&repo), "https://one.example", "o/r");
    assert_eq!(here.get(), None);
    here.set("n:00009");
    assert_eq!(here.get().as_deref(), Some("n:00009"));
    assert_eq!(FillCursor::open(Some(&repo), "https://two.example", "o/r").get(), None);
    assert_eq!(FillCursor::open(Some(&repo), "https://one.example", "o/other").get(), None);
    assert!(!tmp.path().join(".aura").exists(), "machine state stays out of the shared folder");

    std::fs::write(repo.commondir().join("AURA_GRAPH_SYNC.json"), "not json").unwrap();
    assert_eq!(here.get(), None);
}

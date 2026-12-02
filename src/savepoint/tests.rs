//! Save points against real repositories: what survives `git gc` and a
//! push and clone, what an older reader makes of a manifest, and that every
//! answer read from what changed is the answer the whole graph gives.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::Command;

use git2::{IndexAddOption, Oid, Repository, Signature, Time};

use super::build::PieceSet;
use super::capture::{capture_head, Captured};
use super::format::{self, Manifest, SaveMeta};
use super::legacy;
use super::read::{Budget, SavePoint};
use crate::checkpoint::{CheckpointData, CheckpointStore};
use crate::checkpoint_stream::{header_from_slice, write_note_blob_linked, NodeFlow};
use crate::checkpoint_walk::{walk_recent, Oversized, ReadBudget, Visit};
use crate::deletion_guard;
use crate::edge_delta;
use crate::models::{AstNode, DependencyUri};
use crate::parser::SemanticParser;

fn sig() -> Signature<'static> {
    Signature::new("Aura Agent", "ai@aura.vcs", &Time::new(1_700_000_000, 0)).unwrap()
}

/// A node with only an id and a file.
fn bare(id: &str, path: Option<&str>) -> AstNode {
    AstNode {
        node_id: id.into(),
        kind: "function_item".into(),
        identifier: Some(format!("f_{id}")),
        content_hash: format!("h-{id}"),
        children: vec![],
        dependencies: vec![DependencyUri { name: "helper".into(), uri: None }],
        contains_secret: false,
        is_stub: false,
        derived_from: None,
        confidence: 1.0,
        file_path: path.map(str::to_string),
        start_line: Some(1),
        end_line: Some(2),
        signature: None,
        doc_comment: None,
        top_level: true,
    }
}

/// Nodes in id order, as JSON to compare.
fn by_id(mut nodes: Vec<AstNode>) -> Vec<serde_json::Value> {
    nodes.sort_by(|a, b| a.node_id.cmp(&b.node_id));
    nodes.iter().map(|n| serde_json::to_value(n).unwrap()).collect()
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A scratch repository that commits its worktree and attaches a save point
/// to each commit, the way the pre-commit capture and post-commit persist do.
struct Scratch {
    dir: tempfile::TempDir,
    repo: Repository,
    saves: Cell<usize>,
}

impl Scratch {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        Scratch { dir, repo, saves: Cell::new(0) }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn write(&self, rel: &str, text: &str) {
        let at = self.path().join(rel);
        fs::create_dir_all(at.parent().unwrap()).unwrap();
        fs::write(at, text).unwrap();
    }

    fn remove(&self, rel: &str) {
        fs::remove_file(self.path().join(rel)).unwrap();
    }

    /// Stage the worktree, capture it on the newest save point, commit, and
    /// attach the manifest linked to its pieces. Returns the capture (for
    /// the gates) and the commit.
    fn save(&self, touched: &[&str]) -> (Captured<'_>, Oid) {
        let n = self.saves.get() + 1;
        self.saves.set(n);
        let mut index = self.repo.index().unwrap();
        index.add_all(["*"].iter(), IndexAddOption::DEFAULT, None).unwrap();
        index.update_all(["*"].iter(), None).unwrap();
        index.write().unwrap();

        let touched: BTreeSet<String> = touched.iter().map(|s| s.to_string()).collect();
        let mut parser = SemanticParser::new().unwrap();
        let captured = capture_head(&self.repo, &index, touched, &mut parser, |_| {}).unwrap();

        let tree = self.repo.find_tree(index.write_tree().unwrap()).unwrap();
        let parent = self.repo.head().ok().and_then(|h| h.peel_to_commit().ok());
        let parents: Vec<&git2::Commit> = parent.iter().collect();
        let commit = self
            .repo
            .commit(Some("HEAD"), &sig(), &sig(), &format!("save {n}"), &tree, &parents)
            .unwrap();

        let meta = SaveMeta {
            id: format!("save-{n}"),
            agent_id: "test".into(),
            intent: format!("save number {n}"),
            timestamp: 1_763_000_000_000 + n as u64,
            ..Default::default()
        };
        let manifest = Manifest::new(meta, captured.pieces.clone());
        let blob = self.repo.blob(&manifest.to_vec().unwrap()).unwrap();
        let link = manifest.pieces_commit().unwrap();
        write_note_blob_linked(&self.repo, CheckpointStore::NOTES_REF, commit, blob, &sig(), Some(link)).unwrap();
        (captured, commit)
    }
}

/// Every note on the notes ref, read whole: checkpoint id → nodes.
fn read_every_note(repo: &Repository) -> BTreeMap<String, Vec<serde_json::Value>> {
    let mut out = BTreeMap::new();
    for (blob, _) in repo.notes(Some(CheckpointStore::NOTES_REF)).unwrap().flatten() {
        let data = SavePoint::open(repo, blob).unwrap().load(&Budget::unlimited()).unwrap();
        out.insert(data.id.clone(), by_id(data.ast_nodes));
    }
    out
}

const A: &str = "pub fn alpha(x: u32) -> u32 {\n    x + 1\n}\n\npub fn beta() -> u32 {\n    alpha(2)\n}\n";
const B: &str = "pub fn gamma() -> u32 {\n    beta() + 3\n}\n";
const C: &str = "pub fn delta() -> u32 {\n    4\n}\n";

/// Three save points over three files, each changing one of them.
fn three_saves(s: &Scratch) {
    s.write("src/a.rs", A);
    s.write("src/b.rs", B);
    s.write("lib/c.rs", C);
    s.save(&["src/a.rs", "src/b.rs", "lib/c.rs"]);
    s.write("src/a.rs", &A.replace("x + 1", "x + 10"));
    s.save(&["src/a.rs"]);
    s.write("lib/c.rs", &C.replace('4', "40"));
    s.save(&["lib/c.rs"]);
}

// ── reachability ─────────────────────────────────────────────────────────

#[test]
fn every_save_point_reads_back_whole_after_gc_prunes_everything_unreachable() {
    let s = Scratch::new();
    three_saves(&s);
    let before = read_every_note(&s.repo);
    assert_eq!(before.len(), 3);
    assert!(before.values().all(|nodes| !nodes.is_empty()));

    // A control: pieces nothing links to are exactly what gc removes, so
    // surviving it is the link's doing and not gc's leniency.
    let mut stray = PieceSet::new(&s.repo).unwrap();
    stray.put("src/stray.rs", None, &[bare("stray-only", Some("src/stray.rs"))]).unwrap();
    let stray = stray.finish().unwrap();
    let stray_commit = Oid::from_str(&stray.commit).unwrap();
    assert!(s.repo.find_commit(stray_commit).is_ok());

    git(s.path(), &["gc", "--prune=now", "--quiet"]);

    let repo = Repository::open(s.path()).unwrap();
    assert!(repo.find_commit(stray_commit).is_err(), "gc kept an unlinked pieces commit");
    assert_eq!(read_every_note(&repo), before);
    git(s.path(), &["fsck", "--no-dangling"]);
}

#[test]
fn a_pushed_and_cloned_store_reads_back_whole() {
    let s = Scratch::new();
    three_saves(&s);
    let before = read_every_note(&s.repo);

    let remote = tempfile::tempdir().unwrap();
    git(remote.path(), &["init", "--bare", "--quiet"]);
    let url = remote.path().to_str().unwrap();
    git(s.path(), &["push", "--quiet", url, "HEAD:refs/heads/main", "refs/notes/aura:refs/notes/aura"]);

    let clone = tempfile::tempdir().unwrap();
    let into = clone.path().join("copy");
    let out = Command::new("git")
        .args(["clone", "--quiet", "--branch", "main", url])
        .arg(&into)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    git(&into, &["fetch", "--quiet", "origin", "refs/notes/aura:refs/notes/aura"]);
    // And the clone keeps them through its own gc.
    git(&into, &["gc", "--prune=now", "--quiet"]);

    let copy = Repository::open(&into).unwrap();
    assert_eq!(read_every_note(&copy), before);
    let newest = CheckpointStore::latest_save_point(&copy).unwrap();
    assert_eq!(newest.header().unwrap().id, "save-3");
    assert!(newest.changes().unwrap().is_some(), "the clone can tell what the newest save point changed");
}

// ── what older readers see ───────────────────────────────────────────────

#[test]
fn an_older_reader_reads_a_manifest_as_a_checkpoint_with_no_nodes() {
    let s = Scratch::new();
    three_saves(&s);
    let point = CheckpointStore::latest_save_point(&s.repo).unwrap();
    let bytes = s.repo.find_blob(point.blob()).unwrap().content().to_vec();
    assert!(format::is_manifest(&bytes));

    // Every released client deserializes a note as `CheckpointData`, or
    // streams its header; both must call it readable, with its id and no
    // nodes — never fail, which would send them scanning the whole store.
    let as_whole: CheckpointData = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(as_whole.id, "save-3");
    assert_eq!(as_whole.intent, "save number 3");
    assert!(as_whole.ast_nodes.is_empty());
    let header = header_from_slice(&bytes).unwrap();
    assert_eq!((header.id.as_str(), header.node_count), ("save-3", 0));

    // While this build reads every node, and knows how many there are.
    assert!(point.header().unwrap().node_count > 0);
    assert_eq!(point.load(&Budget::unlimited()).unwrap().ast_nodes.len(), point.header().unwrap().node_count);
}

#[test]
fn a_history_of_legacy_notes_and_manifests_reads_newest_first_and_builds_on_the_legacy_one() {
    let s = Scratch::new();
    s.write("src/a.rs", A);
    s.write("src/b.rs", B);
    // An older client's whole-graph note on the first commit, with the
    // content keys it recorded for each file.
    let mut index = s.repo.index().unwrap();
    index.add_all(["*"].iter(), IndexAddOption::DEFAULT, None).unwrap();
    index.write().unwrap();
    let tree = s.repo.find_tree(index.write_tree().unwrap()).unwrap();
    let first = s.repo.commit(Some("HEAD"), &sig(), &sig(), "legacy", &tree, &[]).unwrap();
    let mut parser = SemanticParser::new().unwrap();
    let mut nodes = parser.parse_file_with_path(A, "rs", "src/a.rs").unwrap();
    nodes.extend(parser.parse_file_with_path(B, "rs", "src/b.rs").unwrap());
    let mut file_oids = HashMap::new();
    for e in index.iter() {
        let path = String::from_utf8_lossy(&e.path).into_owned();
        file_oids.insert(path, CheckpointStore::content_key(&e.id.to_string()));
    }
    let legacy = CheckpointData {
        id: "legacy-1".into(),
        agent_id: "old".into(),
        intent: "written by an older client".into(),
        ast_nodes: nodes.clone(),
        timestamp: 1_762_000_000_000,
        intent_vector: None,
        intent_vector_model: None,
        env_fingerprint: None,
        file_oids,
        scope: None,
    };
    let legacy_bytes = serde_json::to_vec(&legacy).unwrap();
    s.repo
        .note(&sig(), &sig(), Some(CheckpointStore::NOTES_REF), first, std::str::from_utf8(&legacy_bytes).unwrap(), true)
        .unwrap();

    // The next capture builds on it: the file the legacy note recorded and
    // that did not change is not parsed again.
    s.write("src/b.rs", &B.replace("+ 3", "+ 30"));
    let (captured, _) = s.save(&["src/b.rs"]);
    assert_eq!((captured.parsed_files, captured.reused_files), (1, 1));
    assert_eq!(captured.previous_id(), Some("legacy-1"));
    // The pieces converted from the legacy note are kept by nothing, so the
    // new save point names no base and what it changed is not known.
    assert_eq!(captured.pieces.base, None);
    assert!(captured.point().changes().unwrap().is_none());
    drop(captured);

    let mut seen: Vec<(String, bool)> = Vec::new();
    let budget = ReadBudget {
        max_checkpoints: 10,
        max_note_bytes: u64::MAX,
        max_total_bytes: u64::MAX,
        deadline: None,
        oversized: Oversized::Stop,
    };
    let report = walk_recent(&s.repo, CheckpointStore::NOTES_REF, &budget, |note| {
        seen.push((note.header().unwrap().id, note.point.is_legacy()));
        Visit::Used
    });
    assert!(report.is_whole());
    assert_eq!(seen, vec![("save-1".to_string(), false), ("legacy-1".to_string(), true)]);

    // The legacy note is untouched and still reads as it was written.
    let old = CheckpointStore::save_point_on(&s.repo, first).unwrap();
    assert_eq!(s.repo.find_blob(old.blob()).unwrap().content(), legacy_bytes.as_slice());
    assert_eq!(by_id(old.load(&Budget::unlimited()).unwrap().ast_nodes), by_id(nodes));
}

// ── what a capture writes ────────────────────────────────────────────────

#[test]
fn a_capture_parses_only_the_changed_file_and_names_exactly_what_it_changed() {
    let s = Scratch::new();
    s.write("src/a.rs", A);
    s.write("src/b.rs", B);
    s.write("lib/c.rs", C);
    let (first, _) = s.save(&["src/a.rs", "src/b.rs", "lib/c.rs"]);
    assert_eq!((first.parsed_files, first.reused_files), (3, 0));
    let first_pieces = first.pieces.clone();
    drop(first);

    s.write("lib/c.rs", &C.replace('4', "40"));
    let (second, _) = s.save(&["lib/c.rs"]);
    assert_eq!((second.parsed_files, second.reused_files), (1, 2));
    assert_eq!(second.pieces.base.as_deref(), Some(first_pieces.nodes.as_str()));
    let second_pieces = second.pieces.clone();
    drop(second);

    let point = CheckpointStore::latest_save_point(&s.repo).unwrap();
    let changes = point.changes().unwrap().unwrap();
    assert_eq!(changes.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(), vec!["lib/c.rs"]);
    // The unchanged folder is the very same tree object: nothing was written
    // for it.
    let old_tree = s.repo.find_tree(Oid::from_str(&first_pieces.nodes).unwrap()).unwrap();
    let new_tree = s.repo.find_tree(Oid::from_str(&second_pieces.nodes).unwrap()).unwrap();
    assert_eq!(old_tree.get_name("src").unwrap().id(), new_tree.get_name("src").unwrap().id());

    // Nothing changed, nothing parsed — and the graph is the same graph.
    let (third, _) = s.save(&[]);
    assert_eq!((third.parsed_files, third.reused_files), (0, 3));
    assert_eq!(third.pieces.nodes, second_pieces.nodes);
}

#[test]
fn a_file_that_becomes_a_folder_and_back_reads_as_it_was_written() {
    let repo_dir = tempfile::tempdir().unwrap();
    let repo = Repository::init(repo_dir.path()).unwrap();
    let node = |id: &str, path: &str| bare(id, Some(path));

    let mut set = PieceSet::new(&repo).unwrap();
    set.put("pkg", None, &[node("file", "pkg")]).unwrap();
    set.put("lib.rs", None, &[node("lib", "lib.rs")]).unwrap();
    let as_file = set.finish().unwrap();

    let mut set = PieceSet::on(&repo, &as_file).unwrap();
    set.remove("pkg").unwrap();
    set.put("pkg/inner.rs", None, &[node("inner", "pkg/inner.rs")]).unwrap();
    let as_folder = set.finish().unwrap();

    let mut set = PieceSet::on(&repo, &as_folder).unwrap();
    set.remove("pkg/inner.rs").unwrap();
    set.put("pkg", None, &[node("file-again", "pkg")]).unwrap();
    let back = set.finish().unwrap();

    let ids = |pieces: &format::Pieces| {
        let point = SavePoint::of_pieces(&repo, pieces.clone());
        let mut out: Vec<String> = Vec::new();
        point
            .nodes::<serde_json::Value>(&Budget::unlimited(), &mut |n| {
                out.push(n["node_id"].as_str().unwrap().to_string());
                NodeFlow::More
            })
            .unwrap();
        out.sort();
        (out, point.files(&Budget::unlimited()).unwrap())
    };
    assert_eq!(ids(&as_file), (vec!["file".into(), "lib".into()], vec!["lib.rs".into(), "pkg".into()]));
    assert_eq!(ids(&as_folder), (vec!["inner".into(), "lib".into()], vec!["lib.rs".into(), "pkg/inner.rs".into()]));
    assert_eq!(ids(&back), (vec!["file-again".into(), "lib".into()], vec!["lib.rs".into(), "pkg".into()]));
    assert_eq!(as_folder.node_count, 2);
    assert_eq!(back.node_count, 2);

    let changed = SavePoint::of_pieces(&repo, as_folder).changes().unwrap().unwrap();
    let mut paths: Vec<&str> = changed.iter().map(|c| c.path.as_str()).collect();
    paths.sort();
    assert_eq!(paths, vec!["pkg", "pkg/inner.rs"]);
}

#[test]
fn a_commit_that_turns_a_file_into_a_folder_captures_like_any_other() {
    // `kit.rs` is parsed, so both trees hold an entry where a folder of the
    // same name appears in the next commit, and goes again in the one after.
    let s = Scratch::new();
    s.write("src/a.rs", A);
    s.write("kit.rs", C);
    s.save(&["src/a.rs", "kit.rs"]);

    s.remove("kit.rs");
    s.write("kit.rs/b.rs", B);
    let (second, _) = s.save(&["kit.rs", "kit.rs/b.rs"]);
    assert_eq!((second.parsed_files, second.reused_files), (1, 1));
    let point = second.point();
    assert_eq!(point.files(&Budget::unlimited()).unwrap(), vec!["kit.rs/b.rs".to_string(), "src/a.rs".to_string()]);
    let keys = point.content_keys().unwrap();
    assert!(keys.contains_key("kit.rs/b.rs") && !keys.contains_key("kit.rs"));
    drop(second);

    s.remove("kit.rs/b.rs");
    fs::remove_dir(s.path().join("kit.rs")).unwrap();
    s.write("kit.rs", C);
    let (third, _) = s.save(&["kit.rs", "kit.rs/b.rs"]);
    let point = third.point();
    assert_eq!(point.files(&Budget::unlimited()).unwrap(), vec!["kit.rs".to_string(), "src/a.rs".to_string()]);
    let keys = point.content_keys().unwrap();
    assert!(keys.contains_key("kit.rs") && !keys.contains_key("kit.rs/b.rs"));
    drop(third);

    let every = read_every_note(&s.repo);
    let names = |id: &str| -> Vec<String> {
        let mut names: Vec<String> =
            every[id].iter().filter_map(|n| n["identifier"].as_str().map(str::to_string)).collect();
        names.sort();
        names.dedup();
        names
    };
    assert!(names("save-1").contains(&"delta".to_string()));
    assert!(names("save-2").contains(&"gamma".to_string()) && !names("save-2").contains(&"delta".to_string()));
    assert!(names("save-3").contains(&"delta".to_string()) && !names("save-3").contains(&"gamma".to_string()));
    assert!(names("save-3").contains(&"alpha".to_string()));
}

#[test]
fn a_whole_checkpoint_cut_into_pieces_reads_back_every_node_including_odd_paths() {
    let repo_dir = tempfile::tempdir().unwrap();
    let repo = Repository::init(repo_dir.path()).unwrap();
    let node = |id: &str, path: Option<&str>, secret: bool| AstNode { contains_secret: secret, ..bare(id, path) };
    // Interleaved files, nodes with no file, and paths git would refuse as
    // tree entries.
    let nodes = vec![
        node("1", Some("src/a.rs"), false),
        node("2", Some("src/b.rs"), true),
        node("3", Some("src/a.rs"), false),
        node("4", None, false),
        node("5", Some("../outside.rs"), false),
        node("6", Some(".git/hooks/x.rs"), false),
        node("7", Some("src//double.rs"), false),
    ];
    let data = CheckpointData {
        id: "whole".into(),
        agent_id: "a".into(),
        intent: "i".into(),
        ast_nodes: nodes.clone(),
        timestamp: 1,
        intent_vector: None,
        intent_vector_model: None,
        env_fingerprint: None,
        file_oids: HashMap::new(),
        scope: None,
    };
    let from_memory = legacy::pieces_of(&repo, &data).unwrap();
    let (_, from_note) = legacy::pieces_of_note(&repo, &serde_json::to_vec(&data).unwrap()).unwrap();
    assert_eq!(from_memory, from_note);
    assert_eq!(from_memory.node_count, nodes.len());
    assert!(from_memory.loose.is_some());
    assert_eq!(from_memory.secret_files, vec!["src/b.rs".to_string()]);

    let point = SavePoint::of_pieces(&repo, from_memory);
    assert_eq!(by_id(point.load(&Budget::unlimited()).unwrap().ast_nodes), by_id(nodes));

    // A lookup by file finds odd paths too.
    let mut found: Vec<String> = Vec::new();
    point
        .nodes_in::<AstNode>(&Budget::unlimited(), &["../outside.rs", "src/a.rs", ""], &mut |n| {
            found.push(n.node_id);
            NodeFlow::More
        })
        .unwrap();
    found.sort();
    assert_eq!(found, vec!["1", "3", "4", "5"]);
}

// ── reads that skip what is already known ────────────────────────────────

#[test]
fn reading_newest_first_and_skipping_walked_folders_keeps_the_same_files() {
    let s = Scratch::new();
    s.write("src/a/x.rs", A);
    s.write("src/b/y.rs", B);
    s.write("lib/z.rs", C);
    s.save(&["src/a/x.rs", "src/b/y.rs", "lib/z.rs"]);
    s.write("src/a/x.rs", &A.replace("x + 1", "x + 2"));
    s.save(&["src/a/x.rs"]);

    let mut points: Vec<SavePoint<'_>> = Vec::new();
    let budget = ReadBudget {
        max_checkpoints: 10,
        max_note_bytes: u64::MAX,
        max_total_bytes: u64::MAX,
        deadline: None,
        oversized: Oversized::Stop,
    };
    walk_recent(&s.repo, CheckpointStore::NOTES_REF, &budget, |note| {
        points.push(SavePoint::open(&s.repo, note.point.blob()).unwrap());
        Visit::Used
    });
    assert_eq!(points.len(), 2);

    // Newest version of each file, read the plain way.
    let mut plain: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut plain_offered = 0usize;
    for point in &points {
        let mut here: BTreeMap<String, Vec<String>> = BTreeMap::new();
        point
            .nodes_where::<AstNode>(&Budget::unlimited(), &|_| true, &mut |n| {
                plain_offered += 1;
                here.entry(n.file_path.clone().unwrap()).or_default().push(n.content_hash.clone());
                NodeFlow::More
            })
            .unwrap();
        for (path, hashes) in here {
            plain.entry(path).or_insert(hashes);
        }
    }

    let mut walked: HashSet<Oid> = HashSet::new();
    let mut skipping: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut skipping_offered = 0usize;
    for point in &points {
        let mut entered: HashSet<Oid> = HashSet::new();
        let mut here: BTreeMap<String, Vec<String>> = BTreeMap::new();
        point
            .nodes_where_unwalked::<AstNode>(&Budget::unlimited(), &walked, &mut entered, &|_| true, &mut |n| {
                skipping_offered += 1;
                here.entry(n.file_path.clone().unwrap()).or_default().push(n.content_hash.clone());
                NodeFlow::More
            })
            .unwrap();
        for (path, hashes) in here {
            skipping.entry(path).or_insert(hashes);
        }
        walked.extend(entered);
    }

    assert_eq!(skipping, plain);
    assert!(skipping_offered < plain_offered, "the older save point's unchanged folders were read again");
}

#[test]
fn saved_nodes_stand_in_for_a_parse_only_while_the_file_is_unchanged() {
    let s = Scratch::new();
    s.write("src/a.rs", A);
    s.write("src/empty.rs", "// nothing to parse here\n");
    s.save(&["src/a.rs", "src/empty.rs"]);
    let point = CheckpointStore::latest_save_point(&s.repo).unwrap();
    let budget = Budget::unlimited();

    let saved: Vec<AstNode> = point.nodes_if_unchanged(&budget, "src/a.rs", A.as_bytes()).unwrap().unwrap();
    let parsed = SemanticParser::new().unwrap().parse_file_with_path(A, "rs", "src/a.rs").unwrap();
    assert_eq!(by_id(saved), by_id(parsed));

    let edited = A.replace("x + 1", "x + 5");
    assert!(point.nodes_if_unchanged::<AstNode>(&budget, "src/a.rs", edited.as_bytes()).unwrap().is_none());
    assert!(point.nodes_if_unchanged::<AstNode>(&budget, "src/never.rs", A.as_bytes()).unwrap().is_none());
    if point.files(&budget).unwrap().iter().all(|f| f != "src/empty.rs") {
        // A file that parsed to no nodes is still known, and still unchanged.
        let none: Option<Vec<AstNode>> =
            point.nodes_if_unchanged(&budget, "src/empty.rs", b"// nothing to parse here\n").unwrap();
        assert_eq!(none.map(|n| n.len()), Some(0));
    }
}

// ── the commit gates ─────────────────────────────────────────────────────

#[test]
fn the_gates_answer_from_what_changed_as_they_would_from_both_whole_graphs() {
    let s = Scratch::new();
    s.write("src/a.rs", A);
    s.write("src/b.rs", B);
    s.write("lib/c.rs", C);
    s.write("lib/d.rs", "pub fn epsilon() -> u32 {\n    delta() + alpha(1)\n}\n");
    s.save(&["src/a.rs", "src/b.rs", "lib/c.rs", "lib/d.rs"]);
    let before = CheckpointStore::latest_save_point(&s.repo).unwrap().load(&Budget::unlimited()).unwrap();

    // alpha changes body, beta stops calling alpha and calls delta, and
    // gamma's file is removed; lib/ is untouched but calls into src/a.rs.
    s.write("src/a.rs", "pub fn alpha(x: u32) -> u32 {\n    x * 7\n}\n\npub fn beta() -> u32 {\n    delta()\n}\n");
    s.remove("src/b.rs");
    let touched = ["src/a.rs", "src/b.rs"];
    let (captured, _) = s.save(&touched);
    let review = captured.review().unwrap().expect("there is a previous save point");
    let after = captured.point().load(&Budget::unlimited()).unwrap();
    let commit_nodes = captured.commit_nodes().to_vec();
    drop(captured);

    // The deletion guard, as it was written against two whole graphs.
    let staged: HashSet<String> = after.ast_nodes.iter().filter_map(|n| n.identifier.clone()).collect();
    let deleted = deletion_guard::detect_deleted_nodes(before.ast_nodes.iter().map(|n| n.identifier.as_deref()), &staged);
    assert!(deleted.contains(&"gamma".to_string()), "{deleted:?}");
    assert_eq!(review.deleted, deleted);

    // Edge delta.
    let touched_set: BTreeSet<String> = touched.iter().map(|s| s.to_string()).collect();
    let whole = edge_delta::diff_edges(&before.ast_nodes, &after.ast_nodes).within_files(&touched_set);
    let lines = |changes: &[edge_delta::EdgeChange]| {
        let mut v: Vec<String> = changes.iter().map(|c| format!("{:?} {}", c.file, c.evidence())).collect();
        v.sort();
        v
    };
    assert!(!whole.removed.is_empty(), "beta dropped its call to alpha");
    assert_eq!(lines(&review.edges.removed), lines(&whole.removed));
    assert_eq!(lines(&review.edges.added), lines(&whole.added));
    let _ = commit_nodes;

    // Blast radius.
    let past: HashSet<(Option<&str>, &str)> =
        before.ast_nodes.iter().map(|n| (n.identifier.as_deref(), n.content_hash.as_str())).collect();
    let modified: Vec<&str> = after
        .ast_nodes
        .iter()
        .filter(|n| !past.contains(&(n.identifier.as_deref(), n.content_hash.as_str())))
        .filter_map(|n| n.identifier.as_deref())
        .collect();
    let mut tainted: Vec<String> = Vec::new();
    for node in &before.ast_nodes {
        if node.dependencies.iter().any(|d| modified.contains(&d.name.as_str())) {
            if let Some(name) = &node.identifier {
                if !tainted.contains(name) {
                    tainted.push(name.clone());
                }
            }
        }
    }
    assert!(tainted.contains(&"epsilon".to_string()), "an unchanged file calls the changed alpha: {tainted:?}");
    let mut from_changes = review.tainted.clone();
    from_changes.sort();
    tainted.sort();
    assert_eq!(from_changes, tainted);
}

// ── a legacy note too big to read whole ──────────────────────────────────

/// A whole-graph note over the size [`SavePoint::open`] reads up front is
/// streamed from the object store while it is a loose object and through
/// git once it is packed; both give exactly what reading its bytes gives.
#[test]
fn a_big_legacy_note_reads_the_same_streamed_loose_and_through_git_from_a_pack() {
    let repo_dir = tempfile::tempdir().unwrap();
    let repo = Repository::init(repo_dir.path()).unwrap();
    // About 20 MB: 320 nodes over 40 files, each with a 64 KB doc comment.
    let padding = "x".repeat(64 * 1024);
    let nodes: Vec<AstNode> = (0..320)
        .map(|i| AstNode {
            doc_comment: Some(padding.clone()),
            ..bare(&format!("{i:03}"), Some(&format!("src/f{}.rs", i % 40)))
        })
        .collect();
    let data = CheckpointData {
        id: "big".into(),
        agent_id: "a".into(),
        intent: "a legacy note".into(),
        ast_nodes: nodes.clone(),
        timestamp: 7,
        intent_vector: None,
        intent_vector_model: None,
        env_fingerprint: None,
        file_oids: (0..40).map(|i| (format!("src/f{i}.rs"), CheckpointStore::content_key(&format!("{:040x}", i + 1)))).collect(),
        scope: None,
    };
    let bytes = serde_json::to_vec(&data).unwrap();
    assert!(bytes.len() > 16 * 1024 * 1024, "the note must be over the size read up front");
    let blob = repo.blob(&bytes).unwrap();
    let (meta, expected) = legacy::pieces_of_note(&repo, &bytes).unwrap();
    let header = header_from_slice(&bytes).unwrap();

    let check = |how: &str| {
        let point = SavePoint::open(&repo, blob).unwrap();
        assert_eq!(point.header().unwrap(), header, "{how}: header");
        let (read_meta, pieces) = legacy::pieces_of_point(&repo, &point).unwrap();
        assert_eq!(pieces, expected, "{how}: pieces");
        assert_eq!(read_meta, meta, "{how}: meta");
        assert_eq!(by_id(point.load(&Budget::unlimited()).unwrap().ast_nodes), by_id(nodes.clone()), "{how}: nodes");
    };
    check("loose");
    // Pack everything, the loose copy included, so libgit2 cannot stream it.
    git(repo_dir.path(), &["tag", "keep", &blob.to_string()]);
    git(repo_dir.path(), &["repack", "-a", "-d", "-q"]);
    git(repo_dir.path(), &["prune-packed"]);
    assert!(repo.odb().unwrap().reader(blob).is_err(), "the note is packed now");
    let through_git = super::blob_stream::with_stream(&repo, blob, bytes.len() as u64, |r| {
        let mut got = Vec::new();
        r.read_to_end(&mut got).map(|_| got)
    });
    assert!(through_git.expect("a packed blob streams through git").unwrap() == bytes, "git streams the note's bytes");
    check("packed");

    // A stream stopped early ends git; a blob git does not have is not
    // streamed, and a size that does not match what git reports is refused.
    let first = super::blob_stream::with_stream(&repo, blob, bytes.len() as u64, |r| {
        let mut head = [0u8; 16];
        r.read_exact(&mut head).map(|_| head)
    });
    assert_eq!(&first.unwrap().unwrap()[..], &bytes[..16]);
    let absent = Oid::from_str("0123456789abcdef0123456789abcdef01234567").unwrap();
    assert!(super::blob_stream::with_stream(&repo, absent, 10, |_| ()).is_none());
    assert!(super::blob_stream::with_stream(&repo, blob, 10, |_| ()).is_none());
}

/// What a capture of the index as it stands puts in the save point.
fn captured_text(s: &Scratch, touched: &[&str]) -> String {
    let index = s.repo.index().unwrap();
    let touched: BTreeSet<String> = touched.iter().map(|p| p.to_string()).collect();
    let mut parser = SemanticParser::new().unwrap();
    let captured = capture_head(&s.repo, &index, touched, &mut parser, |_| {}).unwrap();
    serde_json::to_string(captured.commit_nodes()).unwrap()
}

#[test]
fn a_save_point_holds_what_is_staged_and_never_an_unstaged_edit() {
    let s = Scratch::new();
    s.write("a.rs", "pub fn committed_first() {}\n");
    s.save(&["a.rs"]);

    s.write("a.rs", "pub fn staged_second() {}\n");
    let mut index = s.repo.index().unwrap();
    index.add_path(Path::new("a.rs")).unwrap();
    index.write().unwrap();
    s.write("a.rs", "pub fn unstaged_fakevalue7731() {}\n");

    let saved = captured_text(&s, &["a.rs"]);
    assert!(saved.contains("staged_second"), "{saved}");
    assert!(!saved.contains("fakevalue7731"), "{saved}");
}

#[test]
fn an_unchanged_file_reuses_its_piece_however_its_worktree_copy_was_edited() {
    let s = Scratch::new();
    s.write("a.rs", "pub fn committed_first() {}\n");
    s.save(&["a.rs"]);
    s.write("a.rs", "pub fn unstaged_fakevalue7731() {}\n");

    let saved = captured_text(&s, &["a.rs"]);
    assert!(saved.contains("committed_first"), "{saved}");
    assert!(!saved.contains("fakevalue7731"), "{saved}");
}

#[test]
fn a_link_is_not_followed_into_the_save_point() {
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("elsewhere.rs");
    fs::write(&target, "pub fn outside_fakevalue7731() {}\n").unwrap();
    let s = Scratch::new();
    s.write("a.rs", "pub fn ours() {}\n");
    std::os::unix::fs::symlink(&target, s.path().join("link.rs")).unwrap();
    let mut index = s.repo.index().unwrap();
    index.add_all(["*"].iter(), IndexAddOption::DEFAULT, None).unwrap();
    index.write().unwrap();

    let saved = captured_text(&s, &["a.rs", "link.rs"]);
    assert!(saved.contains("ours"), "{saved}");
    assert!(!saved.contains("fakevalue7731"), "{saved}");
}

#[test]
fn a_save_over_an_older_parsers_pieces_keeps_none_of_them_and_still_compares() {
    let s = Scratch::new();
    s.write("a.rs", "pub fn kept_one() {}\n");
    s.write("b.rs", "pub fn gone_fakevalue7731() {}\n");
    let (first, commit) = s.save(&["a.rs", "b.rs"]);
    let mut pieces = first.pieces.clone();
    drop(first);
    pieces.parser -= 1;
    let meta = SaveMeta { id: "older-parser".into(), agent_id: "test".into(), ..Default::default() };
    let manifest = Manifest::new(meta, pieces);
    let blob = s.repo.blob(&manifest.to_vec().unwrap()).unwrap();
    let link = manifest.pieces_commit().unwrap();
    write_note_blob_linked(&s.repo, CheckpointStore::NOTES_REF, commit, blob, &sig(), Some(link)).unwrap();

    s.remove("b.rs");
    let (second, _) = s.save(&["b.rs"]);
    assert_eq!(second.previous_id(), Some("older-parser"));
    assert_eq!((second.parsed_files, second.reused_files), (1, 0));
    assert_eq!(second.pieces.base, None, "older pieces must not be kept as a base");
    assert_eq!(second.pieces.node_count, second.point().load(&Budget::unlimited()).unwrap().ast_nodes.len());
    let kept = serde_json::to_string(&second.point().load(&Budget::unlimited()).unwrap().ast_nodes).unwrap();
    assert!(kept.contains("kept_one") && !kept.contains("fakevalue7731"), "{kept}");
    let review = second.review().unwrap().expect("the older save point is still compared with");
    assert_eq!(review.deleted, vec!["gone_fakevalue7731".to_string()]);
}

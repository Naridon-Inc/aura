use super::*;
use crate::checkpoint::{CheckpointData, CheckpointStore};
use crate::models::{AstNode, DependencyUri};
use git2::{Oid, Repository, Signature, Time};

fn node(i: usize) -> AstNode {
    AstNode {
        node_id: format!("n:{i:04}"),
        kind: "function_definition".to_string(),
        identifier: Some(format!("sym_{i}")),
        content_hash: format!("hash-{i}"),
        children: vec![format!("hash-{}", i + 1)],
        dependencies: vec![
            DependencyUri { name: "helper".into(), uri: None },
            DependencyUri { name: "check_acl".into(), uri: Some("lsp://src/acl.rs#check_acl".into()) },
        ],
        contains_secret: false,
        is_stub: i % 3 == 0,
        derived_from: None,
        confidence: 0.75,
        file_path: Some(format!("src/f{}.rs", i % 4)),
        start_line: Some(1),
        end_line: Some(9),
        // Strings that a careless whitespace stripper would mangle.
        signature: Some(format!("fn sym_{i}(a: u32,  b: &str) -> \"x\\\" {{ }}\"")),
        doc_comment: Some("line one\n\tline two  with  spaces\r\n — and ünïcode".to_string()),
        top_level: i % 2 == 0,
    }
}

fn sample(nodes: usize) -> CheckpointData {
    let mut file_oids = std::collections::HashMap::new();
    file_oids.insert("src/f0.rs".to_string(), "v3:abc".to_string());
    CheckpointData {
        id: "0f3c9a1e-5b2d-4c6e-8f00-123456789abc".to_string(),
        agent_id: "claude".to_string(),
        intent: "Refactor \"retry\" — back off\nexponentially".to_string(),
        ast_nodes: (0..nodes).map(node).collect(),
        timestamp: 1_763_000_000_123,
        intent_vector: Some(vec![0.25, -1.5, 3.0]),
        intent_vector_model: Some("m".into()),
        env_fingerprint: Some("env".into()),
        file_oids,
        scope: Some(serde_json::json!({"repo": "r", "nested": {"a": [1, 2, " x "]}})),
    }
}

/// Nodes in id order, as JSON to compare. A save point lists them file by
/// file, so a checkpoint whose files interleave reads back in another order.
fn by_id(mut nodes: Vec<AstNode>) -> Vec<serde_json::Value> {
    nodes.sort_by(|a, b| a.node_id.cmp(&b.node_id));
    nodes.iter().map(|n| serde_json::to_value(n).unwrap()).collect()
}

fn fixed_sig() -> Signature<'static> {
    Signature::new("Aura Agent", "ai@aura.vcs", &Time::new(1_700_000_000, 0)).unwrap()
}

fn repo_with_commits(n: usize) -> (tempfile::TempDir, Repository, Vec<Oid>) {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    let mut out = Vec::new();
    {
        let sig = fixed_sig();
        for i in 0..n {
            let mut tb = repo.treebuilder(None).unwrap();
            let blob = repo.blob(format!("file {i}").as_bytes()).unwrap();
            tb.insert("f.txt", blob, 0o100644).unwrap();
            let tree = repo.find_tree(tb.write().unwrap()).unwrap();
            let parents: Vec<git2::Commit> = out.last().map(|o| repo.find_commit(*o).unwrap()).into_iter().collect();
            let refs: Vec<&git2::Commit> = parents.iter().collect();
            out.push(repo.commit(Some("HEAD"), &sig, &sig, &format!("c{i}"), &tree, &refs).unwrap());
        }
    }
    (dir, repo, out)
}

// ── header and node readers ──────────────────────────────────────────────

#[test]
fn the_header_reads_what_the_full_parse_reads() {
    let cp = sample(40);
    for bytes in [serde_json::to_vec(&cp).unwrap(), serde_json::to_vec_pretty(&cp).unwrap()] {
        let full: CheckpointData = serde_json::from_slice(&bytes).unwrap();
        let header = header_from_slice(&bytes).unwrap();
        assert_eq!(header.id, full.id);
        assert_eq!(header.agent_id, full.agent_id);
        assert_eq!(header.intent, full.intent);
        assert_eq!(header.timestamp, full.timestamp);
        assert_eq!(header.node_count, full.ast_nodes.len());
        assert_eq!(header.written_at_ms(), full.written_at_ms());
        assert_eq!(header_from_reader(std::io::Cursor::new(&bytes)).unwrap(), header);
    }
}

#[test]
fn a_seconds_valued_timestamp_reads_as_milliseconds_through_the_header() {
    let mut cp = sample(1);
    cp.timestamp = 1_700_000_000;
    let header = header_from_slice(&serde_json::to_vec(&cp).unwrap()).unwrap();
    assert_eq!(header.written_at_ms(), 1_700_000_000_000);
}

#[test]
fn the_header_accepts_and_rejects_exactly_what_the_full_parse_does() {
    let good = serde_json::to_string(&sample(2)).unwrap();
    let base = r#""id":"a","agent_id":"b","intent":"c","ast_nodes":[],"timestamp":1"#;
    let cases: Vec<String> = vec![
        good.clone(),
        format!("{{{base}}}"),
        format!("{{{base},\"unknown_field\":{{\"deep\":[1,2,3]}}}}"),
        format!("{{{base},\"intent_vector\":null,\"scope\":null}}"),
        // Rejected by both:
        format!("{{{base},\"id\":\"again\"}}"),
        format!("{{{base},\"scope\":1,\"scope\":2}}"),
        r#"{"id":"a","agent_id":"b","intent":"c","timestamp":1}"#.to_string(),
        r#"{"id":"a","agent_id":"b","ast_nodes":[],"timestamp":1}"#.to_string(),
        format!("{{{base},\"intent_vector\":\"not a vector\"}}"),
        format!("{{{base},\"file_oids\":[1]}}"),
        format!("{{{base},\"timestamp\":-4}}"),
        format!("{{{base}}} trailing"),
        format!("{{{base}"),
        "[]".to_string(),
        "".to_string(),
    ];
    for case in &cases {
        let full = serde_json::from_str::<CheckpointData>(case).is_ok();
        let header = header_from_slice(case.as_bytes()).is_ok();
        let walked = nodes_from_slice::<AstNode>(case.as_bytes(), |_| NodeFlow::More).is_ok();
        assert_eq!(full, header, "header disagrees on {case}");
        assert_eq!(full, walked, "node walk disagrees on {case}");
    }

    // Counting skips node bodies, so a malformed node is the one thing only
    // the walk that builds nodes catches.
    let bad_node = r#"{"id":"a","agent_id":"b","intent":"c","ast_nodes":[{"node_id":"x"}],"timestamp":1}"#;
    assert!(serde_json::from_str::<CheckpointData>(bad_node).is_err());
    assert!(nodes_from_slice::<AstNode>(bad_node.as_bytes(), |_| NodeFlow::More).is_err());
    assert_eq!(header_from_slice(bad_node.as_bytes()).unwrap().node_count, 1);
}

#[test]
fn every_node_arrives_in_order_and_done_stops_building_but_not_checking() {
    let cp = sample(30);
    let bytes = serde_json::to_vec(&cp).unwrap();

    let mut ids = Vec::new();
    let header = nodes_from_slice::<AstNode>(&bytes, |n| {
        ids.push(n.node_id);
        NodeFlow::More
    })
    .unwrap();
    let expected: Vec<String> = cp.ast_nodes.iter().map(|n| n.node_id.clone()).collect();
    assert_eq!(ids, expected);
    assert_eq!(header.node_count, 30);

    let mut built = 0;
    let header = nodes_from_slice::<AstNode>(&bytes, |_| {
        built += 1;
        if built == 3 { NodeFlow::Done } else { NodeFlow::More }
    })
    .unwrap();
    assert_eq!(built, 3);
    assert_eq!(header.node_count, 30, "the count still covers every node");

    // Still validated to the end after Done.
    let mut broken = String::from_utf8(bytes.clone()).unwrap();
    broken.truncate(broken.len() - 5);
    assert!(nodes_from_slice::<AstNode>(broken.as_bytes(), |_| NodeFlow::Done).is_err());

    let mut via_reader = 0;
    nodes_from_reader::<_, AstNode>(std::io::Cursor::new(&bytes), |_| {
        via_reader += 1;
        NodeFlow::More
    })
    .unwrap();
    assert_eq!(via_reader, 30);
}

#[test]
fn a_light_shape_reads_only_the_fields_it_names() {
    #[derive(serde::Deserialize)]
    struct Light {
        identifier: Option<String>,
        file_path: Option<String>,
    }
    let cp = sample(5);
    let bytes = serde_json::to_vec(&cp).unwrap();
    let mut seen = Vec::new();
    nodes_from_slice::<Light>(&bytes, |n| {
        seen.push((n.identifier.unwrap(), n.file_path.unwrap()));
        NodeFlow::More
    })
    .unwrap();
    assert_eq!(seen[4], ("sym_4".to_string(), "src/f0.rs".to_string()));
}

// ── staged id ────────────────────────────────────────────────────────────

#[test]
fn the_id_reader_finds_the_id_without_needing_the_rest() {
    let cp = sample(10);
    let compact = serde_json::to_vec(&cp).unwrap();
    let pretty = serde_json::to_vec_pretty(&cp).unwrap();
    assert_eq!(id_from_reader(&compact[..]).as_deref(), Some(cp.id.as_str()));
    assert_eq!(id_from_reader(&pretty[..]).as_deref(), Some(cp.id.as_str()));
    // A file cut off after the id still names it: this reads the id, it does
    // not validate the file.
    assert_eq!(id_from_reader(&compact[..120]).as_deref(), Some(cp.id.as_str()));
    assert_eq!(id_from_reader(&b"{\"id\":\"ckpt-42\"}"[..]).as_deref(), Some("ckpt-42"));
    assert_eq!(
        id_from_reader(&br#"{"agent_id":"a","nested":{"id":"no"},"id":"yes"}"#[..]).as_deref(),
        Some("yes"),
        "only the top-level id counts"
    );
    assert_eq!(id_from_reader(&br#"{"agent_id":"a"}"#[..]), None);
    assert_eq!(id_from_reader(&br#"{"id":7}"#[..]), None);
    assert_eq!(id_from_reader(&b"not json"[..]), None);
    assert_eq!(id_from_reader(&b""[..]), None);
}

// ── blobs and notes ──────────────────────────────────────────────────────

/// Write the same notes through libgit2 and through `write_note_blob_linked`
/// (with no link) into
/// two identical repositories; the notes refs must end on the same commit.
fn assert_same_notes_commit(prepare: impl Fn(&Repository, &[Oid]), writes: &[(usize, &str)]) {
    let (_a_dir, a, a_commits) = repo_with_commits(4);
    let (_b_dir, b, b_commits) = repo_with_commits(4);
    assert_eq!(a_commits, b_commits);
    prepare(&a, &a_commits);
    prepare(&b, &b_commits);
    let sig = fixed_sig();
    for (target, text) in writes {
        a.note(&sig, &sig, Some(CheckpointStore::NOTES_REF), a_commits[*target], text, true).unwrap();
        let blob = b.blob(text.as_bytes()).unwrap();
        write_note_blob_linked(&b, CheckpointStore::NOTES_REF, b_commits[*target], blob, &sig, None).unwrap();
        let tip = |r: &Repository| r.find_reference(CheckpointStore::NOTES_REF).unwrap().target().unwrap();
        assert_eq!(tip(&a), tip(&b), "after writing a note on commit {target}");
        let read = b.find_note(Some(CheckpointStore::NOTES_REF), b_commits[*target]).unwrap();
        assert_eq!(read.message(), Some(*text));
    }
}

#[test]
fn a_note_written_from_a_blob_is_the_same_commit_libgit2_writes() {
    assert_same_notes_commit(
        |_, _| {},
        &[(0, "first"), (2, "second"), (0, "first, rewritten"), (3, "fourth"), (1, "{\"json\":true}")],
    );
}

#[test]
fn a_fanned_out_notes_tree_is_descended_into_exactly_as_libgit2_does() {
    // libgit2 never fans out on write, but it reads and extends a tree that
    // `git notes` (or another machine) fanned out. Build one by hand, with the
    // targets of commits 0 and 1 under their two-character directories —
    // commit 1's own note already there, so it is replaced in place.
    let prepare = |repo: &Repository, commits: &[Oid]| {
        let sig = fixed_sig();
        let mut root = repo.treebuilder(None).unwrap();
        for (i, target) in commits.iter().take(2).enumerate() {
            let sha = target.to_string();
            let mut sub = repo.treebuilder(None).unwrap();
            // A neighbour that is not any commit's note.
            let mut other = sha[2..].to_string();
            other.replace_range(37.., if sha.ends_with('0') { "1" } else { "0" });
            sub.insert(&other, repo.blob(b"neighbour").unwrap(), 0o100644).unwrap();
            if i == 1 {
                sub.insert(&sha[2..], repo.blob(b"old note").unwrap(), 0o100644).unwrap();
            }
            root.insert(&sha[..2], sub.write().unwrap(), 0o040000).unwrap();
        }
        // A non-hex entry, which the search skips.
        root.insert("README", repo.blob(b"x").unwrap(), 0o100644).unwrap();
        let tree = repo.find_tree(root.write().unwrap()).unwrap();
        repo.commit(Some(CheckpointStore::NOTES_REF), &sig, &sig, "fanout", &tree, &[]).unwrap();
    };
    assert_same_notes_commit(prepare, &[(0, "into the fanout"), (1, "replaces the old note"), (2, "flat beside it")]);
}

// ── the persist path end to end ─────────────────────────────────────────

#[test]
fn persisting_a_staged_save_point_files_the_same_manifest_and_its_pieces_in_the_shadow_copy() {
    let (_dir, repo, commits) = repo_with_commits(2);
    let cp = sample(20);
    let pieces = crate::savepoint::legacy::pieces_of(&repo, &cp).unwrap();
    let manifest = crate::savepoint::Manifest::new(crate::savepoint::SaveMeta::of(&cp), pieces);
    let blob = repo.blob(&manifest.to_vec().unwrap()).unwrap();
    let link = manifest.pieces_commit().unwrap();
    write_note_blob_linked(&repo, CheckpointStore::NOTES_REF, commits[1], blob, &fixed_sig(), Some(link)).unwrap();
    let header = manifest.header();
    CheckpointStore::condense_blob_to_shadow(&repo, &header, blob).unwrap();

    let note = repo.find_note(Some(CheckpointStore::NOTES_REF), commits[1]).unwrap();
    assert_eq!(note.id(), blob);
    let back = crate::savepoint::SavePoint::open(&repo, blob)
        .unwrap()
        .load(&crate::savepoint::read::Budget::unlimited())
        .unwrap();
    assert_eq!(by_id(back.ast_nodes), by_id(cp.ast_nodes));
    assert_eq!(back.id, cp.id);

    let shadow = repo.find_reference("refs/heads/aura/checkpoints").unwrap().peel_to_tree().unwrap();
    let path = format!("{}/{}/0/checkpoint.json", &cp.id[..2], &cp.id[2..]);
    assert_eq!(shadow.get_path(std::path::Path::new(&path)).unwrap().id(), blob);
    let pieces_path = format!("{}/{}/0/pieces", &cp.id[..2], &cp.id[2..]);
    let pieces_tree = repo.find_commit(link).unwrap().tree_id();
    assert_eq!(shadow.get_path(std::path::Path::new(&pieces_path)).unwrap().id(), pieces_tree);
    let meta_path = format!("{}/{}/metadata.json", &cp.id[..2], &cp.id[2..]);
    let meta_blob = repo.find_blob(shadow.get_path(std::path::Path::new(&meta_path)).unwrap().id()).unwrap();
    let meta: serde_json::Value = serde_json::from_slice(meta_blob.content()).unwrap();
    assert_eq!(meta["ast_node_count"], 20);
    assert_eq!(meta["checkpoint_id"], cp.id.as_str());
    assert_eq!(meta["latest_timestamp"], cp.timestamp);
    let filed = shadow.get_path(std::path::Path::new(&format!("{}/{}/0", &cp.id[..2], &cp.id[2..]))).unwrap();
    let filed = repo.find_tree(filed.id()).unwrap();
    let names: Vec<String> = filed.iter().map(|e| e.name().unwrap().to_string()).collect();
    assert_eq!(names, ["checkpoint.json", "pieces"], "the branch can be pushed: no session, no transcript");
}

#[test]
fn add_note_writes_a_save_point_that_reads_back_whole() {
    let (_dir, repo, commits) = repo_with_commits(1);
    let cp = sample(7);
    let commit = repo.find_commit(commits[0]).unwrap();
    CheckpointStore::add_note(&repo, &commit, &cp).unwrap();
    let note = repo.find_note(Some(CheckpointStore::NOTES_REF), commits[0]).unwrap();
    assert!(crate::savepoint::format::is_manifest(note.message_bytes()));
    let back = crate::savepoint::SavePoint::open(&repo, note.id())
        .unwrap()
        .load(&crate::savepoint::read::Budget::unlimited())
        .unwrap();
    assert_eq!(by_id(back.ast_nodes), by_id(cp.ast_nodes.clone()));
    assert_eq!((back.id, back.agent_id, back.intent, back.timestamp), (cp.id, cp.agent_id, cp.intent, cp.timestamp));
    assert_eq!(back.scope, cp.scope);
    assert_eq!(back.intent_vector, cp.intent_vector);
}

//! A commit's save point, built on the previous one.
//!
//! The capture walks the index and records what is in it: the bytes git is
//! about to commit, never the working copy. A save point travels with the
//! repo, so an edit left unstaged, or text a filter takes out, must not be in
//! one. A file whose content and
//! parser version match what the previous save point recorded is not read,
//! not parsed and not copied: its piece is already in the store and the new
//! trees point at it by id. Only the files that changed are parsed, and only
//! their pieces are written. What the commit gates need from the rest of the
//! graph they ask for in [`super::gates`], which reads only what can matter.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use git2::{Index, ObjectType, Oid, Repository};

use super::build::PieceSet;
use super::format::{Manifest, Pieces};
use super::legacy;
use super::read::{Budget, ReadError, SavePoint};
use super::tree;
use crate::checkpoint::CheckpointStore;
use crate::models::AstNode;

/// The save point a capture builds on.
pub struct Prior<'r> {
    /// Its checkpoint id — the parent named in the new checkpoint's scope.
    pub id: String,
    pub(super) point: SavePoint<'r>,
    pub(super) pieces: Pieces,
    /// Path → piece, for every file that had nodes.
    pub(super) piece_of: HashMap<String, Oid>,
    /// Path → the source blob its nodes were parsed from.
    pub(super) source_of: HashMap<String, Oid>,
    /// Converted from a legacy note for this capture. No note or commit
    /// keeps those pieces, so the capture must not name them as its base.
    pub(super) converted: bool,
}

impl<'r> Prior<'r> {
    /// The newest note as something to build on. A legacy note is converted
    /// into pieces once, streamed a file at a time (from the object store,
    /// when it is a loose object); the note is left as it is.
    pub fn open(repo: &'r Repository, point: SavePoint<'r>) -> Result<Self, ReadError> {
        let converted = point.manifest().is_none();
        let point = match point.manifest() {
            Some(_) => point,
            None => {
                let (meta, pieces) = legacy::pieces_of_point(repo, &point)?;
                SavePoint::from_manifest(repo, Manifest::new(meta, pieces))
            }
        };
        let Some(manifest) = point.manifest() else {
            return Err(ReadError::PiecesMissing("the converted save point".to_string()));
        };
        let pieces = manifest.pieces.clone();
        let id = manifest.id.clone();
        let piece_of = tree_map(repo, &pieces.nodes)?;
        // A source recorded by another parser version names nodes this build
        // would not produce; leaving it out makes the file parse again.
        let source_of = if pieces.parser == CheckpointStore::AST_CACHE_VERSION {
            tree_map(repo, &pieces.sources)?
        } else {
            HashMap::new()
        };
        Ok(Prior { id, point, pieces, piece_of, source_of, converted })
    }

    /// Whether every file is parsed again because these pieces are a legacy
    /// note's or an older parser's. Such a capture starts from empty trees:
    /// counting against the old ones would read every old piece back, and
    /// naming them as a base would keep alive what older builds put in them.
    /// The gates still compare with them.
    fn nothing_to_reuse(&self) -> bool {
        let older = self.converted || self.pieces.parser != CheckpointStore::AST_CACHE_VERSION;
        older && self.source_of.is_empty()
    }
}

fn tree_map(repo: &Repository, id: &str) -> Result<HashMap<String, Oid>, ReadError> {
    let tree = match repo.find_tree(Oid::from_str(id)?) {
        Ok(t) => t,
        Err(e) if e.code() == git2::ErrorCode::NotFound => {
            return Err(ReadError::PiecesMissing(format!("tree {id}")));
        }
        Err(e) => return Err(e.into()),
    };
    let mut map = HashMap::new();
    tree::each_entry::<ReadError>(repo, &tree, &mut |path, oid| {
        map.insert(path.to_string(), oid);
        Ok(true)
    })?;
    Ok(map)
}

/// How one file got into the new save point.
#[derive(Debug, Clone, Copy)]
pub(super) enum State {
    /// Same bytes and parser as last time: its nodes are its previous piece.
    Reused {
        piece: Option<Oid>,
        /// The blob its piece was parsed from.
        source: Oid,
    },
    /// Parsed now. `old` is its previous piece, if it had one.
    Parsed { old: Option<Oid> },
}

#[derive(Debug, Clone)]
pub(super) struct Recorded {
    pub(super) path: String,
    pub(super) state: State,
}

/// The parts of a capture that belong to the command running it.
pub struct Parse<'a> {
    /// The language to parse `path` as, or `None` to leave the file out.
    pub language: &'a dyn Fn(&str) -> Option<String>,
    /// Parse `source` as `language` for `path`; `None` when it cannot be.
    pub parse: &'a mut dyn FnMut(&str, &str, &str) -> Option<Vec<AstNode>>,
    /// Called for every node flagged as a possible secret, in index order —
    /// including the nodes of unchanged files, which the commit check has
    /// always looked at.
    pub on_secret: &'a mut dyn FnMut(&AstNode),
}

/// A captured save point and what the commit gates need to judge it.
pub struct Captured<'r> {
    pub(super) repo: &'r Repository,
    pub(super) workdir: PathBuf,
    pub(super) prior: Option<Prior<'r>>,
    pub pieces: Pieces,
    /// Every file recorded, in index order.
    pub(super) files: Vec<Recorded>,
    /// Files the previous save point had that this one does not, with their
    /// previous piece, in path order.
    pub(super) removed: Vec<(String, Oid)>,
    /// The name and hash of every node parsed now, when there is a previous
    /// save point to compare with — all the gates ask of a fresh node. The
    /// nodes themselves are already in their pieces, so a capture that
    /// re-parses the whole repository does not hold its whole graph again.
    pub(super) fresh: Vec<Fresh>,
    /// Nodes of the files this commit writes, in index order.
    pub(super) commit_nodes: Vec<AstNode>,
    pub(super) touched: BTreeSet<String>,
    pub parsed_files: usize,
    pub reused_files: usize,
}

/// A node parsed by this capture, as the gates compare it.
pub(super) struct Fresh {
    pub identifier: Option<String>,
    pub content_hash: String,
}

/// The bytes of blob `id`, which is what git commits for `path`.
///
/// The worktree copy stands in only when it is exactly that blob, which saves
/// unpacking it. An unstaged edit, a filtered file or a link reads from the
/// object store. `None` when the blob cannot be had.
pub(super) fn indexed_bytes(repo: &Repository, workdir: &Path, path: &str, id: Oid) -> Option<Vec<u8>> {
    let on_disk = workdir.join(path);
    if fs::symlink_metadata(&on_disk).is_ok_and(|m| m.is_file()) {
        if let Ok(bytes) = fs::read(&on_disk) {
            if Oid::hash_object(ObjectType::Blob, &bytes).is_ok_and(|hash| hash == id) {
                return Some(bytes);
            }
        }
    }
    repo.find_blob(id).ok().map(|blob| blob.content().to_vec())
}

/// Whether an index entry is a file whose own text the commit writes. A link
/// holds a path and a submodule a commit id. Of a conflicted path only our
/// side counts, so it is recorded once.
fn records_text(entry: &git2::IndexEntry) -> bool {
    let stage = (entry.flags >> 12) & 0x3;
    matches!(entry.mode, 0o100644 | 0o100755) && matches!(stage, 0 | 2)
}

/// Capture the index as a save point on top of `prior`.
///
/// `touched` is what the commit writes; those files' nodes are kept for the
/// gates that judge the commit. A file that cannot be read or parsed is left
/// out, exactly as before, so a later capture tries it again.
pub fn capture<'r>(
    repo: &'r Repository,
    index: &Index,
    prior: Option<Prior<'r>>,
    touched: BTreeSet<String>,
    parse: Parse<'_>,
) -> Result<Captured<'r>, ReadError> {
    let workdir = repo.workdir().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    let budget = Budget::unlimited();

    let mut set = match &prior {
        Some(p) if !p.nothing_to_reuse() => PieceSet::on(repo, &p.pieces)?,
        _ => PieceSet::new(repo)?,
    };
    if prior.as_ref().is_some_and(|p| p.converted) {
        set.forget_base();
    }
    // The loose piece is rebuilt from scratch: files that live in it are
    // parsed every time, and nodes with no file are never captured again.
    set.clear_loose();
    let secret: BTreeSet<&str> = prior
        .as_ref()
        .map(|p| p.pieces.secret_files.iter().map(String::as_str).collect())
        .unwrap_or_default();

    let mut files: Vec<Recorded> = Vec::new();
    let mut fresh: Vec<Fresh> = Vec::new();
    // The commit's own files, parsed now, kept whole for the gates.
    let mut parsed_touched: HashMap<String, Vec<AstNode>> = HashMap::new();
    let (mut parsed_files, mut reused_files) = (0usize, 0usize);

    for entry in index.iter() {
        let path = String::from_utf8_lossy(&entry.path).into_owned();
        let Some(language) = (parse.language)(&path) else { continue };

        if !records_text(&entry) {
            continue;
        }
        // The content key: an unchanged file is never opened.
        let source = entry.id;

        let reuse = prior.as_ref().filter(|_| tree::tree_safe(&path)).filter(|p| p.source_of.get(&path) == Some(&source));
        if let Some(p) = reuse {
            reused_files += 1;
            let piece = p.piece_of.get(&path).copied();
            if let (Some(piece), true) = (piece, secret.contains(path.as_str())) {
                for node in p.point.piece_nodes::<AstNode>(&budget, piece)? {
                    if node.contains_secret {
                        (parse.on_secret)(&node);
                    }
                }
            }
            files.push(Recorded { path, state: State::Reused { piece, source } });
            continue;
        }

        let Some(bytes) = indexed_bytes(repo, &workdir, &path, source) else { continue };
        let Ok(text) = String::from_utf8(bytes) else { continue };
        let Some(nodes) = (parse.parse)(&text, &language, &path) else { continue };
        parsed_files += 1;
        for node in nodes.iter().filter(|n| n.contains_secret) {
            (parse.on_secret)(node);
        }
        set.put(&path, Some(source), &nodes)?;
        let old = prior.as_ref().and_then(|p| p.piece_of.get(&path).copied());
        if prior.is_some() {
            fresh.extend(nodes.iter().map(|n| Fresh {
                identifier: n.identifier.clone(),
                content_hash: n.content_hash.clone(),
            }));
        }
        if touched.contains(&path) {
            parsed_touched.insert(path.clone(), nodes);
        }
        files.push(Recorded { path, state: State::Parsed { old } });
    }

    let mut removed: Vec<(String, Oid)> = Vec::new();
    if let Some(p) = &prior {
        let recorded: HashSet<&str> = files.iter().map(|f| f.path.as_str()).collect();
        let gone: BTreeSet<&String> = p
            .piece_of
            .keys()
            .chain(p.source_of.keys())
            .filter(|path| !recorded.contains(path.as_str()))
            .collect();
        for path in gone {
            set.remove(path)?;
            if let Some(piece) = p.piece_of.get(path) {
                removed.push((path.clone(), *piece));
            }
        }
    }

    let mut commit_nodes: Vec<AstNode> = Vec::new();
    for file in files.iter().filter(|f| touched.contains(&f.path)) {
        match file.state {
            State::Parsed { .. } => {
                if let Some(nodes) = parsed_touched.remove(&file.path) {
                    commit_nodes.extend(nodes);
                }
            }
            State::Reused { piece: Some(piece), .. } => {
                if let Some(p) = &prior {
                    commit_nodes.extend(p.point.piece_nodes::<AstNode>(&budget, piece)?);
                }
            }
            State::Reused { piece: None, .. } => {}
        }
    }

    let pieces = set.finish()?;
    Ok(Captured {
        repo,
        workdir,
        prior,
        pieces,
        files,
        removed,
        fresh,
        commit_nodes,
        touched,
        parsed_files,
        reused_files,
    })
}

/// Paths a capture never records: build output, dependencies, caches and
/// Aura's own state.
pub fn skipped(path: &str) -> bool {
    [
        "node_modules/", ".next/", "target/", "dist/", "build/", ".cache/", "__pycache__/", ".aura/",
        ".git/", "vendor/", ".turbo/", ".vercel/", "coverage/", ".output/",
    ]
    .iter()
    .any(|dir| path.contains(dir))
}

/// Capture the index as the commit's save point, built on the newest one.
///
/// Every recorded file is parsed with `parser` unless its piece can be
/// reused. When the newest save point cannot be built on — it does not
/// open, or one of its pieces is missing from this clone — the capture
/// starts over from nothing, which parses every file and is always right;
/// the comparing gates then have nothing to compare with and stand down.
pub fn capture_head<'r>(
    repo: &'r Repository,
    index: &Index,
    touched: BTreeSet<String>,
    parser: &mut crate::parser::SemanticParser,
    mut on_secret: impl FnMut(&AstNode),
) -> Result<Captured<'r>, ReadError> {
    let language = |path: &str| {
        if skipped(path) {
            return None;
        }
        let ext = crate::detect_lang_ext(path);
        (!ext.is_empty()).then_some(ext)
    };
    let mut parse = |text: &str, ext: &str, path: &str| parser.parse_file_with_path(text, ext, path).ok();
    let prior = CheckpointStore::latest_save_point(repo).and_then(|point| Prior::open(repo, point).ok());
    let built_on = prior.is_some();
    let first = capture(
        repo,
        index,
        prior,
        touched.clone(),
        Parse { language: &language, parse: &mut parse, on_secret: &mut on_secret },
    );
    match first {
        Err(e) if built_on => {
            eprintln!("Aura: the previous save point could not be built on ({e}); capturing every file again.");
            capture(repo, index, None, touched, Parse { language: &language, parse: &mut parse, on_secret: &mut on_secret })
        }
        other => other,
    }
}

impl<'r> Captured<'r> {
    /// The previous save point's checkpoint id.
    pub fn previous_id(&self) -> Option<&str> {
        self.prior.as_ref().map(|p| p.id.as_str())
    }

    /// Nodes in the whole save point.
    pub fn node_count(&self) -> usize {
        self.pieces.node_count
    }

    /// Nodes of the files this commit writes, in index order.
    pub fn commit_nodes(&self) -> &[AstNode] {
        &self.commit_nodes
    }

    /// The new save point, for reading back nodes the capture did not keep.
    pub fn point(&self) -> SavePoint<'r> {
        SavePoint::of_pieces(self.repo, self.pieces.clone())
    }
}

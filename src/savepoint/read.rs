//! The one way a checkpoint note becomes nodes.
//!
//! A note is either a legacy whole-graph checkpoint or a save point manifest.
//! [`SavePoint`] reads both. For a manifest it reads only the pieces a caller
//! asks for — every piece, the pieces of some files, or the pieces that
//! changed — each one counted against a [`Budget`] before it is inflated.
//! A legacy note can only be read whole, as it always was, but it is streamed
//! — from the object store when it is loose, through git when it is packed —
//! so even a whole-graph note of hundreds of megabytes is never held in
//! memory at once.

use std::cell::{Cell, OnceCell};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::io::{BufReader, Read};
use std::path::Path;
use std::time::Instant;

use git2::{Blob, ObjectType, Oid, Repository};
use serde::de::DeserializeOwned;
use serde::Deserialize;

use super::blob_stream;
use super::format::{self, is_manifest, Manifest, Pieces, SaveMeta};
use super::tree::{self, Change};
use crate::checkpoint::CheckpointData;
use crate::checkpoint_stream::{
    header_from_reader, header_from_slice, nodes_from_reader, nodes_from_slice, CheckpointHeader, NodeFlow,
};
use crate::checkpoint_walk::WalkStop;
use crate::models::AstNode;

/// No manifest is anywhere near this size; a note over it is read as legacy
/// without being opened to check.
const MANIFEST_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// Why a read did not finish.
#[derive(Debug)]
pub enum ReadError {
    /// A note or piece that is not JSON this build reads.
    Json(serde_json::Error),
    Git(git2::Error),
    /// The manifest names pieces that are not in this repository's object
    /// store — a clone that fetched the note without its history.
    PiecesMissing(String),
    /// A read limit was reached.
    Budget(WalkStop),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReadError::Json(e) => write!(f, "not a checkpoint this build can read ({e})"),
            ReadError::Git(e) => write!(f, "the object store could not be read ({e})"),
            ReadError::PiecesMissing(what) => {
                write!(f, "the save point's pieces are not in this clone ({what}); fetch refs/notes/aura again")
            }
            ReadError::Budget(stop) => match stop {
                WalkStop::NoteTooLarge { bytes } => write!(
                    f,
                    "a {} piece is over the read limit",
                    crate::checkpoint_walk::human_bytes(*bytes)
                ),
                WalkStop::Deadline => write!(f, "the time limit was reached"),
                _ => write!(f, "the read limit was reached"),
            },
        }
    }
}

impl std::error::Error for ReadError {}

impl From<git2::Error> for ReadError {
    fn from(e: git2::Error) -> Self {
        ReadError::Git(e)
    }
}

impl From<serde_json::Error> for ReadError {
    fn from(e: serde_json::Error) -> Self {
        ReadError::Json(e)
    }
}

/// How much one read may cost.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// The largest single piece (or legacy note) that will be inflated.
    pub max_piece_bytes: u64,
    /// Inflated bytes across the read.
    pub max_bytes: u64,
    /// Checked before each piece.
    pub deadline: Option<Instant>,
    /// Leave an oversized piece out and carry on, rather than stopping. A
    /// legacy note cannot be split, so an oversized one always stops.
    pub skip_oversized: bool,
}

impl Limits {
    pub const NONE: Limits =
        Limits { max_piece_bytes: u64::MAX, max_bytes: u64::MAX, deadline: None, skip_oversized: false };
}

/// What a read has spent, against its [`Limits`].
#[derive(Debug)]
pub struct Budget {
    limits: Limits,
    read: Cell<u64>,
    skipped: Cell<usize>,
    stopped: Cell<Option<WalkStop>>,
    stream_whole: bool,
}

impl Budget {
    pub fn new(limits: Limits) -> Self {
        Budget { limits, read: Cell::new(0), skipped: Cell::new(0), stopped: Cell::new(None), stream_whole: false }
    }

    /// Let a legacy note over the per-piece limit be read when it can be
    /// streamed. The limit keeps a note's bytes from being held; streamed,
    /// they never are, and what the reader keeps of its nodes is the
    /// reader's own cost — the same it pays for a save point of that tree,
    /// whose pieces each fit. A note that cannot be streamed is still held
    /// to the limit.
    pub fn streaming_whole(self) -> Self {
        Budget { stream_whole: true, ..self }
    }

    pub fn unlimited() -> Self {
        Self::new(Limits::NONE)
    }

    /// Bytes inflated so far.
    pub fn read(&self) -> u64 {
        self.read.get()
    }

    /// Oversized pieces left out.
    pub fn skipped(&self) -> usize {
        self.skipped.get()
    }

    /// The limit that ended a read, if one did.
    pub fn stopped(&self) -> Option<WalkStop> {
        self.stopped.get()
    }

    fn stop(&self, why: WalkStop) -> ReadError {
        self.stopped.set(Some(why));
        ReadError::Budget(why)
    }

    /// May a piece of `size` bytes be read? `Ok(false)` means leave it out.
    pub(crate) fn admit(&self, size: u64, splittable: bool) -> Result<bool, ReadError> {
        self.admit_within(size, splittable, true)
    }

    /// [`Self::admit`] for a legacy note about to be streamed: under
    /// [`Self::streaming_whole`] the per-piece limit does not apply.
    fn admit_streamed(&self, size: u64) -> Result<(), ReadError> {
        self.admit_within(size, false, !self.stream_whole).map(|_| ())
    }

    fn admit_within(&self, size: u64, splittable: bool, piece_limit: bool) -> Result<bool, ReadError> {
        if let Some(why) = self.stopped.get() {
            return Err(ReadError::Budget(why));
        }
        if self.limits.deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(self.stop(WalkStop::Deadline));
        }
        if piece_limit && size > self.limits.max_piece_bytes {
            if splittable && self.limits.skip_oversized {
                self.skipped.set(self.skipped.get() + 1);
                return Ok(false);
            }
            return Err(self.stop(WalkStop::NoteTooLarge { bytes: size }));
        }
        if self.read.get().saturating_add(size) > self.limits.max_bytes {
            return Err(self.stop(WalkStop::TotalBytes));
        }
        self.read.set(self.read.get() + size);
        Ok(true)
    }
}

/// A node shape that knows which file it came from — what lets a reader that
/// wants only some files filter a legacy note, which has no per-file pieces.
pub trait NodePath {
    fn node_path(&self) -> Option<&str>;
}

impl NodePath for AstNode {
    fn node_path(&self) -> Option<&str> {
        self.file_path.as_deref()
    }
}

enum Form {
    /// A legacy note: the whole graph in one blob, streamed or inflated on
    /// each use.
    Whole,
    Pieces(Box<Manifest>),
}

/// One checkpoint note, opened.
pub struct SavePoint<'r> {
    repo: &'r Repository,
    blob: Oid,
    size: u64,
    form: Form,
    /// A legacy note's bytes, once they had to be inflated: a small note
    /// read by [`SavePoint::open`], or a packed one, which the object store
    /// cannot stream.
    whole: OnceCell<Blob<'r>>,
    /// A legacy note's header, once read.
    header: OnceCell<CheckpointHeader>,
}

/// A legacy note's bytes, as a reader gets them.
pub(super) enum WholeBytes<'a> {
    Slice(&'a [u8]),
    Stream(&'a mut dyn Read),
}

/// How much of a streamed note is read from the object store at a time.
const STREAM_BUFFER: usize = 256 * 1024;

/// A node read for nothing but its file.
#[derive(Deserialize)]
struct PathOnly {
    #[serde(default)]
    file_path: Option<String>,
}

#[derive(Deserialize)]
struct LegacyKeys {
    #[serde(default)]
    file_oids: HashMap<String, String>,
}

impl<'r> SavePoint<'r> {
    /// Open the note in blob `blob`. A manifest is read here (it is small); a
    /// legacy note is not inflated until its nodes or header are asked for.
    pub fn open(repo: &'r Repository, blob: Oid) -> Result<Self, ReadError> {
        let (size, kind) = repo.odb()?.read_header(blob)?;
        if kind != ObjectType::Blob {
            return Err(ReadError::Git(git2::Error::from_str("a checkpoint note is not a blob")));
        }
        let size = size as u64;
        let point = SavePoint { repo, blob, size, form: Form::Whole, whole: OnceCell::new(), header: OnceCell::new() };
        if size > MANIFEST_MAX_BYTES {
            return Ok(point);
        }
        let found = repo.find_blob(blob)?;
        if !is_manifest(found.content()) {
            let _ = point.whole.set(found);
            return Ok(point);
        }
        let manifest = Manifest::from_slice(found.content())?;
        Ok(SavePoint { form: Form::Pieces(Box::new(manifest)), ..point })
    }

    /// A save point that is not (yet) a note: one just captured, or a legacy
    /// note converted into pieces. Its blob id is zero.
    pub fn from_manifest(repo: &'r Repository, manifest: Manifest) -> Self {
        SavePoint {
            repo,
            blob: Oid::zero(),
            size: 0,
            form: Form::Pieces(Box::new(manifest)),
            whole: OnceCell::new(),
            header: OnceCell::new(),
        }
    }

    /// Pieces not yet recorded as a note — a capture reading back the graph
    /// it just built, before the checkpoint has its id and intent. Its header
    /// is blank apart from the node count.
    pub fn of_pieces(repo: &'r Repository, pieces: Pieces) -> Self {
        Self::from_manifest(repo, Manifest::new(SaveMeta::default(), pieces))
    }

    /// Every file that has nodes here, in path order. Free of node reads for
    /// a save point (only the loose piece, if any, is read for its paths);
    /// inflates a legacy note.
    pub fn files(&self, budget: &Budget) -> Result<Vec<String>, ReadError> {
        let mut out: Vec<String> = Vec::new();
        let Form::Pieces(m) = &self.form else {
            let mut seen: BTreeSet<String> = BTreeSet::new();
            self.nodes::<PathOnly>(budget, &mut |n| {
                if let Some(path) = n.file_path {
                    if seen.insert(path.clone()) {
                        out.push(path);
                    }
                }
                NodeFlow::More
            })?;
            return Ok(out);
        };
        let nodes = self.tree(&m.pieces.nodes)?;
        tree::each_entry::<ReadError>(self.repo, &nodes, &mut |path, _| {
            out.push(path.to_string());
            Ok(true)
        })?;
        let mut seen: BTreeSet<String> = out.iter().cloned().collect();
        self.loose(budget, &|_: &PathOnly| true, &mut |n| {
            if let Some(path) = n.file_path {
                if seen.insert(path.clone()) {
                    out.push(path);
                }
            }
            NodeFlow::More
        })?;
        Ok(out)
    }

    /// The note's blob id.
    pub fn blob(&self) -> Oid {
        self.blob
    }

    /// What reading the whole checkpoint would inflate: the note plus,
    /// for a manifest, every piece it names.
    pub fn full_bytes(&self) -> u64 {
        match &self.form {
            Form::Whole => self.size,
            Form::Pieces(m) => self.size.saturating_add(m.pieces.bytes),
        }
    }

    pub fn manifest(&self) -> Option<&Manifest> {
        match &self.form {
            Form::Pieces(m) => Some(m),
            Form::Whole => None,
        }
    }

    pub fn is_legacy(&self) -> bool {
        matches!(self.form, Form::Whole)
    }

    /// Hand a legacy note's bytes to `read`, counted against `budget`.
    ///
    /// The note is streamed a buffer at a time — a loose object from the
    /// object store, a packed one through git — so a whole-graph note of any
    /// size costs a few hundred kilobytes to read. Only when neither works is
    /// it inflated, once, and kept for later reads of this note.
    pub(super) fn read_whole<T>(
        &self,
        budget: &Budget,
        read: impl FnOnce(WholeBytes<'_>) -> serde_json::Result<T>,
    ) -> Result<T, ReadError> {
        if let Some(blob) = self.whole.get() {
            return Ok(read(WholeBytes::Slice(blob.content()))?);
        }
        if !budget.stream_whole {
            budget.admit(self.size, false)?;
        }
        let mut read = Some(read);
        let streamed = blob_stream::with_stream(self.repo, self.blob, self.size, |stream| {
            if budget.stream_whole {
                budget.admit_streamed(self.size)?;
            }
            let read = read.take().expect("a note is read once");
            let mut buffered = BufReader::with_capacity(STREAM_BUFFER, stream);
            Ok::<T, ReadError>(read(WholeBytes::Stream(&mut buffered))?)
        });
        if let Some(result) = streamed {
            return result;
        }
        if budget.stream_whole {
            budget.admit(self.size, false)?;
        }
        let blob = self.repo.find_blob(self.blob)?;
        let blob = self.whole.get_or_init(|| blob);
        let read = read.take().expect("a note is read once");
        Ok(read(WholeBytes::Slice(blob.content()))?)
    }

    /// Id, agent, intent, time and node count. Free for a manifest; reads a
    /// legacy note through, once.
    pub fn header(&self) -> Result<CheckpointHeader, ReadError> {
        match &self.form {
            Form::Pieces(m) => Ok(m.header()),
            Form::Whole => {
                if let Some(header) = self.header.get() {
                    return Ok(header.clone());
                }
                let header = self.read_whole(&Budget::unlimited(), |bytes| match bytes {
                    WholeBytes::Slice(b) => header_from_slice(b),
                    WholeBytes::Stream(r) => header_from_reader(r),
                })?;
                Ok(self.header.get_or_init(|| header).clone())
            }
        }
    }

    /// Every node, in the order a capture lists files.
    pub fn nodes<N: DeserializeOwned>(
        &self,
        budget: &Budget,
        sink: &mut dyn FnMut(N) -> NodeFlow,
    ) -> Result<CheckpointHeader, ReadError> {
        self.pass(budget, &|_| true, &|_: &N| true, sink)
    }

    /// The nodes of the files `keep` accepts. A piece it refuses is never
    /// read; a legacy note is read whole and filtered node by node.
    pub fn nodes_where<N: DeserializeOwned + NodePath>(
        &self,
        budget: &Budget,
        keep: &dyn Fn(&str) -> bool,
        sink: &mut dyn FnMut(N) -> NodeFlow,
    ) -> Result<CheckpointHeader, ReadError> {
        self.pass(budget, keep, &|n: &N| keep(n.node_path().unwrap_or("")), sink)
    }

    /// The nodes of exactly these files, each looked up by path. An empty
    /// path stands for the nodes that carry no file.
    pub fn nodes_in<N: DeserializeOwned + NodePath>(
        &self,
        budget: &Budget,
        paths: &[&str],
        sink: &mut dyn FnMut(N) -> NodeFlow,
    ) -> Result<CheckpointHeader, ReadError> {
        let wanted: BTreeSet<&str> = paths.iter().copied().collect();
        let Form::Pieces(m) = &self.form else {
            return self.nodes_where(budget, &|p| wanted.contains(p), sink);
        };
        let nodes = self.tree(&m.pieces.nodes)?;
        let mut loose_wanted = false;
        for path in &wanted {
            if !tree::tree_safe(path) {
                loose_wanted = true;
                continue;
            }
            let Ok(entry) = nodes.get_path(Path::new(path)) else { continue };
            if entry.kind() != Some(ObjectType::Blob) {
                continue;
            }
            if let Some(list) = self.piece::<N>(budget, entry.id())? {
                for node in list {
                    if sink(node) == NodeFlow::Done {
                        return Ok(m.header());
                    }
                }
            }
        }
        if loose_wanted {
            self.loose(budget, &|n: &N| wanted.contains(n.node_path().unwrap_or("")), sink)?;
        }
        Ok(m.header())
    }

    /// [`Self::nodes_where`] for a reader composing several save points
    /// newest first. A folder of the nodes tree whose id is in `walked` is
    /// passed over: a folder with the same id holds the same pieces under the
    /// same paths, so every one of its files was already offered to the
    /// reader by the newer save point that walked it. The ids of the folders
    /// this read walks into are added to `entered`, for the caller to fold
    /// into `walked` once it has kept what this save point gave it. A legacy
    /// note has no folders and is read as `nodes_where` reads it.
    pub fn nodes_where_unwalked<N: DeserializeOwned + NodePath>(
        &self,
        budget: &Budget,
        walked: &HashSet<Oid>,
        entered: &mut HashSet<Oid>,
        keep: &dyn Fn(&str) -> bool,
        sink: &mut dyn FnMut(N) -> NodeFlow,
    ) -> Result<CheckpointHeader, ReadError> {
        let keep_node = |n: &N| keep(n.node_path().unwrap_or(""));
        let Form::Pieces(m) = &self.form else {
            return self.pass(budget, keep, &keep_node, sink);
        };
        let nodes = self.tree(&m.pieces.nodes)?;
        let mut enter = |id: Oid| {
            if walked.contains(&id) {
                return false;
            }
            entered.insert(id);
            true
        };
        if !enter(nodes.id()) {
            self.loose(budget, &keep_node, sink)?;
            return Ok(m.header());
        }
        let finished = tree::each_entry_entering::<ReadError>(self.repo, &nodes, &mut enter, &mut |path, id| {
            if !keep(path) {
                return Ok(true);
            }
            let Some(list) = self.piece::<N>(budget, id)? else { return Ok(true) };
            for node in list {
                if sink(node) == NodeFlow::Done {
                    return Ok(false);
                }
            }
            Ok(true)
        })?;
        if finished {
            self.loose(budget, &keep_node, sink)?;
        }
        Ok(m.header())
    }

    fn pass<N: DeserializeOwned>(
        &self,
        budget: &Budget,
        keep_piece: &dyn Fn(&str) -> bool,
        keep_node: &dyn Fn(&N) -> bool,
        sink: &mut dyn FnMut(N) -> NodeFlow,
    ) -> Result<CheckpointHeader, ReadError> {
        let m = match &self.form {
            Form::Whole => {
                let mut keep = |n: N| if keep_node(&n) { sink(n) } else { NodeFlow::More };
                return self.read_whole(budget, |bytes| match bytes {
                    WholeBytes::Slice(b) => nodes_from_slice::<N>(b, &mut keep),
                    WholeBytes::Stream(r) => nodes_from_reader::<_, N>(r, &mut keep),
                });
            }
            Form::Pieces(m) => m,
        };
        let nodes = self.tree(&m.pieces.nodes)?;
        let finished = tree::each_entry::<ReadError>(self.repo, &nodes, &mut |path, id| {
            if !keep_piece(path) {
                return Ok(true);
            }
            let Some(list) = self.piece::<N>(budget, id)? else { return Ok(true) };
            for node in list {
                if sink(node) == NodeFlow::Done {
                    return Ok(false);
                }
            }
            Ok(true)
        })?;
        if finished {
            self.loose(budget, keep_node, sink)?;
        }
        Ok(m.header())
    }

    fn loose<N: DeserializeOwned>(
        &self,
        budget: &Budget,
        keep_node: &dyn Fn(&N) -> bool,
        sink: &mut dyn FnMut(N) -> NodeFlow,
    ) -> Result<(), ReadError> {
        let Some(m) = self.manifest() else { return Ok(()) };
        let Some(id) = m.pieces.loose.as_deref() else { return Ok(()) };
        let Some(list) = self.piece::<N>(budget, Oid::from_str(id)?)? else { return Ok(()) };
        for node in list {
            if keep_node(&node) && sink(node) == NodeFlow::Done {
                break;
            }
        }
        Ok(())
    }

    /// One piece's nodes, or `None` when the budget leaves it out.
    fn piece<N: DeserializeOwned>(&self, budget: &Budget, id: Oid) -> Result<Option<Vec<N>>, ReadError> {
        let size = match self.repo.odb()?.read_header(id) {
            Ok((size, _)) => size as u64,
            Err(e) if e.code() == git2::ErrorCode::NotFound => {
                return Err(ReadError::PiecesMissing(format!("piece {id}")));
            }
            Err(e) => return Err(e.into()),
        };
        if !budget.admit(size, true)? {
            return Ok(None);
        }
        let blob = self.repo.find_blob(id)?;
        Ok(Some(format::decode_piece::<N>(blob.content())?))
    }

    fn tree(&self, id: &str) -> Result<git2::Tree<'r>, ReadError> {
        let oid = Oid::from_str(id)?;
        match self.repo.find_tree(oid) {
            Ok(t) => Ok(t),
            Err(e) if e.code() == git2::ErrorCode::NotFound => Err(ReadError::PiecesMissing(format!("tree {id}"))),
            Err(e) => Err(e.into()),
        }
    }

    /// The files whose pieces differ from the save point this one was built
    /// from, with the old and new piece of each. `None` when that is not
    /// known: a legacy note, or a save point built from nothing.
    pub fn changes(&self) -> Result<Option<Vec<Change>>, ReadError> {
        let Some(m) = self.manifest() else { return Ok(None) };
        let Some(base) = m.pieces.base.as_deref() else { return Ok(None) };
        let Ok(old) = self.tree(base) else { return Ok(None) };
        let new = self.tree(&m.pieces.nodes)?;
        Ok(Some(tree::diff(self.repo, Some(&old), Some(&new))?))
    }

    /// The nodes of one piece, by id — an old piece from [`Self::changes`].
    pub fn piece_nodes<N: DeserializeOwned>(&self, budget: &Budget, id: Oid) -> Result<Vec<N>, ReadError> {
        Ok(self.piece::<N>(budget, id)?.unwrap_or_default())
    }

    /// The nodes saved for `path`, when `source` — the file's bytes as they
    /// are now — is exactly what those nodes were parsed from, by the parser
    /// this build runs. A reader that would otherwise parse the file gets the
    /// same nodes for the price of one hash and one small read.
    ///
    /// `None` means "parse it yourself": a legacy note, a file this save
    /// point has no source for, a file changed since, pieces made by another
    /// parser version, or a piece over the budget.
    pub fn nodes_if_unchanged<N: DeserializeOwned>(
        &self,
        budget: &Budget,
        path: &str,
        source: &[u8],
    ) -> Result<Option<Vec<N>>, ReadError> {
        let Form::Pieces(m) = &self.form else { return Ok(None) };
        if m.pieces.parser != crate::checkpoint::CheckpointStore::AST_CACHE_VERSION || !tree::tree_safe(path) {
            return Ok(None);
        }
        let sources = self.tree(&m.pieces.sources)?;
        let Some((recorded, false)) = tree::entry_at(&sources, path) else { return Ok(None) };
        if Oid::hash_object(ObjectType::Blob, source)? != recorded {
            return Ok(None);
        }
        let nodes = self.tree(&m.pieces.nodes)?;
        match tree::entry_at(&nodes, path) {
            Some((piece, false)) => self.piece::<N>(budget, piece),
            // Parsed, and it held no nodes.
            _ => Ok(Some(Vec::new())),
        }
    }

    /// The content key each file's nodes were parsed under, the same
    /// `v{parser}:{blob}` strings a legacy note stores as `file_oids`.
    pub fn content_keys(&self) -> Result<HashMap<String, String>, ReadError> {
        match &self.form {
            Form::Whole => Ok(self
                .read_whole(&Budget::unlimited(), |bytes| match bytes {
                    WholeBytes::Slice(b) => serde_json::from_slice::<LegacyKeys>(b),
                    WholeBytes::Stream(r) => serde_json::from_reader::<_, LegacyKeys>(r),
                })?
                .file_oids),
            Form::Pieces(m) => {
                let mut keys = HashMap::new();
                let sources = self.tree(&m.pieces.sources)?;
                let parser = m.pieces.parser;
                tree::each_entry::<ReadError>(self.repo, &sources, &mut |path, id| {
                    keys.insert(path.to_string(), format!("v{parser}:{id}"));
                    Ok(true)
                })?;
                Ok(keys)
            }
        }
    }

    /// The whole checkpoint, as a legacy note held it.
    pub fn load(&self, budget: &Budget) -> Result<CheckpointData, ReadError> {
        let m = match &self.form {
            Form::Whole => {
                return self.read_whole(budget, |bytes| match bytes {
                    WholeBytes::Slice(b) => serde_json::from_slice::<CheckpointData>(b),
                    WholeBytes::Stream(r) => serde_json::from_reader::<_, CheckpointData>(r),
                });
            }
            Form::Pieces(m) => m,
        };
        let mut ast_nodes = Vec::with_capacity(m.pieces.node_count);
        self.nodes::<AstNode>(budget, &mut |n| {
            ast_nodes.push(n);
            NodeFlow::More
        })?;
        let meta = m.meta();
        Ok(CheckpointData {
            id: meta.id,
            agent_id: meta.agent_id,
            intent: meta.intent,
            ast_nodes,
            timestamp: meta.timestamp,
            intent_vector: meta.intent_vector,
            intent_vector_model: meta.intent_vector_model,
            env_fingerprint: meta.env_fingerprint,
            file_oids: self.content_keys()?,
            scope: meta.scope,
        })
    }

    /// The pieces commit, for a caller that links it somewhere else too.
    pub fn pieces_commit(&self) -> Option<Oid> {
        self.manifest().and_then(|m| m.pieces_commit().ok())
    }

    /// The tree of the pieces commit — `{nodes, sources}` — if this is a
    /// save point.
    pub fn pieces_tree(&self) -> Option<Oid> {
        let commit = self.repo.find_commit(self.pieces_commit()?).ok()?;
        Some(commit.tree_id())
    }
}

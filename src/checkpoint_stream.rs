//! Reading and writing a checkpoint without holding it.
//!
//! A checkpoint is the whole semantic graph of the repository at one moment,
//! and on a large tree its JSON runs to well over a hundred megabytes. Every
//! path that used to touch one did it the same way — read the file into a
//! string, parse it into a [`CheckpointData`], pretty-print it back into
//! another string, hand that to libgit2, which copied it once more — so a
//! post-commit hook held four copies of the checkpoint at its peak.
//!
//! What lives here instead:
//!
//!   * [`write_note_blob_linked`] attaches a blob that is already in the
//!     object store as a note — the same tree and commit libgit2's
//!     `git_note_create` would write, without first copying the note's text
//!     into memory — and can link a save point's pieces into the notes
//!     history.
//!   * [`header_from_slice`] / [`nodes_from_slice`] (and their reader
//!     twins) read a note's header, or walk its AST nodes one at a time, so a
//!     reader keeps what it needs instead of the whole parsed checkpoint.
//!
//! [`CheckpointData`]: crate::checkpoint::CheckpointData

use std::collections::HashMap;
use std::fmt;
use std::io::Read;
use std::marker::PhantomData;

use git2::{Commit, ErrorCode, Oid, Repository, Signature, Tree};
use serde::de::{self, DeserializeOwned, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};


/// The commit message libgit2 writes on every note it adds. Kept identical so
/// a note this module writes is indistinguishable from one `repo.note` wrote.
pub const NOTES_ADD_MESSAGE: &str = "Notes added by 'git_note_create' from libgit2";

/// Everything about a checkpoint except its nodes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointHeader {
    pub id: String,
    pub agent_id: String,
    pub intent: String,
    /// As stored — read it through [`CheckpointHeader::written_at_ms`].
    pub timestamp: u64,
    pub node_count: usize,
}

impl CheckpointHeader {
    /// When the checkpoint was written, in milliseconds, with legacy
    /// seconds-valued notes converted — the same reading as
    /// [`crate::checkpoint::CheckpointData::written_at_ms`].
    pub fn written_at_ms(&self) -> u64 {
        crate::checkpoint::CheckpointData::millis_from(self.timestamp)
    }
}

/// What a node callback wants next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeFlow {
    /// Hand me the next node.
    More,
    /// I have what I need; the remaining nodes are still checked for syntax
    /// (the note must be valid JSON all the way to the end) but not built.
    Done,
}

type NodeSink<'s, N> = &'s mut dyn FnMut(N) -> NodeFlow;

/// The fields of `CheckpointData`, by their JSON names. Anything else is
/// skipped, exactly as the derived deserializer skips unknown fields.
#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum Field {
    Id,
    AgentId,
    Intent,
    AstNodes,
    Timestamp,
    IntentVector,
    IntentVectorModel,
    EnvFingerprint,
    FileOids,
    Scope,
    #[serde(other)]
    Other,
}

/// Deserializes a checkpoint object field by field. The optional fields are
/// read with their real types (so a note that the derived deserializer would
/// reject is rejected here too) and dropped; the node array is either counted
/// or handed to `sink` one node at a time.
struct CheckpointVisitor<'s, N> {
    sink: Option<NodeSink<'s, N>>,
}

impl<'de, 's, N: DeserializeOwned> Visitor<'de> for CheckpointVisitor<'s, N> {
    type Value = CheckpointHeader;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a checkpoint object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<CheckpointHeader, A::Error> {
        let mut sink = self.sink;
        let mut id: Option<String> = None;
        let mut agent_id: Option<String> = None;
        let mut intent: Option<String> = None;
        let mut timestamp: Option<u64> = None;
        let mut node_count: Option<usize> = None;
        let mut seen_optional = [false; 5];

        fn once<E: de::Error>(seen: &mut bool, name: &'static str) -> Result<(), E> {
            if std::mem::replace(seen, true) {
                Err(E::duplicate_field(name))
            } else {
                Ok(())
            }
        }

        while let Some(key) = map.next_key::<Field>()? {
            match key {
                Field::Id => {
                    if id.is_some() {
                        return Err(de::Error::duplicate_field("id"));
                    }
                    id = Some(map.next_value()?);
                }
                Field::AgentId => {
                    if agent_id.is_some() {
                        return Err(de::Error::duplicate_field("agent_id"));
                    }
                    agent_id = Some(map.next_value()?);
                }
                Field::Intent => {
                    if intent.is_some() {
                        return Err(de::Error::duplicate_field("intent"));
                    }
                    intent = Some(map.next_value()?);
                }
                Field::Timestamp => {
                    if timestamp.is_some() {
                        return Err(de::Error::duplicate_field("timestamp"));
                    }
                    timestamp = Some(map.next_value()?);
                }
                Field::AstNodes => {
                    if node_count.is_some() {
                        return Err(de::Error::duplicate_field("ast_nodes"));
                    }
                    // `ast_nodes` can only appear once (a second is an error
                    // above), so the sink moves into it.
                    node_count = Some(map.next_value_seed(NodesSeed::<N> {
                        sink: sink.take(),
                        _node: PhantomData,
                    })?);
                }
                Field::IntentVector => {
                    once::<A::Error>(&mut seen_optional[0], "intent_vector")?;
                    let _: Option<Vec<f32>> = map.next_value()?;
                }
                Field::IntentVectorModel => {
                    once::<A::Error>(&mut seen_optional[1], "intent_vector_model")?;
                    let _: Option<String> = map.next_value()?;
                }
                Field::EnvFingerprint => {
                    once::<A::Error>(&mut seen_optional[2], "env_fingerprint")?;
                    let _: Option<String> = map.next_value()?;
                }
                Field::FileOids => {
                    once::<A::Error>(&mut seen_optional[3], "file_oids")?;
                    let _: HashMap<String, String> = map.next_value()?;
                }
                Field::Scope => {
                    once::<A::Error>(&mut seen_optional[4], "scope")?;
                    let _: Option<serde_json::Value> = map.next_value()?;
                }
                Field::Other => {
                    let _: IgnoredAny = map.next_value()?;
                }
            }
        }

        Ok(CheckpointHeader {
            id: id.ok_or_else(|| de::Error::missing_field("id"))?,
            agent_id: agent_id.ok_or_else(|| de::Error::missing_field("agent_id"))?,
            intent: intent.ok_or_else(|| de::Error::missing_field("intent"))?,
            timestamp: timestamp.ok_or_else(|| de::Error::missing_field("timestamp"))?,
            node_count: node_count.ok_or_else(|| de::Error::missing_field("ast_nodes"))?,
        })
    }
}

/// The `ast_nodes` array: counted when nobody is listening, otherwise each
/// element is built as an `N` and handed over, then dropped.
struct NodesSeed<'s, N> {
    sink: Option<NodeSink<'s, N>>,
    _node: PhantomData<N>,
}

impl<'de, 's, N: DeserializeOwned> DeserializeSeed<'de> for NodesSeed<'s, N> {
    type Value = usize;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<usize, D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de, 's, N: DeserializeOwned> Visitor<'de> for NodesSeed<'s, N> {
    type Value = usize;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("an array of AST nodes")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<usize, A::Error> {
        let mut count = 0usize;
        match self.sink {
            None => {
                while seq.next_element::<IgnoredAny>()?.is_some() {
                    count += 1;
                }
            }
            Some(sink) => {
                let mut listening = true;
                loop {
                    if listening {
                        match seq.next_element::<N>()? {
                            Some(node) => {
                                if sink(node) == NodeFlow::Done {
                                    listening = false;
                                }
                            }
                            None => break,
                        }
                    } else if seq.next_element::<IgnoredAny>()?.is_none() {
                        break;
                    }
                    count += 1;
                }
            }
        }
        Ok(count)
    }
}

fn drive<'de, R, N>(
    mut de: serde_json::Deserializer<R>,
    sink: Option<NodeSink<'_, N>>,
) -> serde_json::Result<CheckpointHeader>
where
    R: serde_json::de::Read<'de>,
    N: DeserializeOwned,
{
    let header = (&mut de).deserialize_map(CheckpointVisitor { sink })?;
    de.end()?;
    Ok(header)
}

/// A note's header, without building any of its nodes.
pub fn header_from_slice(bytes: &[u8]) -> serde_json::Result<CheckpointHeader> {
    drive::<_, IgnoredAny>(serde_json::Deserializer::from_slice(bytes), None)
}

/// [`header_from_slice`] over a reader. Buffer it.
pub fn header_from_reader<R: Read>(reader: R) -> serde_json::Result<CheckpointHeader> {
    drive::<_, IgnoredAny>(serde_json::Deserializer::from_reader(reader), None)
}

/// Walk a note's nodes one at a time, as `N` — any shape that deserializes
/// from an AST node, so a reader that needs two fields builds two fields.
///
/// A note that turns out to be malformed part-way through returns an error
/// after some nodes have already been delivered; a caller that must not keep
/// half a checkpoint stages what it collects and commits it on `Ok`.
pub fn nodes_from_slice<N: DeserializeOwned>(
    bytes: &[u8],
    mut on_node: impl FnMut(N) -> NodeFlow,
) -> serde_json::Result<CheckpointHeader> {
    let sink: NodeSink<'_, N> = &mut on_node;
    drive(serde_json::Deserializer::from_slice(bytes), Some(sink))
}

/// [`nodes_from_slice`] over a reader. Buffer it.
pub fn nodes_from_reader<R: Read, N: DeserializeOwned>(
    reader: R,
    mut on_node: impl FnMut(N) -> NodeFlow,
) -> serde_json::Result<CheckpointHeader> {
    let sink: NodeSink<'_, N> = &mut on_node;
    drive(serde_json::Deserializer::from_reader(reader), Some(sink))
}

/// The `id` of a checkpoint file, read without building anything else.
///
/// Stops at the first top-level `"id"` it meets — the writer puts it first,
/// so for a file this CLI wrote that is the first few bytes — and otherwise
/// skips values without allocating them. Lenient on purpose: this answers
/// "which checkpoint is staged", not "is the staged file valid".
pub fn id_from_reader<R: Read>(reader: R) -> Option<String> {
    struct IdOnly<'a>(&'a mut Option<String>);

    /// Returned from the visitor once the id is in hand, so the parser stops
    /// instead of reading the other hundred megabytes.
    const FOUND: &str = "aura: checkpoint id found";

    impl<'de, 'a> Visitor<'de> for IdOnly<'a> {
        type Value = ();
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a checkpoint object")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            while let Some(key) = map.next_key::<String>()? {
                if key == "id" {
                    let id: Option<String> = map.next_value()?;
                    if let Some(id) = id {
                        *self.0 = Some(id);
                        return Err(de::Error::custom(FOUND));
                    }
                } else {
                    let _: IgnoredAny = map.next_value()?;
                }
            }
            Ok(())
        }
    }

    let mut found = None;
    let mut de = serde_json::Deserializer::from_reader(reader);
    let _ = (&mut de).deserialize_map(IdOnly(&mut found));
    found
}

/// The message of the empty commit a notes ref starts from when its first
/// write carries a link (see [`write_note_blob_linked`]).
pub const NOTES_START_MESSAGE: &str = "Notes ref started by Aura";

/// Attach `blob` as the note for `target` under `notes_ref`, overwriting any
/// note already there, and return the new notes commit. `link` — a save
/// point's pieces commit — becomes the notes commit's second parent.
///
/// This is `git_note_create(force = 1)` with the note's text already in the
/// object store: the same fanout search (descend into a two-hex-digit subtree
/// named after the next two characters of the target's id; otherwise insert
/// or replace the entry at this level), the same entry modes, the same commit
/// message, and, with no link, the same single parent. Writing the blob first
/// is what lets a caller stream it instead of passing libgit2 a string it
/// then copies.
///
/// The link is what keeps the pieces reachable: `git gc` keeps everything
/// the notes ref's history reaches, and a push or fetch of the ref carries
/// all of it. The first parent stays the previous notes commit, so every
/// reader that follows the write log along first parents (libgit2's, git's,
/// and every released Aura) sees the same log as before. When the ref does
/// not exist yet, an empty commit starts it first, so the first parent is
/// never the pieces commit.
pub fn write_note_blob_linked(
    repo: &Repository,
    notes_ref: &str,
    target: Oid,
    blob: Oid,
    sig: &Signature,
    link: Option<Oid>,
) -> Result<Oid, git2::Error> {
    let mut parent: Option<Commit> = match repo.find_reference(notes_ref) {
        Ok(r) => Some(r.peel_to_commit()?),
        Err(e) if e.code() == ErrorCode::NotFound => None,
        Err(e) => return Err(e),
    };
    if parent.is_none() && link.is_some() {
        let empty = repo.find_tree(repo.treebuilder(None)?.write()?)?;
        let start = repo.commit(None, sig, sig, NOTES_START_MESSAGE, &empty, &[])?;
        parent = Some(repo.find_commit(start)?);
    }
    let base = match &parent {
        Some(c) => Some(c.tree()?),
        None => None,
    };
    let sha = target.to_string();
    let tree_oid = insert_note(repo, base.as_ref(), &sha, 0, blob)?;
    let tree = repo.find_tree(tree_oid)?;
    let linked = match link {
        Some(id) => Some(repo.find_commit(id)?),
        None => None,
    };
    let parents: Vec<&Commit> = parent.iter().chain(linked.iter()).collect();
    repo.commit(Some(notes_ref), sig, sig, NOTES_ADD_MESSAGE, &tree, &parents)
}

const MODE_TREE: i32 = 0o040000;
const MODE_BLOB: i32 = 0o100644;

/// libgit2's `manipulate_note_in_tree_r` with the force-insert callbacks.
fn insert_note(
    repo: &Repository,
    tree: Option<&Tree>,
    sha: &str,
    fanout: usize,
    blob: Oid,
) -> Result<Oid, git2::Error> {
    let rest = &sha[fanout..];
    if let Some(tree) = tree {
        for entry in tree.iter() {
            let Some(name) = entry.name() else { continue };
            if !name.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            let is_dir = (entry.filemode() & 0o170000) == MODE_TREE;
            if is_dir && name.len() == 2 && rest.len() >= 2 && name == &rest[..2] {
                let subtree = repo.find_tree(entry.id())?;
                let new_subtree = insert_note(repo, Some(&subtree), sha, fanout + 2, blob)?;
                let mut tb = repo.treebuilder(Some(tree))?;
                tb.insert(name, new_subtree, MODE_TREE)?;
                return tb.write();
            }
            if name == rest {
                // An existing note for this target: replaced in place below.
                break;
            }
        }
    }
    let mut tb = repo.treebuilder(tree)?;
    tb.insert(rest, blob, MODE_BLOB)?;
    tb.write()
}

#[cfg(test)]
#[path = "checkpoint_stream_tests.rs"]
mod tests;

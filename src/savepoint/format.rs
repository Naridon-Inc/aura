//! What a save point looks like on disk: the manifest note and the pieces.

use serde::de::{DeserializeOwned, IgnoredAny};
use serde::ser::SerializeSeq;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::checkpoint::CheckpointData;
use crate::checkpoint_stream::CheckpointHeader;

/// The `format` value of a manifest note.
pub const SAVEPOINT_FORMAT: &str = "aura.savepoint/1";
/// The `format` value of a piece.
pub const PIECE_FORMAT: &str = "aura.piece/1";

/// Every manifest this build writes starts with exactly these bytes, because
/// `format` is the first field of [`Manifest`]. Checking the prefix tells a
/// manifest from a legacy whole-graph note without parsing either.
const MANIFEST_PREFIX: &[u8] = br#"{"format":"aura.savepoint/1""#;

/// True when a note's bytes are a manifest rather than a legacy note.
pub fn is_manifest(bytes: &[u8]) -> bool {
    bytes.starts_with(MANIFEST_PREFIX)
}

/// The descriptive half of a checkpoint: everything but its nodes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SaveMeta {
    pub id: String,
    pub agent_id: String,
    pub intent: String,
    pub timestamp: u64,
    pub intent_vector: Option<Vec<f32>>,
    pub intent_vector_model: Option<String>,
    pub env_fingerprint: Option<String>,
    pub scope: Option<serde_json::Value>,
}

impl SaveMeta {
    /// The descriptive half of a whole checkpoint.
    pub fn of(data: &CheckpointData) -> Self {
        SaveMeta {
            id: data.id.clone(),
            agent_id: data.agent_id.clone(),
            intent: data.intent.clone(),
            timestamp: data.timestamp,
            intent_vector: data.intent_vector.clone(),
            intent_vector_model: data.intent_vector_model.clone(),
            env_fingerprint: data.env_fingerprint.clone(),
            scope: data.scope.clone(),
        }
    }
}

/// Where a save point's nodes are, and how many there are.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pieces {
    /// The pieces commit: parentless, its tree is `{nodes, sources}` (and
    /// `loose` when there are nodes with no file). The notes commit that
    /// records this save point names it as its second parent.
    pub commit: String,
    /// Tree id of `nodes/`: path → piece blob. Also the save point's Merkle
    /// root — two save points with the same graph have the same id here.
    pub nodes: String,
    /// Tree id of `sources/`: path → source blob id, stored as a gitlink so
    /// git records the id without carrying or requiring the source bytes.
    pub sources: String,
    /// The parser version the pieces were made with. A capture reuses a
    /// piece only when this matches its own version.
    pub parser: u32,
    pub node_count: usize,
    /// Bytes of all pieces together: what reading every node would cost.
    pub bytes: u64,
    /// The `nodes` tree of the save point this one was built from, when it
    /// was built from one. `base..nodes` is exactly what this save point
    /// changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// Files with a node flagged as a possible secret. The commit-time secret
    /// check reads these pieces even when their files are unchanged, as it
    /// always checked every node. An empty name stands for nodes that carry
    /// no file (see `loose`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secret_files: Vec<String>,
    /// A piece of nodes that carry no file path. Only a legacy checkpoint
    /// written before nodes were stamped with their file has these.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loose: Option<String>,
}

/// Always serializes as `[]` and accepts any array.
///
/// The manifest carries an empty `ast_nodes` for older clients: every
/// released reader — serde's `CheckpointData` and the streaming header reader
/// alike — then reads a manifest as a checkpoint with the right id, intent,
/// agent and time, and no nodes. Without the field each of them would call
/// the note unreadable, and the write-log readers in released clients fall
/// back to parsing every note in the store when the newest one is unreadable.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct NoNodes;

impl Serialize for NoNodes {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_seq(Some(0))?.end()
    }
}

impl<'de> Deserialize<'de> for NoNodes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        IgnoredAny::deserialize(deserializer)?;
        Ok(NoNodes)
    }
}

/// The note a save point writes.
///
/// Field order is part of the format: `format` first, so [`is_manifest`] can
/// recognise one from its first bytes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: String,
    pub id: String,
    pub agent_id: String,
    pub intent: String,
    pub timestamp: u64,
    #[serde(default)]
    pub intent_vector: Option<Vec<f32>>,
    #[serde(default)]
    pub intent_vector_model: Option<String>,
    #[serde(default)]
    pub env_fingerprint: Option<String>,
    #[serde(default)]
    pub scope: Option<serde_json::Value>,
    /// Always empty; see [`NoNodes`].
    #[serde(default)]
    pub ast_nodes: NoNodes,
    pub pieces: Pieces,
}

impl Manifest {
    pub fn new(meta: SaveMeta, pieces: Pieces) -> Self {
        Manifest {
            format: SAVEPOINT_FORMAT.to_string(),
            id: meta.id,
            agent_id: meta.agent_id,
            intent: meta.intent,
            timestamp: meta.timestamp,
            intent_vector: meta.intent_vector,
            intent_vector_model: meta.intent_vector_model,
            env_fingerprint: meta.env_fingerprint,
            scope: meta.scope,
            ast_nodes: NoNodes,
            pieces,
        }
    }

    /// Parse a manifest note.
    pub fn from_slice(bytes: &[u8]) -> serde_json::Result<Self> {
        let manifest: Manifest = serde_json::from_slice(bytes)?;
        if manifest.format != SAVEPOINT_FORMAT {
            return Err(serde::de::Error::custom(format!(
                "save point format {:?} is not one this build reads",
                manifest.format
            )));
        }
        Ok(manifest)
    }

    pub fn to_vec(&self) -> serde_json::Result<Vec<u8>> {
        serde_json::to_vec(self)
    }

    /// The same header a legacy note's header reader returns, with the true
    /// node count.
    pub fn header(&self) -> CheckpointHeader {
        CheckpointHeader {
            id: self.id.clone(),
            agent_id: self.agent_id.clone(),
            intent: self.intent.clone(),
            timestamp: self.timestamp,
            node_count: self.pieces.node_count,
        }
    }

    pub fn meta(&self) -> SaveMeta {
        SaveMeta {
            id: self.id.clone(),
            agent_id: self.agent_id.clone(),
            intent: self.intent.clone(),
            timestamp: self.timestamp,
            intent_vector: self.intent_vector.clone(),
            intent_vector_model: self.intent_vector_model.clone(),
            env_fingerprint: self.env_fingerprint.clone(),
            scope: self.scope.clone(),
        }
    }

    /// The pieces commit's id.
    pub fn pieces_commit(&self) -> Result<git2::Oid, git2::Error> {
        git2::Oid::from_str(&self.pieces.commit)
    }
}

#[derive(Serialize)]
struct PieceOut<'a, T> {
    format: &'static str,
    nodes: &'a [T],
}

#[derive(Deserialize)]
struct PieceIn<N> {
    format: String,
    nodes: Vec<N>,
}

/// A piece's bytes. Deterministic: the same nodes always give the same bytes,
/// so the same blob id, so git stores them once. `T` is an [`crate::models::AstNode`] or a
/// reference to one; both serialize the same.
pub fn encode_piece<T: Serialize>(nodes: &[T]) -> serde_json::Result<Vec<u8>> {
    serde_json::to_vec(&PieceOut { format: PIECE_FORMAT, nodes })
}

/// A piece's nodes, as any node shape a reader wants (a reader that needs
/// only names deserializes only names).
pub fn decode_piece<N: DeserializeOwned>(bytes: &[u8]) -> serde_json::Result<Vec<N>> {
    let piece: PieceIn<N> = serde_json::from_slice(bytes)?;
    if piece.format != PIECE_FORMAT {
        return Err(serde::de::Error::custom(format!(
            "piece format {:?} is not one this build reads",
            piece.format
        )));
    }
    Ok(piece.nodes)
}

/// How many nodes a piece holds, without building them.
pub fn count_piece(bytes: &[u8]) -> serde_json::Result<usize> {
    decode_piece::<IgnoredAny>(bytes).map(|n| n.len())
}

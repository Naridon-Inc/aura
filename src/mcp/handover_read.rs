//! The checkpoints a handover describes, read for what each one changed.
//!
//! A handover lists, for each of the newest checkpoints, the symbols it
//! modified. A save point built on an earlier one records which files it
//! changed, so only those files' nodes are read, old and new. A legacy note
//! holds the whole graph and nothing else; it is read whole and diffed against
//! the next-older one, as it always was.

use crate::checkpoint_stream::NodeFlow;
use crate::checkpoint_walk::Note;
use crate::models::AstNode;
use crate::savepoint::ReadError;

/// What a handover knows of one checkpoint's nodes.
pub(super) enum HandoverNodes {
    /// The files a save point changed: their nodes before and after.
    Changed { old: Vec<AstNode>, new: Vec<AstNode> },
    /// Every node, to be diffed against the next-older checkpoint.
    Whole(Vec<AstNode>),
}

pub(super) struct HandoverCheckpoint {
    pub id: String,
    pub agent_id: String,
    pub intent: String,
    pub nodes: HandoverNodes,
}

impl HandoverCheckpoint {
    pub(super) fn read(note: &Note<'_, '_>) -> Result<Self, ReadError> {
        let (header, nodes) = match note.point.changes()? {
            Some(changes) => {
                let mut old = Vec::new();
                let mut new = Vec::new();
                for change in changes {
                    if let Some(piece) = change.old {
                        old.extend(note.point.piece_nodes::<AstNode>(note.budget, piece)?);
                    }
                    if let Some(piece) = change.new {
                        new.extend(note.point.piece_nodes::<AstNode>(note.budget, piece)?);
                    }
                }
                (note.header()?, HandoverNodes::Changed { old, new })
            }
            None => {
                let mut all = Vec::new();
                let header = note.nodes::<AstNode>(&mut |n| {
                    all.push(n);
                    NodeFlow::More
                })?;
                (header, HandoverNodes::Whole(all))
            }
        };
        Ok(HandoverCheckpoint { id: header.id, agent_id: header.agent_id, intent: header.intent, nodes })
    }
}

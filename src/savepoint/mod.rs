//! Save points that cost what changed.
//!
//! A checkpoint used to be one git note holding the whole repository's graph
//! as a single JSON blob — over a hundred megabytes per commit on a large
//! tree, written again in full on every commit and read in full by everything
//! that wanted one symbol. A save point is instead:
//!
//! - one **piece** per source file: a blob holding that file's nodes, stored
//!   once in git's object store and shared by every save point (and every
//!   worktree) whose file has the same nodes;
//! - two trees mirroring the source paths — `nodes/<path>` → piece and
//!   `sources/<path>` → the source blob id the piece was parsed from — built
//!   from the previous save point's trees, so a commit that changes three
//!   files writes three pieces and the handful of directory trees above them;
//! - a parentless **pieces commit** holding those two trees, linked as the
//!   second parent of the notes commit that records the save point, which is
//!   what keeps the pieces alive through `git gc` and carries them on every
//!   push of `refs/notes/aura`;
//! - a small **manifest** as the note itself.
//!
//! [`read::SavePoint`] is the one way a note becomes nodes. It reads both
//! this form and the legacy whole-graph notes, which stay readable forever.
//! The manifest also parses, in every released client, as a checkpoint with
//! no nodes — see [`format::Manifest`] for why that is the safe answer for an
//! older reader.

mod blob_stream;
pub mod build;
pub mod capture;
pub mod format;
pub mod gates;
pub mod legacy;
pub mod read;
pub mod search;
pub mod tree;

pub use format::{Manifest, SaveMeta};
pub use read::{Limits, ReadError, SavePoint};

#[cfg(test)]
mod tests;

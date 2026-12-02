//! A new workspace starts with the project's build already in it.
//!
//! A fresh `git worktree` holds the tracked source and nothing derived from
//! it, so the first `cargo build` there compiles every dependency again and the
//! first `bun test` finds no `node_modules`. The checkout the workspace was
//! made from usually has both, built, often tens of gigabytes of them.
//!
//! On a Mac the disk can copy a folder without copying what is in it: the new
//! folder shares the original's storage until either side writes, so a 16 GB
//! `target/` arrives in about half a second and costs a few MB. [`warm`] does
//! that for the project's ignored build and dependency folders, right after the
//! worktree is made and before its `[worktree] setup` runs, so setup finds the
//! packages already installed and the first build reuses what was compiled.
//!
//! ## What is copied
//!
//! Only folders git itself reports as ignored in the original (`git ls-files
//! --others --ignored --exclude-standard --directory`), whole, and only when
//! their name says what they are: `target`, `node_modules`, `dist`, `.turbo`,
//! and the `cache` inside `.next`. A folder with any tracked file in it is not
//! reported as a whole by git and is therefore never replaced by a copy.
//!
//! Never copied, whatever the ignore rules say:
//!
//! - `.aura/` — this machine's own state about that checkout; it must not
//!   travel into another one.
//! - `.git` — a worktree has its own.
//! - `.env*` — secrets. The repository's copy list and its setup script decide
//!   what a workspace gets; this module does not second-guess them.
//! - `.venv` — a virtualenv writes its own absolute path into every script it
//!   installs, so a copy would quietly keep running the original's Python and
//!   packages. It is not a separate copy, and so it is left to setup.
//!
//! ## What is never done
//!
//! There is no fallback to an ordinary copy. When the folder can't be shared
//! — another disk, a filesystem without it, a non-Mac — it is left out and the
//! workspace starts cold, the way every workspace did before. Copying the bytes
//! of a 16 GB `target/` would take minutes and could fill the disk.
//!
//! ## Separate copies, never one shared target
//!
//! Each workspace ends up with its own `target/`. The copy shares storage with
//! the original only until one of them writes; from then on they are two build
//! folders that happen to have started out identical. `CARGO_TARGET_DIR` is
//! never pointed at a folder two trees share: two checkouts building into one
//! target take turns on its lock and each evicts the other's artifacts, so
//! every build in either one recompiles what the other just built.
//!
//! ## Safety while copying
//!
//! - Each folder is copied into a hidden folder beside the new checkout and
//!   moved into place in one rename, so nothing ever sees half of it. The
//!   rename never replaces anything: when a build or setup in the new checkout
//!   got there first, even with a folder it has only just created, the copy is
//!   deleted and the build keeps its own. A copy that fails part-way is deleted.
//! - The copying can start before git has finished writing the new checkout
//!   ([`stage`], then [`Staged::land`] once the checkout is there), so making
//!   a workspace waits for the longer of the two, not both.
//! - A cargo build running in the original right now would be caught half
//!   written, so a target folder whose build lock is held is left out. The lock
//!   is held for the moment of the copy, so no build starts mid-copy either.
//! - A link pointing into the original checkout by absolute path is pointed at
//!   the same place in the new one; otherwise the copy would read the
//!   original's files through it.

mod place;
mod stage;
#[cfg(test)]
mod stage_tests;
#[cfg(test)]
mod tests;
pub mod trash;

pub use stage::{stage, with_checkout, Staged};

use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Folder names that are build or dependency output wherever they appear.
const BUILD_DIRS: &[&str] = &["target", "node_modules", "dist", ".turbo"];

/// Next.js keeps its build cache inside `.next`; only that part is worth
/// carrying. The rest is the last build's output for the original's branch.
const NEXT_DIR: &str = ".next";
const NEXT_CACHE: &str = "cache";

/// Why a folder was left out. Every reason leaves the workspace exactly as git
/// made it for that folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Skip {
    /// Nothing (or an empty folder) at that place in the original.
    Missing,
    /// The folder that would hold it isn't part of the new copy.
    NoPlace,
    /// The new copy already has something there; it is kept.
    AlreadyThere,
    /// The original and the new copy are on different disks.
    OtherDisk,
    /// This disk or this system can't share a folder's storage.
    NoSharing,
    /// A build is running in the original right now.
    Busy,
    /// The copy failed; whatever it had made was removed.
    Failed(String),
}

impl Skip {
    /// Plain words, for a log line.
    pub fn describe(&self) -> String {
        match self {
            Skip::Missing => "the original has nothing there".into(),
            Skip::NoPlace => "the new copy has no folder to put it in".into(),
            Skip::AlreadyThere => "the new copy already has one".into(),
            Skip::OtherDisk => "the new copy is on a different disk".into(),
            Skip::NoSharing => "this disk can't share a folder without copying it".into(),
            Skip::Busy => "the original is building right now".into(),
            Skip::Failed(e) => format!("copying it failed ({e})"),
        }
    }
}

/// A folder that arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Copied {
    /// Where, relative to both checkouts.
    pub rel: PathBuf,
    pub took: Duration,
    /// Links inside it that pointed into the original and now point into the
    /// new copy.
    pub repointed: usize,
}

/// A folder that was considered and left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Left {
    pub rel: PathBuf,
    pub why: Skip,
}

/// What [`warm`] did to one new copy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WarmReport {
    pub copied: Vec<Copied>,
    pub left: Vec<Left>,
    /// The whole thing, listing included.
    pub took: Duration,
}

impl WarmReport {
    /// The one line a person sees, or `None` when nothing was copied (the
    /// workspace starts the way it always did, and there is nothing to say).
    pub fn ready_line(&self) -> Option<String> {
        if self.copied.is_empty() {
            return None;
        }
        Some(format!("Ready to build: copied your existing build in {}", plain_time(self.took)))
    }

    /// The one line to show for this copy, whichever way it went: the ready
    /// line, or — when nothing could be shared for a reason worth knowing —
    /// why the first build here starts from scratch. `None` when there was
    /// simply nothing to copy.
    pub fn line(&self) -> Option<String> {
        self.ready_line().or_else(|| {
            self.notable().next().map(|l| match l.why {
                Skip::Busy => "Starting from scratch: the original is building right now".to_string(),
                Skip::OtherDisk => "Starting from scratch: this copy is on a different disk from the original".to_string(),
                _ => "Starting from scratch: the existing build couldn't be copied".to_string(),
            })
        })
    }

    /// Fold another tree's report (a nested repository's copy) into this one.
    pub fn absorb(&mut self, prefix: &Path, other: WarmReport) {
        self.copied.extend(other.copied.into_iter().map(|c| Copied { rel: prefix.join(&c.rel), ..c }));
        self.left.extend(other.left.into_iter().map(|l| Left { rel: prefix.join(&l.rel), ..l }));
        self.took += other.took;
    }

    /// Everything that was left out for a reason worth a log line — a failure
    /// or a busy original, not the ordinary "nothing to copy here".
    pub fn notable(&self) -> impl Iterator<Item = &Left> {
        self.left.iter().filter(|l| matches!(l.why, Skip::Failed(_) | Skip::Busy | Skip::OtherDisk))
    }
}

/// "under a second", or whole seconds.
fn plain_time(d: Duration) -> String {
    let secs = d.as_secs_f64();
    if secs < 1.0 {
        "under a second".into()
    } else {
        format!("{} s", secs.round() as u64)
    }
}

/// Give the new checkout `dest` the build and dependency folders the checkout
/// `source` already has. Never fails: each folder either arrives whole or is
/// left out with its reason, and a left-out folder is simply built later.
///
/// Blocking; about half a second per large folder on an SSD. Callers that
/// can't wait run it on a thread and say when it is done.
pub fn warm(source: &Path, dest: &Path) -> WarmReport {
    warm_with(source, dest, &place::clone_tree)
}

/// A function that makes `dst` a copy of the folder `src`. The real one shares
/// storage; tests hand in ones that fail on purpose.
pub(crate) type CloneFn<'a> = dyn Fn(&Path, &Path) -> std::io::Result<()> + 'a;

pub(crate) fn warm_with(source: &Path, dest: &Path, clone: &CloneFn<'_>) -> WarmReport {
    stage::stage_with(source, dest, clone, true).land()
}

fn same_place(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// `git ls-files` over the original: every ignored path, a wholly ignored
/// folder collapsed to `dir/`. NUL-separated so no name is ever quoted.
fn ignored_folders(source: &Path) -> Option<Vec<u8>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(source)
        .args(["ls-files", "-z", "--others", "--ignored", "--exclude-standard", "--directory"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status.success().then_some(out.stdout)
}

/// PURE: from git's listing, the folders worth copying, relative to the
/// checkout root.
pub fn select(listing: &[u8]) -> Vec<PathBuf> {
    listing
        .split(|b| *b == 0)
        .filter_map(|raw| {
            let entry = std::str::from_utf8(raw).ok()?;
            // Only whole folders: git writes them with a trailing slash.
            let dir = entry.strip_suffix('/')?;
            let rel = Path::new(dir);
            if rel.components().any(forbidden) {
                return None;
            }
            let name = rel.file_name()?.to_str()?;
            if BUILD_DIRS.contains(&name) {
                Some(rel.to_path_buf())
            } else if name == NEXT_DIR {
                Some(rel.join(NEXT_CACHE))
            } else {
                None
            }
        })
        .collect()
}

/// A path part that rules the whole path out: machine state, git's own
/// folder, secrets, or anything that could step outside the checkout.
fn forbidden(c: Component<'_>) -> bool {
    match c {
        Component::Normal(s) => {
            let s = s.to_string_lossy();
            s == ".git" || s == ".aura" || s.starts_with(".env")
        }
        Component::CurDir => false,
        Component::ParentDir | Component::RootDir | Component::Prefix(_) => true,
    }
}

fn has_entries(p: &Path) -> bool {
    std::fs::read_dir(p).map(|mut r| r.next().is_some()).unwrap_or(false)
}

//! Copies made before the new checkout is ready, put in place once it is.
//!
//! Sharing a build folder takes as long as the folder has entries (about a
//! second and a half for this repository's 13 GB `aura-cli/target`), and
//! `git worktree add` takes about as long to write the source out. Neither
//! needs the other. The copies are made in a hidden folder beside the new
//! checkout while git writes it, and each is moved into place with one rename
//! once git is done, so a new workspace waits for the longer of the two
//! instead of both.
//!
//! Nothing is ever put over anything: a copy whose place is taken by the time
//! it lands, even by an empty folder, is deleted and the checkout keeps what
//! is there.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::place::{self, Roots};
use super::{trash, CloneFn, Copied, Left, Skip, WarmReport, NEXT_CACHE, NEXT_DIR};

/// A copy made and waiting for its place.
struct Waiting {
    rel: PathBuf,
    took: Duration,
    repointed: usize,
}

/// The build folders copied for a checkout that may not exist yet.
/// [`Staged::land`] puts them in place; dropped without landing, the copies
/// are deleted.
#[must_use = "copies that are never landed are deleted"]
pub struct Staged {
    dest: PathBuf,
    /// The hidden folder beside `dest` the copies wait in.
    room: Option<PathBuf>,
    waiting: Vec<Waiting>,
    left: Vec<Left>,
    started: Instant,
}

/// Copy `source`'s build and package folders for the checkout being made at
/// `dest`, which need not exist yet (its parent folder must). Blocking.
/// Nothing at `dest` is touched until [`Staged::land`], so this can run on a
/// thread while git creates `dest`.
pub fn stage(source: &Path, dest: &Path) -> Staged {
    stage_with(source, dest, &place::clone_tree, false)
}

/// Make a checkout at `dest` with `checkout` (typically `git worktree add`)
/// while `source`'s build folders are copied for it, and put the copies in
/// place once `checkout` has succeeded, before this returns: nothing can
/// build in the new checkout before its copies are there, and the caller
/// waits for the longer of the two instead of both. When `checkout` fails the
/// copies are deleted. Leftovers of an earlier copy or deletion beside `dest`
/// are cleared first ([`trash::sweep`]).
pub fn with_checkout<T, E>(
    source: &Path,
    dest: &Path,
    checkout: impl FnOnce() -> Result<T, E>,
) -> Result<(T, WarmReport), E> {
    if let Some(parent) = dest.parent() {
        trash::sweep(parent);
    }
    let (made, staged) = std::thread::scope(|s| {
        let staging = s.spawn(|| stage(source, dest));
        let made = checkout();
        // A copy that panicked is one fewer copy, never a failed checkout.
        (made, staging.join().ok())
    });
    let made = made?;
    Ok((made, staged.map(Staged::land).unwrap_or_default()))
}

/// `dest_ready`: the checkout at `dest` is complete, so a folder that has no
/// place in it is known before anything is copied, not after.
pub(crate) fn stage_with(source: &Path, dest: &Path, clone: &CloneFn<'_>, dest_ready: bool) -> Staged {
    let mut staged = Staged {
        dest: dest.to_path_buf(),
        room: None,
        waiting: Vec::new(),
        left: Vec::new(),
        started: Instant::now(),
    };
    if !place::SUPPORTED || super::same_place(source, dest) {
        return staged;
    }
    let Some(listing) = super::ignored_folders(source) else {
        return staged;
    };
    let folders = super::select(&listing);
    if folders.is_empty() {
        return staged;
    }
    let Some(room) = place::room_beside(dest) else {
        return staged;
    };
    if let Err(e) = fs::create_dir(&room) {
        let why = if dest.parent().is_some_and(Path::is_dir) { Skip::Failed(e.to_string()) } else { Skip::NoPlace };
        staged.left = folders.into_iter().map(|rel| Left { rel, why: why.clone() }).collect();
        return staged;
    }
    let roots = Roots::new(source, dest);
    for rel in folders {
        let t = Instant::now();
        match stage_one(source, dest, &room, &rel, &roots, clone, dest_ready) {
            Ok(repointed) => staged.waiting.push(Waiting { rel, took: t.elapsed(), repointed }),
            Err(why) => staged.left.push(Left { rel, why }),
        }
    }
    staged.room = Some(room);
    staged
}

fn stage_one(
    source: &Path,
    dest: &Path,
    room: &Path,
    rel: &Path,
    roots: &Roots,
    clone: &CloneFn<'_>,
    dest_ready: bool,
) -> Result<usize, Skip> {
    let src = source.join(rel);
    match fs::symlink_metadata(&src) {
        Ok(m) if m.is_dir() && super::has_entries(&src) => {}
        _ => return Err(Skip::Missing),
    }
    // A checkout that is already complete says at once whether the copy has a
    // place in it; one git is still writing is asked when the copy lands.
    if dest_ready {
        has_place(dest, rel)?;
    }
    let from = place::volume_of(&src).map_err(failed)?;
    let to = place::volume_of(room).map_err(failed)?;
    place::same_disk(from, to)?;
    let staged = room.join(rel);
    if let Some(parent) = staged.parent() {
        fs::create_dir_all(parent).map_err(failed)?;
    }
    // Held until the copy is made: no build in the original starts while its
    // folder is being copied.
    let _locks = place::hold_build_locks(&src)?;
    place::clone_into(&src, &staged, roots, clone)
}

fn failed(e: io::Error) -> Skip {
    Skip::Failed(e.to_string())
}

/// Whether the copy `rel` can go into `dest`: nothing is at its place, and
/// the folder that holds it is there (or, for `.next/cache`, can be made).
fn has_place(dest: &Path, rel: &Path) -> Result<(), Skip> {
    let dst = dest.join(rel);
    if fs::symlink_metadata(&dst).is_ok() {
        return Err(Skip::AlreadyThere);
    }
    let parent = dst.parent().ok_or(Skip::NoPlace)?;
    if parent.is_dir() || (is_next_cache(rel) && parent.parent().is_some_and(Path::is_dir)) {
        Ok(())
    } else {
        Err(Skip::NoPlace)
    }
}

fn is_next_cache(rel: &Path) -> bool {
    rel.file_name().is_some_and(|n| n == NEXT_CACHE)
        && rel.parent().and_then(Path::file_name).is_some_and(|n| n == NEXT_DIR)
}

impl Staged {
    /// Put each waiting copy in place, in one rename that never replaces
    /// anything, and say what happened. A copy that found no place is deleted
    /// out of the caller's way.
    pub fn land(mut self) -> WarmReport {
        let mut report = WarmReport { left: std::mem::take(&mut self.left), ..WarmReport::default() };
        let mut stranded = false;
        if let Some(room) = self.room.take() {
            for w in std::mem::take(&mut self.waiting) {
                match land_one(&self.dest, &room, &w.rel) {
                    Ok(()) => report.copied.push(Copied { rel: w.rel, took: w.took, repointed: w.repointed }),
                    Err(why) => {
                        stranded = true;
                        report.left.push(Left { rel: w.rel, why });
                    }
                }
            }
            clear_room(&room, stranded);
        }
        report.took = self.started.elapsed();
        report
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if let Some(room) = self.room.take() {
            clear_room(&room, !self.waiting.is_empty());
        }
    }
}

fn land_one(dest: &Path, room: &Path, rel: &Path) -> Result<(), Skip> {
    has_place(dest, rel)?;
    let dst = dest.join(rel);
    let parent = dst.parent().ok_or(Skip::NoPlace)?;
    // `.next` is ignored as a whole, so the new copy never has one; it is made
    // to hold the cache, and taken away again if the cache doesn't arrive.
    let made_parent = if parent.is_dir() {
        false
    } else {
        match fs::create_dir(parent) {
            Ok(()) => true,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
            Err(e) => return Err(failed(e)),
        }
    };
    let outcome = place::put(&room.join(rel), &dst);
    if outcome.is_err() && made_parent {
        let _ = fs::remove_dir(parent);
    }
    outcome
}

/// Once landing is over the room holds only empty folders, removed here, or
/// a copy that found no place; that one can take seconds to delete, so the
/// room goes to the trash instead.
fn clear_room(room: &Path, stranded: bool) {
    if stranded {
        trash::delete_later(room);
    } else {
        let _ = fs::remove_dir_all(room);
    }
}

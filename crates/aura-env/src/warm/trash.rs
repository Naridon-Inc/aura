//! Getting a big folder out of the way at once, and deleting it afterwards.
//!
//! A workspace whose build was shared in has every file of that build to
//! delete when it goes: dropping one here took 7.7 s against 3.9 s for one
//! made cold. Moving a folder is one rename however much is in it. So a
//! folder on its way out is moved to a hidden name beside where it was (the
//! same disk, so the move is a rename) and deleted by a process of its own,
//! which outlives this one.
//!
//! Set aside is not yet deleted: until the caller says so ([`SetAside::delete_later`],
//! once git agreed to the removal) the folder waits under a name no sweep
//! touches. A process that dies in between leaves the files there, whole.
//!
//! A deletion that never finished (the machine slept, the process was killed)
//! leaves its folder under that hidden name. [`sweep`] finds them by name and
//! deletes them, the next time a workspace is made or dropped beside them.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::place::ROOM_MARK;

/// The marker in the name of a folder that is to be deleted.
pub(crate) const TRASH_MARK: &str = ".aura-trash-";

/// What a set-aside folder is named until someone decides: never swept.
const ASIDE_MARK: &str = ".aura-aside-";

/// What a set-aside folder that could not be put back is renamed to, so no
/// sweep ever deletes it.
const KEPT_MARK: &str = ".aura-kept-";

/// A folder emptied out by [`empty_out`]: what it held waits beside it,
/// out of any sweep's reach, until it is deleted or put back.
#[must_use = "a folder set aside is either deleted or put back"]
pub struct SetAside {
    dir: PathBuf,
    held: PathBuf,
    /// `<pid>-<nanos>`, shared by every name this folder may be given.
    stamp: String,
    kept: Vec<OsString>,
}

/// The hidden name beside `dir` carrying `mark` and `stamp`.
fn beside(dir: &Path, mark: &str, stamp: &str) -> io::Result<PathBuf> {
    let name = dir
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "a folder with no name"))?
        .to_string_lossy();
    Ok(dir.with_file_name(format!(".{name}{mark}{stamp}")))
}

/// Move everything in `dir` out of it except the entries named in `keep`
/// (`.git`, for a linked worktree, so git can still recognise and unregister
/// it). A few renames, whatever `dir` holds. On failure `dir` is as it was.
pub fn empty_out(dir: &Path, keep: &[&str]) -> io::Result<SetAside> {
    // A link would be moved instead of what it points at, and deleting the
    // moved link later would leave that folder behind, emptied of `keep`.
    if !fs::symlink_metadata(dir)?.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a folder (a link, or a file)"));
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let stamp = format!("{}-{nanos}", std::process::id());
    let held = beside(dir, ASIDE_MARK, &stamp)?;
    fs::rename(dir, &held)?;
    if let Err(e) = fs::create_dir(dir) {
        let _ = fs::rename(&held, dir);
        return Err(e);
    }
    let mut aside = SetAside { dir: dir.to_path_buf(), held, stamp, kept: Vec::new() };
    for name in keep {
        let from = aside.held.join(name);
        if fs::symlink_metadata(&from).is_err() {
            continue;
        }
        if let Err(e) = fs::rename(&from, aside.dir.join(name)) {
            let _ = aside.put_back();
            return Err(e);
        }
        aside.kept.push(OsString::from(name));
    }
    Ok(aside)
}

impl SetAside {
    /// Where the contents are now.
    pub fn held(&self) -> &Path {
        &self.held
    }

    /// Undo [`empty_out`]: `dir` holds everything it held before. Fails only
    /// when something else was put in `dir` meanwhile; the contents are then
    /// renamed to say they were kept, and the error says where.
    pub fn put_back(self) -> io::Result<()> {
        for name in &self.kept {
            let _ = fs::rename(self.dir.join(name), self.held.join(name));
        }
        let back = match fs::symlink_metadata(&self.dir) {
            Ok(_) => fs::remove_dir(&self.dir).and_then(|()| fs::rename(&self.held, &self.dir)),
            Err(_) => fs::rename(&self.held, &self.dir),
        };
        back.map_err(|e| {
            let at = self.renamed(KEPT_MARK).unwrap_or_else(|| self.held.clone());
            io::Error::new(e.kind(), format!("{e}; its files are in {}", at.display()))
        })
    }

    /// The caller is done with the contents: only now do they get a name a
    /// sweep may delete, and are deleted on a process of their own. If they
    /// can't be renamed they are left where they are.
    pub fn delete_later(self) {
        if let Some(doomed) = self.renamed(TRASH_MARK) {
            delete_later(&doomed);
        }
    }

    fn renamed(&self, mark: &str) -> Option<PathBuf> {
        let to = beside(&self.dir, mark, &self.stamp).ok()?;
        fs::rename(&self.held, &to).ok().map(|()| to)
    }
}

/// Whether `name` is one this module or a warm copy made: only those are
/// ever deleted from here.
fn ours(name: &str) -> bool {
    name.starts_with('.') && (name.contains(TRASH_MARK) || name.contains(ROOM_MARK))
}

/// Delete `path` without waiting, on a process that outlives this one. Does
/// nothing for a folder whose name does not mark it as set aside by Aura.
pub fn delete_later(path: &Path) {
    if !path.file_name().map(|n| ours(&n.to_string_lossy())).unwrap_or(false) {
        return;
    }
    spawn_delete(path);
}

#[cfg(unix)]
fn spawn_delete(path: &Path) {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    // Its own process group: a Ctrl-C at the terminal or the terminal closing
    // ends the command that set the folder aside, not the deletion.
    let child = Command::new("/bin/rm")
        .arg("-rf")
        .arg("--")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn();
    if let Ok(mut child) = child {
        // Reaped here while this process lives; after that, by the system.
        let _ = std::thread::Builder::new().name("aura-trash".into()).spawn(move || child.wait());
    }
}

#[cfg(not(unix))]
fn spawn_delete(path: &Path) {
    let path = path.to_path_buf();
    let _ = std::thread::Builder::new().name("aura-trash".into()).spawn(move || fs::remove_dir_all(path));
}

/// Start deleting every folder in `parent` that a deletion or a warm copy left
/// behind. One whose maker is still running is left to it: that process may
/// yet put it back or land it. Returns how many were found.
pub fn sweep(parent: &Path) -> usize {
    let Ok(entries) = fs::read_dir(parent) else {
        return 0;
    };
    let mut found = 0;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !ours(&name) || maker_pid(&name).map_or(true, alive) {
            continue;
        }
        delete_later(&entry.path());
        found += 1;
    }
    found
}

/// PURE: the process id in a name this module or a warm copy made
/// (`.<name><mark><pid>-<nanos>`).
fn maker_pid(name: &str) -> Option<i32> {
    let (at, mark) = [TRASH_MARK, ROOM_MARK].iter().filter_map(|m| name.rfind(m).map(|at| (at, *m))).max()?;
    name[at + mark.len()..].split('-').next()?.parse().ok()
}

#[cfg(target_os = "macos")]
fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 sends nothing; it only asks whether `pid` exists.
    unsafe { libc::kill(pid, 0) == 0 || *libc::__error() == libc::EPERM }
}

#[cfg(target_os = "linux")]
fn alive(pid: i32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

/// Where there is no cheap way to ask, everything is kept: a folder left
/// behind costs disk, deleting one still in use would cost work.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn alive(_pid: i32) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_says_who_made_it() {
        assert_eq!(maker_pid(".ws.aura-warm-4242-123"), Some(4242));
        assert_eq!(maker_pid(".ws.aura-trash-77-5"), Some(77));
        assert_eq!(maker_pid(".a.aura-trash-b.aura-warm-7-1"), Some(7), "the last mark counts");
        assert_eq!(maker_pid(".ws.aura-warm-x-1"), None);
        assert!(ours(".ws.aura-trash-1-2") && ours(".ws.aura-warm-1-2"));
        assert!(!ours("ws.aura-trash-1-2"), "only hidden names");
        assert!(!ours(".ws.aura-aside-1-2") && !ours(".ws.aura-kept-1-2"), "undecided or kept is never deleted");
        assert!(!ours(".git") && !ours("target") && !ours(".ws.aura-delete-ab12"));
    }
}

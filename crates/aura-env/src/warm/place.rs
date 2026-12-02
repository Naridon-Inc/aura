//! The disk side of a warm copy: which disk a folder is on, the build lock,
//! the one call that shares a folder's storage, and putting the result in
//! place whole or not at all, and never over anything.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::{CloneFn, Skip};

/// Whether this system can share a folder's storage at all. Elsewhere every
/// workspace starts cold, exactly as before.
pub(crate) const SUPPORTED: bool = cfg!(target_os = "macos");

/// The disk a path lives on, as far as sharing storage goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Volume {
    /// `st_dev`: two paths can share storage only on the same one.
    pub(crate) dev: u64,
    /// The filesystem can clone (APFS).
    pub(crate) shares: bool,
}

/// PURE: whether a folder on `from` can be shared into a place on `to`.
pub(crate) fn same_disk(from: Volume, to: Volume) -> Result<(), Skip> {
    if from.dev != to.dev {
        Err(Skip::OtherDisk)
    } else if !from.shares {
        Err(Skip::NoSharing)
    } else {
        Ok(())
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn volume_of(path: &Path) -> io::Result<Volume> {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

    let c = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: `statfs` writes only into `st`, which is a plain C struct the
    // size libc declares; `c` is a valid NUL-terminated path for the call.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the kernel NUL-terminates `f_fstypename` within its 16 bytes.
    let kind = unsafe { CStr::from_ptr(st.f_fstypename.as_ptr()) };
    Ok(Volume { dev: fs::metadata(path)?.dev(), shares: kind.to_bytes() == b"apfs" })
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn volume_of(path: &Path) -> io::Result<Volume> {
    fs::metadata(path)?;
    Ok(Volume { dev: 0, shares: false })
}

/// The real copy: `clonefile(2)` makes `dst` a folder that shares every block
/// with `src` until one side writes. It refuses rather than copying bytes when
/// it can't share (another disk, a filesystem without clones), and that refusal
/// is final here: there is deliberately no `copyfile(COPYFILE_CLONE)` call,
/// because that one falls back to copying the bytes.
#[cfg(target_os = "macos")]
pub(crate) fn clone_tree(src: &Path, dst: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    // From <sys/clonefile.h>. Don't follow a link at `src`; don't try to carry
    // the original's owner (the copy is ours).
    const CLONE_NOFOLLOW: u32 = 0x0001;
    const CLONE_NOOWNERCOPY: u32 = 0x0002;

    let s = CString::new(src.as_os_str().as_bytes())?;
    let d = CString::new(dst.as_os_str().as_bytes())?;
    // SAFETY: both arguments are valid NUL-terminated paths that outlive the
    // call; clonefile reads them and touches no memory of ours.
    if unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), CLONE_NOFOLLOW | CLONE_NOOWNERCOPY) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn clone_tree(_src: &Path, _dst: &Path) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "this system can't share a folder's storage"))
}

/// Cargo's build locks inside a target folder: `<profile>/.cargo-lock`, and
/// `<triple>/<profile>/.cargo-lock` for a cross build.
fn cargo_locks(target: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(top) = fs::read_dir(target) else { return found };
    for entry in top.flatten() {
        let dir = entry.path();
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let lock = dir.join(".cargo-lock");
        if lock.is_file() {
            found.push(lock);
        }
        if let Ok(inner) = fs::read_dir(&dir) {
            for e in inner.flatten() {
                let lock = e.path().join(".cargo-lock");
                if e.file_type().is_ok_and(|t| t.is_dir()) && lock.is_file() {
                    found.push(lock);
                }
            }
        }
    }
    found
}

/// Take every cargo build lock in `dir` without waiting. Held while the files
/// stay open; dropping them lets the original build again.
#[cfg(target_os = "macos")]
pub(crate) fn hold_build_locks(dir: &Path) -> Result<Vec<fs::File>, Skip> {
    use std::os::fd::AsRawFd;

    let mut held = Vec::new();
    for lock in cargo_locks(dir) {
        let Ok(file) = fs::File::open(&lock) else { continue };
        // SAFETY: `file` is an open descriptor for the duration of the call.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(Skip::Busy);
        }
        held.push(file);
    }
    Ok(held)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn hold_build_locks(dir: &Path) -> Result<Vec<fs::File>, Skip> {
    let _ = cargo_locks(dir);
    Err(Skip::NoSharing)
}

/// The two checkouts' roots, in every spelling a link might use for the
/// original (as given, and with links in the path resolved).
pub(crate) struct Roots {
    from: Vec<PathBuf>,
    to: PathBuf,
}

impl Roots {
    pub(crate) fn new(source: &Path, dest: &Path) -> Self {
        let mut from = vec![source.to_path_buf()];
        if let Ok(real) = source.canonicalize() {
            if real != source {
                from.push(real);
            }
        }
        Roots { from, to: dest.to_path_buf() }
    }

    /// Where a link target that points into the original should point in the
    /// new copy; `None` for anything else.
    fn moved(&self, target: &Path) -> Option<PathBuf> {
        if !target.is_absolute() {
            return None;
        }
        self.from.iter().find_map(|root| target.strip_prefix(root).ok()).map(|rest| self.to.join(rest))
    }
}

/// Point every link in `tree` that names the original checkout by absolute
/// path at the same place in the new one. Relative links (`.bin` entries, a
/// workspace package linked as `../../pkg`) already resolve inside whichever
/// checkout they are in and are left alone.
fn repoint_links(tree: &Path, roots: &Roots) -> io::Result<usize> {
    let mut changed = 0;
    let mut stack = vec![tree.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_symlink() {
                let path = entry.path();
                if let Some(new_target) = roots.moved(&fs::read_link(&path)?) {
                    fs::remove_file(&path)?;
                    symlink(&new_target, &path)?;
                    changed += 1;
                }
            }
        }
    }
    Ok(changed)
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(not(unix))]
fn symlink(_target: &Path, _link: &Path) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "links are only re-pointed on unix"))
}

/// Delete whatever a copy left at `p`. Best effort: it runs on the way out of
/// a failure that is already being reported.
pub(crate) fn remove_partial(p: &Path) {
    match fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => {
            let _ = fs::remove_dir_all(p);
        }
        Ok(_) => {
            let _ = fs::remove_file(p);
        }
        Err(_) => {}
    }
}

/// The marker in the name of the folder copies wait in, beside the new
/// checkout; [`super::trash::sweep`] knows it.
pub(crate) const ROOM_MARK: &str = ".aura-warm-";

/// The hidden folder, beside `dest` and so on its disk, that copies are made
/// in before `dest` is ready for them. Unique per process and moment, so two
/// workspaces warming at once never meet; the process id in it tells a sweep
/// whether its maker is still at work.
pub(crate) fn room_beside(dest: &Path) -> Option<PathBuf> {
    let name = dest.file_name()?.to_string_lossy();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    Some(dest.with_file_name(format!(".{name}{ROOM_MARK}{}-{nanos}", std::process::id())))
}

/// Make `staged` a copy of `src` with its links fixed. On failure nothing is
/// left at `staged`. Returns how many links were re-pointed.
pub(crate) fn clone_into(src: &Path, staged: &Path, roots: &Roots, clone: &CloneFn<'_>) -> Result<usize, Skip> {
    remove_partial(staged);
    if let Err(e) = clone(src, staged) {
        remove_partial(staged);
        return Err(match e.raw_os_error() {
            Some(code) if code == EXDEV => Skip::OtherDisk,
            Some(code) if code == ENOTSUP => Skip::NoSharing,
            _ => Skip::Failed(e.to_string()),
        });
    }
    match repoint_links(staged, roots) {
        Ok(n) => Ok(n),
        Err(e) => {
            remove_partial(staged);
            Err(Skip::Failed(format!("fixing its links: {e}")))
        }
    }
}

/// Move a finished copy to `dst` in one step, only if nothing at all is there.
/// Even an empty folder is left alone: in a checkout git has just made, an
/// empty build folder is one a build or a setup script has just created and
/// is about to fill, and swapping it out from under that process would mix
/// its output into the copy or send it to a folder that no longer exists.
pub(crate) fn put(staged: &Path, dst: &Path) -> Result<(), Skip> {
    match rename_new(staged, dst) {
        Ok(()) => Ok(()),
        Err(e) if matches!(e.raw_os_error(), Some(EEXIST) | Some(ENOTEMPTY)) => Err(Skip::AlreadyThere),
        Err(_) if fs::symlink_metadata(dst).is_ok() => Err(Skip::AlreadyThere),
        Err(e) => Err(Skip::Failed(e.to_string())),
    }
}

/// `rename` that fails rather than replace anything at `to`, decided by the
/// kernel in the same step as the move, so nothing can slip in between.
#[cfg(target_os = "macos")]
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let f = CString::new(from.as_os_str().as_bytes())?;
    let t = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both are valid NUL-terminated paths that outlive the call.
    if unsafe { libc::renamex_np(f.as_ptr(), t.as_ptr(), libc::RENAME_EXCL) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Nothing is ever staged where folders can't be shared; this only keeps the
/// same meaning for a caller that gets here anyway.
#[cfg(not(target_os = "macos"))]
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    if fs::symlink_metadata(to).is_ok() {
        return Err(io::Error::from_raw_os_error(EEXIST));
    }
    fs::rename(from, to)
}

// errno values `clonefile` and `renamex_np` answer with; the same on every
// BSD-derived system this runs on.
const EEXIST: i32 = 17;
const EXDEV: i32 = 18;
const ENOTEMPTY: i32 = 66;
const ENOTSUP: i32 = 45;

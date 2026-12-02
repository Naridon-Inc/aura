//! Where the resident lives and which build it is.
//!
//! The socket sits in `~/.aura/run/resident/`, a directory that must be owned
//! by this user and closed to everyone else (0700). `~/.aura/run` itself is
//! shared with the desktop app and is 0755, so the resident does not use it
//! directly. This is machine state: it never goes under a repository's
//! `.aura/`. `AURA_RUN_DIR` points it somewhere else, which is what tests do.
//!
//! Each build has its own socket, named after the build. A client therefore
//! only ever reaches a resident of its own build, and an upgrade simply
//! starts a new resident while the old one idles out.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

const RUN_DIR_ENV: &str = "AURA_RUN_DIR";

/// The resident's directory for this user.
pub(super) fn run_dir() -> Option<PathBuf> {
    // Only an absolute override: the client resolves it from wherever the
    // hook runs and the resident from `/`, and both must mean one place.
    if let Some(dir) = std::env::var_os(RUN_DIR_ENV).filter(|d| Path::new(d).is_absolute()) {
        return Some(PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    Some(PathBuf::from(home).join(".aura").join("run").join("resident"))
}

/// This build's identity: the version plus the identity of the executable
/// file (device, inode, size, modification time). Two binaries that differ in
/// any way get different ids, so a rebuilt or reinstalled `aura` never talks
/// to a resident that is running older code.
pub(super) fn build_id() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let meta = std::fs::metadata(exe).ok()?;
    let mut hash = Fnv::new();
    hash.add(env!("CARGO_PKG_VERSION").as_bytes());
    for part in [meta.dev(), meta.ino(), meta.size()] {
        hash.add(&part.to_le_bytes());
    }
    hash.add(&meta.mtime().to_le_bytes());
    hash.add(&meta.mtime_nsec().to_le_bytes());
    Some(format!("{}-{:016x}", env!("CARGO_PKG_VERSION"), hash.finish()))
}

pub(super) fn socket_name(build: &str) -> String {
    format!("{build}.sock")
}

pub(super) fn lock_name(build: &str) -> String {
    format!("{build}.lock")
}

pub(super) fn starting_name(build: &str) -> String {
    format!("{build}.starting")
}

/// True when `dir` is a real directory (not a link) owned by this user that
/// nobody else can enter. Anything else is not trusted with a socket that
/// carries an environment and open descriptors.
pub(super) fn is_private_dir(dir: &Path) -> bool {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            meta.file_type().is_dir()
                && meta.uid() == effective_uid()
                && meta.mode() & 0o077 == 0
        }
        Err(_) => false,
    }
}

/// Create the run directory if needed and make sure it is private. Its
/// parents are created with ordinary permissions; only the last component is
/// the resident's own.
pub(super) fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if meta.file_type().is_dir() && meta.uid() == effective_uid() && meta.mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    if is_private_dir(dir) {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::PermissionDenied, "run directory is not private"))
    }
}

pub(super) fn effective_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// A path as a C string, for the libc calls that take one.
pub(super) fn c_path(path: &Path) -> Option<CString> {
    CString::new(path.as_os_str().as_bytes()).ok()
}

/// FNV-1a, 64-bit: a small, dependency-free fingerprint for the build id.
struct Fnv(u64);

impl Fnv {
    fn new() -> Self {
        Fnv(0xcbf2_9ce4_8422_2325)
    }

    fn add(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 ^= u64::from(*b);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_directory_is_private_and_a_loose_one_is_tightened() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("run").join("resident");
        ensure_private_dir(&dir).unwrap();
        assert!(is_private_dir(&dir));
        assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!is_private_dir(&dir), "a directory others can enter is not trusted");
        ensure_private_dir(&dir).unwrap();
        assert!(is_private_dir(&dir));
    }

    #[test]
    fn a_link_is_never_taken_for_the_directory() {
        let base = tempfile::tempdir().unwrap();
        let real = base.path().join("real");
        std::fs::DirBuilder::new().mode(0o700).create(&real).unwrap();
        let link = base.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(is_private_dir(&real));
        assert!(!is_private_dir(&link));
        assert!(ensure_private_dir(&link).is_err());
    }

    #[test]
    fn the_build_id_names_the_version_and_is_stable() {
        let a = build_id().unwrap();
        assert!(a.starts_with(env!("CARGO_PKG_VERSION")));
        assert_eq!(a, build_id().unwrap());
        assert!(socket_name(&a).len() < 60, "short enough for a socket path");
    }
}

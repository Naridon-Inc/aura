//! Putting new file contents on disk without ever leaving a half-written file.
//!
//! One file: write a temporary file beside it, give it the original's
//! permissions, rename it over the original. A reader sees the old bytes or
//! the new bytes, never a mix.
//!
//! Several files (a rename): stage every temporary file first, then rename
//! them over their originals one by one. If any step fails, every file that
//! was already replaced gets its original bytes back the same way, and the
//! leftover temporary files are removed — all files change, or none do.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_beside(path: &Path) -> PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!(".{name}.aura-edit.{}.{n}.tmp", std::process::id()))
}

/// Write `contents` to a temporary file beside `path` carrying `path`'s
/// permissions, and return the temporary file's path.
fn stage(path: &Path, contents: &str) -> io::Result<PathBuf> {
    let tmp = temp_beside(path);
    let result = (|| {
        fs::write(&tmp, contents)?;
        if let Ok(meta) = fs::metadata(path) {
            fs::set_permissions(&tmp, meta.permissions())?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => Ok(tmp),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Replace `path`'s contents atomically.
pub(crate) fn write_atomic(path: &Path, contents: &str) -> io::Result<()> {
    let tmp = stage(path, contents)?;
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// One file of a multi-file change.
pub(crate) struct FileWrite {
    pub path: PathBuf,
    pub original: String,
    pub updated: String,
}

/// A step a test can make fail, to prove what happens when the disk does.
pub(crate) type FailPoint<'a> = Option<&'a dyn Fn(&Path, Step) -> bool>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    Stage,
    Replace,
}

fn injected(fail: FailPoint<'_>, path: &Path, step: Step) -> io::Result<()> {
    match fail {
        Some(f) if f(path, step) => Err(io::Error::other(format!("injected failure at {step:?} of {}", path.display()))),
        _ => Ok(()),
    }
}

/// Write every file or none. On failure the error names the file and step,
/// and every file holds exactly what it held before the call.
pub(crate) fn write_all_or_nothing(files: &[FileWrite], fail: FailPoint<'_>) -> Result<(), String> {
    let mut staged: Vec<PathBuf> = Vec::with_capacity(files.len());
    let cleanup = |staged: &[PathBuf]| {
        for t in staged {
            let _ = fs::remove_file(t);
        }
    };
    for f in files {
        // The plan was made from `original`; a file that changed since would
        // lose that change.
        if fs::read_to_string(&f.path).ok().as_deref() != Some(f.original.as_str()) {
            cleanup(&staged);
            return Err(format!("{} changed while the edit was being prepared — nothing was changed; run it again", f.path.display()));
        }
        let r = injected(fail, &f.path, Step::Stage).and_then(|_| stage(&f.path, &f.updated));
        match r {
            Ok(tmp) => staged.push(tmp),
            Err(e) => {
                cleanup(&staged);
                return Err(format!("could not write {}: {e} — nothing was changed", f.path.display()));
            }
        }
    }
    for (i, f) in files.iter().enumerate() {
        let r = injected(fail, &f.path, Step::Replace).and_then(|_| fs::rename(&staged[i], &f.path));
        if let Err(e) = r {
            cleanup(&staged[i..]);
            let mut unrestored = Vec::new();
            for done in &files[..i] {
                if write_atomic(&done.path, &done.original).is_err() {
                    unrestored.push(done.path.display().to_string());
                }
            }
            return Err(if unrestored.is_empty() {
                format!(
                    "could not replace {}: {e} — the {i} file(s) already replaced were put back, nothing was changed",
                    f.path.display()
                )
            } else {
                format!(
                    "could not replace {}: {e} — and could not put back {}; their pre-edit snapshots hold the \
                     originals (`aura rewind`)",
                    f.path.display(),
                    unrestored.join(", ")
                )
            });
        }
    }
    Ok(())
}

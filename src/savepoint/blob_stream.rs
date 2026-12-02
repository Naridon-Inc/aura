//! A note's bytes as a stream, for a note too large to hold.
//!
//! libgit2 streams loose objects only; a packed one it inflates whole. A
//! legacy whole-graph note is packed as soon as `git gc` runs, and can be
//! hundreds of megabytes, so a packed blob is read from `git cat-file
//! --batch` instead. git streams a blob stored whole in its pack once the blob
//! is over `core.bigFileThreshold`, which is lowered for this one read (a 100
//! MiB note: 13 MB in git, against 118 MB at git's default threshold). One it
//! has to rebuild from deltas it rebuilds in its own process (about twice the
//! note), which exits when the blob has been read, so this process never
//! holds the note either way.

use std::io::{self, BufRead, BufReader, Read, Take, Write};
use std::process::{Child, ChildStdout, Command, Stdio};

use git2::{ObjectType, Oid, Repository};

/// Hand `read` a stream of blob `id`, whose size is `size`. `None` when it
/// can be streamed neither way — git is missing, or does not find the blob —
/// and the caller must inflate it.
pub(super) fn with_stream<T>(
    repo: &Repository,
    id: Oid,
    size: u64,
    read: impl FnOnce(&mut dyn Read) -> T,
) -> Option<T> {
    if let Ok(odb) = repo.odb() {
        if let Ok((mut stream, _, ObjectType::Blob)) = odb.reader(id) {
            return Some(read(&mut stream));
        }
    }
    let mut git = CatFile::start(repo, id, size)?;
    Some(read(&mut git))
}

/// One blob read from `git cat-file --batch`. Dropping it ends git, read to
/// the end or not.
struct CatFile {
    git: Child,
    body: Take<BufReader<ChildStdout>>,
}

impl CatFile {
    fn start(repo: &Repository, id: Oid, size: u64) -> Option<CatFile> {
        let mut git = Command::new("git")
            .arg("--git-dir")
            .arg(repo.path())
            .args(["--no-replace-objects", "-c", "core.bigFileThreshold=1m", "cat-file", "--batch"])
            // The repository is the one libgit2 opened, read as libgit2
            // reads it: not whatever a hook's environment points git at.
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let body = Self::header(&mut git, id, size);
        match body {
            Some(body) => Some(CatFile { git, body }),
            None => {
                let _ = git.kill();
                let _ = git.wait();
                None
            }
        }
    }

    /// Ask for `id` and read git's answer line, `<id> blob <size>`; the
    /// blob's bytes follow it. Anything else (`<id> missing`) is `None`.
    fn header(git: &mut Child, id: Oid, size: u64) -> Option<Take<BufReader<ChildStdout>>> {
        let mut ask = git.stdin.take()?;
        ask.write_all(format!("{id}\n").as_bytes()).ok()?;
        drop(ask);
        let mut out = BufReader::new(git.stdout.take()?);
        let mut line = String::new();
        out.read_line(&mut line).ok()?;
        let mut words = line.split_whitespace();
        let answer = (words.next()?, words.next()?, words.next()?.parse::<u64>().ok()?);
        (answer == (id.to_string().as_str(), "blob", size)).then(|| out.take(size))
    }
}

impl Read for CatFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.body.read(buf)
    }
}

impl Drop for CatFile {
    fn drop(&mut self) {
        let _ = self.git.kill();
        let _ = self.git.wait();
    }
}

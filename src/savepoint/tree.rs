//! Path-keyed git trees: the shape both of a save point's trees share.
//!
//! `nodes/` and `sources/` mirror the repository's own paths, so the same
//! three operations serve both: look a path up, apply a batch of edits on top
//! of the previous tree, and list what differs between two trees. Each one
//! touches only the directories on the paths involved — never the whole tree.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use git2::build::TreeUpdateBuilder;
use git2::{FileMode, ObjectType, Oid, Repository, Tree};

/// What to do with one path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edit {
    /// Point the path at this object.
    Put(Oid, FileMode),
    /// Take the path out, if it is there.
    Drop,
}

/// One path whose entry differs between two trees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub path: String,
    /// The entry in the older tree, if it had one.
    pub old: Option<Oid>,
    /// The entry in the newer tree, if it has one.
    pub new: Option<Oid>,
}

/// Names git gives a meaning to. A tree entry with one of them is refused
/// outright (`.git`) or has its contents checked when a server verifies a
/// push (`.gitmodules`, `.gitattributes`, …), which a piece of JSON would fail.
const GIT_NAMES: &[&str] = &["git", "gitmodules", "gitattributes", "gitignore", "mailmap"];

/// True when `path` can be stored as a tree path that every git will accept.
///
/// A file whose path has a part git would refuse or inspect keeps its nodes
/// in the save point's loose piece instead, so a push is never refused over
/// it. The test is deliberately wide: it also catches the spellings Windows
/// and macOS file systems treat as the same name (`.GIT.`, `git~1`, `.g‌it`
/// with an invisible character), which git refuses too.
pub fn tree_safe(path: &str) -> bool {
    !path.is_empty()
        && path.split('/').all(|part| {
            // The name with everything a file system might ignore removed.
            let core: String = part
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .map(|c| c.to_ascii_lowercase())
                .collect();
            let git_name = GIT_NAMES.contains(&core.as_str());
            let short_name = part.contains('~') && core.starts_with("git");
            !part.is_empty()
                && part != "."
                && part != ".."
                && !(part.starts_with('.') && git_name)
                && !short_name
                && !part.contains('\\')
                && !part.contains('\0')
        })
}

/// The entry at `path`, if there is one: its id, and whether it is a folder.
pub fn entry_at(tree: &Tree<'_>, path: &str) -> Option<(Oid, bool)> {
    let entry = tree.get_path(Path::new(path)).ok()?;
    Some((entry.id(), entry.kind() == Some(ObjectType::Tree)))
}

/// Every folder above `path`, outermost first: `a/b/c.rs` gives `a`, `a/b`.
fn folders_above(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(move |(at, _)| &path[..at])
}

/// `base` with `edits` applied; `base`'s own id when nothing changes.
///
/// A file put where a folder used to be replaces the folder, and a file put
/// below what used to be a file replaces that file — the two ways a path can
/// change kind between commits. git refuses to change an entry's kind in
/// place, so every entry that is changing kind is taken out first, in an
/// update of its own, and the new entries go into what is left.
pub fn apply(repo: &Repository, base: &Tree<'_>, edits: &BTreeMap<String, Edit>) -> Result<Oid, git2::Error> {
    // Files in `base` that a put needs to be a folder, and folders in `base`
    // that a put replaces with a file.
    let mut changing_kind: BTreeSet<&str> = BTreeSet::new();
    for (path, edit) in edits {
        if matches!(edit, Edit::Put(..)) {
            for folder in folders_above(path) {
                if matches!(entry_at(base, folder), Some((_, false))) {
                    changing_kind.insert(folder);
                }
            }
            if matches!(entry_at(base, path), Some((_, true))) {
                changing_kind.insert(path.as_str());
            }
        }
    }
    let cleared;
    let base = if changing_kind.is_empty() {
        base
    } else {
        let mut update = TreeUpdateBuilder::new();
        for path in &changing_kind {
            update.remove(*path);
        }
        cleared = repo.find_tree(update.create_updated(repo, base)?)?;
        &cleared
    };

    let mut update = TreeUpdateBuilder::new();
    let mut any = !changing_kind.is_empty();
    for (path, edit) in edits {
        let old = entry_at(base, path);
        match *edit {
            Edit::Put(id, mode) => {
                if old == Some((id, false)) {
                    continue;
                }
                update.upsert(path.as_str(), id, mode);
                any = true;
            }
            Edit::Drop => {
                if old.is_none() {
                    continue;
                }
                // A file put at a folder above replaces everything below it.
                let replaced =
                    folders_above(path).any(|folder| matches!(edits.get(folder), Some(Edit::Put(..))));
                if !replaced {
                    update.remove(path.as_str());
                    any = true;
                }
            }
        }
    }
    if !any {
        return Ok(base.id());
    }
    update.create_updated(repo, base)
}

/// Every path whose entry differs between `old` and `new`, in path order —
/// the order the index lists files in. Folders whose ids match are not
/// opened, so this costs what changed, not what is there.
pub fn diff(repo: &Repository, old: Option<&Tree<'_>>, new: Option<&Tree<'_>>) -> Result<Vec<Change>, git2::Error> {
    let mut out = Vec::new();
    diff_level(repo, old, new, "", &mut out)?;
    out.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
    Ok(out)
}

type Side = Option<(Oid, bool)>;

fn diff_level(
    repo: &Repository,
    old: Option<&Tree<'_>>,
    new: Option<&Tree<'_>>,
    prefix: &str,
    out: &mut Vec<Change>,
) -> Result<(), git2::Error> {
    let mut names: BTreeMap<String, (Side, Side)> = BTreeMap::new();
    for entry in old.into_iter().flat_map(|t| t.iter()) {
        let name = String::from_utf8_lossy(entry.name_bytes()).into_owned();
        names.entry(name).or_default().0 = Some((entry.id(), entry.kind() == Some(ObjectType::Tree)));
    }
    for entry in new.into_iter().flat_map(|t| t.iter()) {
        let name = String::from_utf8_lossy(entry.name_bytes()).into_owned();
        names.entry(name).or_default().1 = Some((entry.id(), entry.kind() == Some(ObjectType::Tree)));
    }
    for (name, (a, b)) in names {
        if a == b {
            continue;
        }
        let path = format!("{prefix}{name}");
        let folder = format!("{path}/");
        let a_tree = match a {
            Some((id, true)) => Some(repo.find_tree(id)?),
            _ => None,
        };
        let b_tree = match b {
            Some((id, true)) => Some(repo.find_tree(id)?),
            _ => None,
        };
        if a_tree.is_some() || b_tree.is_some() {
            diff_level(repo, a_tree.as_ref(), b_tree.as_ref(), &folder, out)?;
        }
        let a_file = a.filter(|(_, t)| !t).map(|(id, _)| id);
        let b_file = b.filter(|(_, t)| !t).map(|(id, _)| id);
        if a_file.is_some() || b_file.is_some() {
            out.push(Change { path, old: a_file, new: b_file });
        }
    }
    Ok(())
}

/// Visit every non-folder entry under `tree` in path order, with its full
/// path. `visit` returns false to stop early; so does this, when it did.
pub fn each_entry<E>(
    repo: &Repository,
    tree: &Tree<'_>,
    visit: &mut dyn FnMut(&str, Oid) -> Result<bool, E>,
) -> Result<bool, E>
where
    E: From<git2::Error>,
{
    let mut prefix = String::new();
    each_level(repo, tree, &mut prefix, &mut |_| true, visit)
}

/// [`each_entry`], entering a folder only when `enter` accepts its tree id.
/// A folder it refuses is passed over whole, entries and all.
pub fn each_entry_entering<E>(
    repo: &Repository,
    tree: &Tree<'_>,
    enter: &mut dyn FnMut(Oid) -> bool,
    visit: &mut dyn FnMut(&str, Oid) -> Result<bool, E>,
) -> Result<bool, E>
where
    E: From<git2::Error>,
{
    let mut prefix = String::new();
    each_level(repo, tree, &mut prefix, enter, visit)
}

fn each_level<E>(
    repo: &Repository,
    tree: &Tree<'_>,
    prefix: &mut String,
    enter: &mut dyn FnMut(Oid) -> bool,
    visit: &mut dyn FnMut(&str, Oid) -> Result<bool, E>,
) -> Result<bool, E>
where
    E: From<git2::Error>,
{
    // Git stores a folder's entries ordered as if folder names ended in `/`,
    // so visiting them depth first gives full paths in byte order.
    for entry in tree.iter() {
        let at = prefix.len();
        prefix.push_str(&String::from_utf8_lossy(entry.name_bytes()));
        let go_on = if entry.kind() == Some(ObjectType::Tree) {
            if enter(entry.id()) {
                prefix.push('/');
                let sub = repo.find_tree(entry.id())?;
                each_level(repo, &sub, prefix, enter, visit)?
            } else {
                true
            }
        } else {
            visit(prefix, entry.id())?
        };
        prefix.truncate(at);
        if !go_on {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The empty tree, written if this repository has never needed one.
pub fn empty(repo: &Repository) -> Result<Oid, git2::Error> {
    repo.treebuilder(None)?.write()
}

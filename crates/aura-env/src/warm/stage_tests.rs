//! Copies made before the checkout exists, and folders on their way out.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::tests::{git, repo, rels, tmp, why, write, Pair};
use super::*;

fn commit(p: &Pair) {
    git(&p.repo, &["add", "-A"]);
    git(&p.repo, &["commit", "-q", "-m", "init"]);
}

fn checkout(p: &Pair) {
    git(&p.repo, &["worktree", "add", "-q", "-b", "work", p.copy.to_str().unwrap()]);
}

/// Folders this module made that are still beside `dir`.
fn ours_beside(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let n = p.file_name().unwrap().to_string_lossy();
            n.contains(".aura-warm-") || n.contains(".aura-trash-") || n.contains(".aura-aside-")
        })
        .collect()
}

/// Deletion runs on a process of its own; wait for it, up to a limit.
fn gone_soon(path: &Path) -> bool {
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(20) {
        if fs::symlink_metadata(path).is_err() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[cfg(target_os = "macos")]
#[test]
fn copies_made_while_git_writes_the_checkout_land_in_it() {
    let p = repo("stage", "/target\nnode_modules/\n");
    commit(&p);
    write(&p.repo.join("target/debug/app"), "built\n");
    write(&p.repo.join("node_modules/x/index.js"), "x\n");
    let staged = stage(&p.repo, &p.copy);
    assert!(!p.copy.exists(), "nothing is put where the checkout goes");
    checkout(&p);
    let report = staged.land();
    assert_eq!(rels(&report), vec!["node_modules", "target"]);
    assert!(p.copy.join("target/debug/app").is_file());
    assert!(ours_beside(&p.copy).is_empty(), "{:?}", ours_beside(&p.copy));
    let status = std::process::Command::new("git").arg("-C").arg(&p.copy).args(["status", "--porcelain"]).output().unwrap();
    assert!(status.stdout.is_empty(), "the copies are ignored there too");
}

#[cfg(target_os = "macos")]
#[test]
fn a_folder_the_checkout_made_before_landing_keeps_its_place() {
    let p = repo("race", "/target\n");
    commit(&p);
    write(&p.repo.join("target/debug/app"), "built in the original\n");
    let staged = stage(&p.repo, &p.copy);
    checkout(&p);
    // A setup script or build in the new checkout got there first.
    write(&p.copy.join("target/mine"), "made here\n");
    let report = staged.land();
    assert_eq!(why(&report, "target"), Some(Skip::AlreadyThere));
    assert_eq!(fs::read_to_string(p.copy.join("target/mine")).unwrap(), "made here\n");
    assert!(!p.copy.join("target/debug").exists(), "nothing of the copy mixed in");
    for left in ours_beside(&p.copy) {
        assert!(gone_soon(&left), "the copy that found no place is deleted: {left:?}");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn copies_that_are_never_landed_are_deleted() {
    let p = repo("unlanded", "/target\n");
    commit(&p);
    write(&p.repo.join("target/debug/app"), "built\n");
    let staged = stage(&p.repo, &p.copy);
    let rooms = ours_beside(&p.copy);
    assert_eq!(rooms.len(), 1, "{rooms:?}");
    // The checkout could not be made, say: the copies are let go.
    drop(staged);
    assert!(gone_soon(&rooms[0]));
    assert!(!p.copy.exists());
}

#[cfg(target_os = "macos")]
#[test]
fn a_checkout_made_with_its_copies_has_them_when_it_returns() {
    let p = repo("with", "/target\n");
    commit(&p);
    write(&p.repo.join("target/debug/app"), "built\n");
    let ((), report) = with_checkout(&p.repo, &p.copy, || -> Result<(), String> {
        checkout(&p);
        Ok(())
    })
    .unwrap();
    assert_eq!(rels(&report), vec!["target"]);
    assert!(p.copy.join("target/debug/app").is_file());
    assert!(ours_beside(&p.copy).is_empty());
}

#[cfg(target_os = "macos")]
#[test]
fn a_checkout_that_fails_takes_its_copies_with_it() {
    let p = repo("withfail", "/target\n");
    commit(&p);
    write(&p.repo.join("target/debug/app"), "built\n");
    let rooms = std::cell::RefCell::new(Vec::new());
    let out = with_checkout(&p.repo, &p.copy, || -> Result<(), String> {
        // Let the copy finish first, so there is one to take away.
        let started = Instant::now();
        while ours_beside(&p.copy).iter().all(|r| !r.join("target/debug/app").exists())
            && started.elapsed() < Duration::from_secs(20)
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        *rooms.borrow_mut() = ours_beside(&p.copy);
        Err("git refused".into())
    });
    assert_eq!(out.unwrap_err(), "git refused");
    let rooms = rooms.into_inner();
    assert_eq!(rooms.len(), 1, "{rooms:?}");
    assert!(gone_soon(&rooms[0]));
    assert!(!p.copy.exists());
}

#[cfg(target_os = "macos")]
#[test]
fn a_copy_is_never_put_over_an_empty_folder() {
    let root = tmp("put");
    write(&root.join("staged/a"), "copy\n");
    fs::create_dir(root.join("dst")).unwrap();
    assert_eq!(place::put(&root.join("staged"), &root.join("dst")), Err(Skip::AlreadyThere));
    assert_eq!(fs::read_dir(root.join("dst")).unwrap().count(), 0);
    assert!(root.join("staged/a").is_file(), "the copy is still where it was");
    assert_eq!(place::put(&root.join("staged"), &root.join("free")), Ok(()));
    assert!(root.join("free/a").is_file());
}

#[test]
fn a_folder_emptied_out_keeps_git_and_comes_back_whole() {
    let root = tmp("aside");
    let ws = root.join("ws");
    write(&ws.join(".git"), "gitdir: /somewhere\n");
    write(&ws.join("target/debug/app"), "built\n");
    write(&ws.join("src/main.rs"), "fn main() {}\n");
    let aside = trash::empty_out(&ws, &[".git"]).unwrap();
    let left: Vec<_> = fs::read_dir(&ws).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(left, vec![std::ffi::OsString::from(".git")]);
    assert!(aside.held().join("target/debug/app").is_file());
    aside.put_back().unwrap();
    assert_eq!(fs::read_to_string(ws.join(".git")).unwrap(), "gitdir: /somewhere\n");
    assert!(ws.join("target/debug/app").is_file() && ws.join("src/main.rs").is_file());
    assert!(ours_beside(&ws).is_empty());
}

#[cfg(unix)]
#[test]
fn a_link_to_a_folder_is_never_emptied_out() {
    let root = tmp("link");
    write(&root.join("real/target/x"), "x\n");
    std::os::unix::fs::symlink(root.join("real"), root.join("ws")).unwrap();
    assert!(trash::empty_out(&root.join("ws"), &[]).is_err());
    assert!(root.join("real/target/x").is_file() && ours_beside(&root.join("ws")).is_empty());
}

#[test]
fn a_folder_that_cannot_be_put_back_is_kept_where_no_sweep_reaches() {
    let root = tmp("no-way-back");
    let ws = root.join("ws");
    write(&ws.join("work.txt"), "unsaved work\n");
    let aside = trash::empty_out(&ws, &[]).unwrap();
    // Something else took the folder's place meanwhile.
    write(&ws.join("other.txt"), "someone else's\n");
    let err = aside.put_back().unwrap_err().to_string();
    assert!(err.contains(".aura-kept-"), "{err}");
    let kept: Vec<_> = fs::read_dir(&root)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().unwrap().to_string_lossy().contains(".aura-kept-"))
        .collect();
    assert_eq!(kept.len(), 1);
    assert_eq!(fs::read_to_string(kept[0].join("work.txt")).unwrap(), "unsaved work\n");
    assert_eq!(trash::sweep(&root), 0, "never swept");
    assert!(ws.join("other.txt").is_file());
}

#[test]
fn a_folder_set_aside_is_deleted_in_the_background() {
    let root = tmp("later");
    let ws = root.join("ws");
    write(&ws.join(".git"), "gitdir: /somewhere\n");
    write(&ws.join("target/debug/app"), "built\n");
    let aside = trash::empty_out(&ws, &[".git"]).unwrap();
    let held = aside.held().to_path_buf();
    aside.delete_later();
    assert!(!held.exists(), "renamed for deletion at once");
    let doomed = PathBuf::from(held.to_string_lossy().replace(".aura-aside-", ".aura-trash-"));
    assert!(gone_soon(&doomed));
    assert!(ws.join(".git").is_file(), "what was kept stays");
}

#[test]
fn a_process_that_died_before_git_answered_costs_no_files() {
    let root = tmp("died");
    let ws = root.join("ws");
    write(&ws.join(".git"), "gitdir: /somewhere\n");
    write(&ws.join("work.txt"), "unsaved work\n");
    let held = trash::empty_out(&ws, &[".git"]).unwrap().held().to_path_buf();
    // As that process would have left it: the name of one that has ended.
    let mut ended = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--list")
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    ended.wait().unwrap();
    let name = held.file_name().unwrap().to_string_lossy().replace(&format!("-{}-", std::process::id()), &format!("-{}-", ended.id()));
    let left = held.with_file_name(name);
    fs::rename(&held, &left).unwrap();

    assert_eq!(trash::sweep(&root), 0, "nobody agreed to delete these");
    trash::delete_later(&left);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(fs::read_to_string(left.join("work.txt")).unwrap(), "unsaved work\n");
}

#[test]
fn only_folders_aura_set_aside_are_ever_deleted() {
    let root = tmp("refuse");
    write(&root.join("keep/a"), "mine\n");
    trash::delete_later(&root.join("keep"));
    std::thread::sleep(Duration::from_millis(300));
    assert!(root.join("keep/a").is_file());
}

#[cfg(target_os = "macos")]
#[test]
fn a_sweep_takes_what_a_finished_process_left_and_not_a_running_ones() {
    let root = tmp("sweep");
    let mut done = std::process::Command::new("/usr/bin/true").spawn().unwrap();
    done.wait().unwrap();
    let dead = done.id();
    let me = std::process::id();
    let stale_trash = root.join(format!(".ws.aura-trash-{dead}-1"));
    let stale_room = root.join(format!(".ws.aura-warm-{dead}-2"));
    let live_room = root.join(format!(".ws.aura-warm-{me}-3"));
    let live_trash = root.join(format!(".ws.aura-trash-{me}-4"));
    for d in [&stale_trash, &stale_room, &live_room, &live_trash] {
        write(&d.join("target/x"), "x\n");
    }
    write(&root.join("ws/target/x"), "x\n");
    assert_eq!(trash::sweep(&root), 2);
    assert!(gone_soon(&stale_trash) && gone_soon(&stale_room));
    assert!(live_room.exists() && live_trash.exists(), "a running process's own are left to it");
    assert!(root.join("ws/target/x").is_file());
}

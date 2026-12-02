//! `discard` moves a worktree's files aside at once and lets git unregister
//! what is left; when git refuses, every file is where it was.

use super::*;
use std::fs;
use std::time::{Duration, Instant};

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("aura-discard-{tag}-{}", std::process::id()));
    if dir.exists() {
        fs::remove_dir_all(&dir).unwrap();
    }
    fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn write(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

/// A repository and one linked worktree of it, with a build in the worktree.
fn opened(tag: &str) -> (PathBuf, LoopWorktree) {
    let root = scratch(tag);
    let repo = root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "t@t"]);
    git(&repo, &["config", "user.name", "t"]);
    write(&repo.join(".gitignore"), "/target\n");
    write(&repo.join("src/main.rs"), "fn main() {}\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let path = root.join("repo-work-x");
    git(&repo, &["worktree", "add", "-q", "-b", "work/x", path.to_str().unwrap()]);
    write(&path.join("target/debug/app"), "built\n");
    write(&path.join("notes.txt"), "not committed\n");
    (repo, LoopWorktree { path, branch: "work/x".into() })
}

fn set_aside_beside(path: &Path) -> Vec<PathBuf> {
    fs::read_dir(path.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            name.contains(".aura-trash-") || name.contains(".aura-aside-")
        })
        .collect()
}

#[test]
fn a_dropped_worktree_is_gone_at_once_and_its_files_follow() {
    let (repo, wt) = opened("gone");
    discard(&repo, &wt).unwrap();
    assert!(!wt.path.exists(), "the folder is gone when discard returns");
    let listed = git(&repo, &["worktree", "list", "--porcelain"]);
    assert!(!listed.contains("repo-work-x"), "{listed}");
    assert!(git(&repo, &["branch", "--list", "work/x"]).trim().is_empty());
    let started = Instant::now();
    while !set_aside_beside(&wt.path).is_empty() && started.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(set_aside_beside(&wt.path).is_empty(), "the files are deleted in the background");
    assert!(repo.join("src/main.rs").is_file(), "the repository itself untouched");
}

#[test]
fn a_worktree_git_will_not_remove_keeps_every_file() {
    let (repo, wt) = opened("locked");
    git(&repo, &["worktree", "lock", wt.path.to_str().unwrap()]);
    assert!(discard(&repo, &wt).is_err());
    assert_eq!(fs::read_to_string(wt.path.join("notes.txt")).unwrap(), "not committed\n");
    assert!(wt.path.join("target/debug/app").is_file());
    assert!(wt.path.join(".git").is_file());
    assert!(set_aside_beside(&wt.path).is_empty());
    assert!(git(&repo, &["worktree", "list", "--porcelain"]).contains("repo-work-x"));
    assert!(git(&wt.path, &["status", "--porcelain"]).contains("notes.txt"), "still a working checkout");
}

#[test]
fn a_main_checkout_is_never_set_aside() {
    let (repo, _wt) = opened("main");
    let main = LoopWorktree { path: repo.clone(), branch: "main".into() };
    assert!(discard(&repo, &main).is_err(), "git refuses to remove the main checkout");
    assert!(repo.join("src/main.rs").is_file() && repo.join(".git").is_dir());
    assert!(set_aside_beside(&repo).is_empty());
}

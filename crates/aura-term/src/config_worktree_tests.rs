//! The new-worktree button makes a checkout with the project's build in it.

use super::git_worktree_add;
use std::fs;
use std::path::Path;
use std::process::Command;

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn write(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn repo_with_a_build() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().canonicalize().unwrap().join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "t@t"]);
    git(&repo, &["config", "user.name", "t"]);
    write(&repo.join(".gitignore"), "/target\n/.aura\n");
    write(&repo.join("src/main.rs"), "fn main() {}\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    write(&repo.join("target/debug/app"), "built\n");
    (tmp, repo)
}

#[cfg(target_os = "macos")]
#[test]
fn a_new_worktree_starts_with_the_build_in_it() {
    let (_tmp, repo) = repo_with_a_build();
    let (path, warm) = git_worktree_add(&repo, "feature/x").unwrap();
    assert_eq!(path, repo.join(".aura/worktrees/feature-x"));
    assert!(path.join("src/main.rs").is_file());
    assert_eq!(fs::read_to_string(path.join("target/debug/app")).unwrap(), "built\n");
    assert!(warm.line().is_some_and(|l| l.starts_with("Ready to build")), "{warm:?}");
    let beside: Vec<_> = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".aura-warm-"))
        .collect();
    assert!(beside.is_empty(), "{beside:?}");
}

#[test]
fn a_worktree_git_refuses_leaves_no_copy_behind() {
    let (_tmp, repo) = repo_with_a_build();
    // The branch is already checked out in the main checkout, so git refuses.
    assert!(git_worktree_add(&repo, "main").is_err());
    let worktrees = repo.join(".aura/worktrees");
    let started = std::time::Instant::now();
    let leftovers = || fs::read_dir(&worktrees).unwrap().flatten().count();
    while leftovers() > 0 && started.elapsed() < std::time::Duration::from_secs(20) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(leftovers(), 0);
}

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use super::place::{same_disk, volume_of, Volume};
use super::*;

pub(super) fn tmp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("aura-warm-{tag}-{}", std::process::id()));
    if dir.exists() {
        fs::remove_dir_all(&dir).unwrap();
    }
    fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

pub(super) fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

pub(super) fn write(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

/// A committed repository at `<root>/repo` with `.gitignore` = `ignore`, and a
/// linked worktree of it at `<root>/copy`. Files are added to `repo` by the
/// caller before `worktree` is called.
pub(super) struct Pair {
    pub(super) repo: PathBuf,
    pub(super) copy: PathBuf,
}

pub(super) fn repo(tag: &str, ignore: &str) -> Pair {
    let root = tmp(tag);
    let repo = root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "t@t"]);
    git(&repo, &["config", "user.name", "t"]);
    write(&repo.join(".gitignore"), ignore);
    write(&repo.join("src/main.rs"), "fn main() {}\n");
    Pair { copy: root.join("copy"), repo }
}

impl Pair {
    fn commit_and_branch(&self) {
        git(&self.repo, &["add", "-A"]);
        git(&self.repo, &["commit", "-q", "-m", "init"]);
        git(&self.repo, &["worktree", "add", "-q", "-b", "work", self.copy.to_str().unwrap()]);
    }
}

pub(super) fn rels(report: &WarmReport) -> Vec<String> {
    let mut v: Vec<String> = report.copied.iter().map(|c| c.rel.display().to_string()).collect();
    v.sort();
    v
}

pub(super) fn why(report: &WarmReport, rel: &str) -> Option<Skip> {
    report.left.iter().find(|l| l.rel == Path::new(rel)).map(|l| l.why.clone())
}

#[test]
fn select_keeps_whole_build_folders_only() {
    let listing = b"target/\0aura-cli/target/\0node_modules/\0web/node_modules/\0dist/\0web/.next/\0\
.turbo/\0.aura/\0x/.aura/target/\0.env.local\0.env/\0.envrc/node_modules/\0.venv/\0src/gen/\0\
debug.log\0.git/\0../target/\0target\0";
    let picked: Vec<String> = select(listing).iter().map(|p| p.display().to_string()).collect();
    assert_eq!(
        picked,
        vec!["target", "aura-cli/target", "node_modules", "web/node_modules", "dist", "web/.next/cache", ".turbo"],
    );
}

#[test]
fn select_ignores_names_that_are_not_utf8() {
    let mut listing = b"target/\0".to_vec();
    listing.extend_from_slice(&[0xff, b'/', b't', b'a', b'r', b'g', b'e', b't', b'/', 0]);
    assert_eq!(select(&listing), vec![PathBuf::from("target")]);
}

#[test]
fn ready_line_is_one_plain_sentence() {
    let mut report = WarmReport::default();
    assert_eq!(report.ready_line(), None, "nothing copied, nothing said");
    report.copied.push(Copied { rel: "target".into(), took: Duration::from_millis(400), repointed: 0 });
    report.took = Duration::from_millis(450);
    assert_eq!(report.ready_line().unwrap(), "Ready to build: copied your existing build in under a second");
    report.took = Duration::from_millis(2300);
    assert_eq!(report.ready_line().unwrap(), "Ready to build: copied your existing build in 2 s");
    assert_eq!(report.line(), report.ready_line());
}

#[test]
fn a_copy_that_starts_from_scratch_says_why_once() {
    let mut report = WarmReport::default();
    report.left.push(Left { rel: "dist".into(), why: Skip::AlreadyThere });
    assert_eq!(report.line(), None, "an ordinary skip is not worth a line");
    report.left.push(Left { rel: "target".into(), why: Skip::Busy });
    report.left.push(Left { rel: "node_modules".into(), why: Skip::OtherDisk });
    assert_eq!(report.line().unwrap(), "Starting from scratch: the original is building right now");
}

#[test]
fn absorb_prefixes_a_nested_repository() {
    let mut outer = WarmReport::default();
    let mut nested = WarmReport::default();
    nested.copied.push(Copied { rel: "target".into(), took: Duration::ZERO, repointed: 0 });
    nested.left.push(Left { rel: "node_modules".into(), why: Skip::Busy });
    outer.absorb(Path::new("aura-cloud"), nested);
    assert_eq!(outer.copied[0].rel, Path::new("aura-cloud/target"));
    assert_eq!(outer.left[0].rel, Path::new("aura-cloud/node_modules"));
    assert_eq!(outer.notable().count(), 1);
}

#[test]
fn a_different_disk_or_a_disk_without_sharing_stays_cold() {
    let apfs = |dev| Volume { dev, shares: true };
    assert_eq!(same_disk(apfs(1), apfs(1)), Ok(()));
    assert_eq!(same_disk(apfs(1), apfs(2)), Err(Skip::OtherDisk));
    assert_eq!(same_disk(Volume { dev: 3, shares: false }, Volume { dev: 3, shares: false }), Err(Skip::NoSharing));
}

#[cfg(target_os = "macos")]
#[test]
fn a_real_other_disk_is_told_apart() {
    // `/dev` is its own filesystem on every Mac; the temp folder never is.
    let dev = volume_of(Path::new("/dev")).unwrap();
    let here = volume_of(&std::env::temp_dir()).unwrap();
    assert_eq!(same_disk(dev, here), Err(Skip::OtherDisk));
    assert!(here.shares, "the temp folder is on APFS on a Mac");
}

#[cfg(target_os = "macos")]
#[test]
fn only_what_git_ignores_is_copied() {
    let p = repo("select", "/target\nnode_modules/\n.env*\n.aura/\n.venv/\nweb/.next/\n");
    write(&p.repo.join("dist/app.js"), "tracked output\n");
    write(&p.repo.join("web/index.js"), "x\n");
    p.commit_and_branch();
    write(&p.repo.join("target/debug/app"), "built\n");
    write(&p.repo.join("node_modules/left-pad/index.js"), "module.exports = 1\n");
    write(&p.repo.join(".env"), "SECRET=1\n");
    write(&p.repo.join(".aura/identity.json"), "{}\n");
    write(&p.repo.join(".venv/bin/python"), "#!/bin/sh\n");
    write(&p.repo.join("web/.next/cache/webpack/1.pack"), "cache\n");
    write(&p.repo.join("web/.next/server/page.js"), "last build\n");
    // Untracked but not ignored (the root-only `/target` rule): not git's to
    // call build output, so not ours either.
    write(&p.repo.join("tools/target/x"), "scratch\n");

    let report = warm(&p.repo, &p.copy);
    assert_eq!(rels(&report), vec!["node_modules", "target", "web/.next/cache"]);
    assert_eq!(fs::read_to_string(p.copy.join("target/debug/app")).unwrap(), "built\n");
    assert!(p.copy.join("web/.next/cache/webpack/1.pack").is_file());
    assert!(!p.copy.join("web/.next/server").exists(), "only the cache travels");
    for never in [".env", ".aura", ".venv", "tools/target"] {
        assert!(!p.copy.join(never).exists(), "{never} must not be copied");
    }
    assert_eq!(fs::read_to_string(p.copy.join("dist/app.js")).unwrap(), "tracked output\n");
    assert!(report.ready_line().is_some());
}

#[cfg(target_os = "macos")]
#[test]
fn a_folder_the_new_copy_already_has_is_kept() {
    let p = repo("kept", "node_modules/\n");
    p.commit_and_branch();
    write(&p.repo.join("node_modules/a/index.js"), "original\n");
    write(&p.copy.join("node_modules/b/index.js"), "made here first\n");
    let report = warm(&p.repo, &p.copy);
    assert_eq!(why(&report, "node_modules"), Some(Skip::AlreadyThere));
    assert!(!p.copy.join("node_modules/a").exists());
    assert_eq!(fs::read_to_string(p.copy.join("node_modules/b/index.js")).unwrap(), "made here first\n");
    assert_eq!(report.ready_line(), None);
}

#[cfg(target_os = "macos")]
#[test]
fn an_empty_folder_a_build_just_made_is_left_to_it() {
    let p = repo("empty", "/target\n");
    p.commit_and_branch();
    write(&p.repo.join("target/debug/app"), "built\n");
    // What a `cargo build` or a setup script in the new checkout has made the
    // moment before it writes anything.
    fs::create_dir_all(p.copy.join("target")).unwrap();
    let report = warm(&p.repo, &p.copy);
    assert_eq!(why(&report, "target"), Some(Skip::AlreadyThere));
    assert_eq!(fs::read_dir(p.copy.join("target")).unwrap().count(), 0, "the build's own folder, untouched");
}

#[cfg(target_os = "macos")]
#[test]
fn a_folder_whose_parent_is_not_in_the_copy_is_skipped() {
    let p = repo("noplace", "/vendor/\n");
    p.commit_and_branch();
    // `vendor/` is ignored as a whole, so the worktree never has it — and so
    // nowhere to put its `node_modules`. Git collapses it to `vendor/`, which
    // isn't a build folder, so nothing is attempted at all.
    write(&p.repo.join("vendor/pkg/node_modules/x/index.js"), "x\n");
    let report = warm(&p.repo, &p.copy);
    assert!(report.copied.is_empty() && report.left.is_empty(), "{report:?}");
}

#[cfg(target_os = "macos")]
#[test]
fn a_folder_the_copy_has_no_place_for_is_skipped() {
    let p = repo("noroom", "node_modules/\n");
    // The copy is made from the first commit, before `web/` existed.
    p.commit_and_branch();
    write(&p.repo.join("web/index.js"), "x\n");
    git(&p.repo, &["add", "-A"]);
    git(&p.repo, &["commit", "-q", "-m", "web"]);
    write(&p.repo.join("web/node_modules/x/index.js"), "x\n");
    let report = warm(&p.repo, &p.copy);
    assert_eq!(why(&report, "web/node_modules"), Some(Skip::NoPlace));
    assert!(!p.copy.join("web").exists(), "no folder is made to hold it");
}

#[cfg(target_os = "macos")]
#[test]
fn a_failed_copy_leaves_nothing_behind() {
    let p = repo("fail", "/target\n");
    p.commit_and_branch();
    write(&p.repo.join("target/debug/app"), "built\n");
    let attempted = RefCell::new(None::<PathBuf>);
    let half_then_fail = |_src: &Path, dst: &Path| -> std::io::Result<()> {
        // Get part of the way, the way a real failure would.
        fs::create_dir_all(dst.join("debug/deps")).unwrap();
        fs::write(dst.join("debug/deps/half.rlib"), b"partial").unwrap();
        *attempted.borrow_mut() = Some(dst.to_path_buf());
        Err(std::io::Error::other("disk went away"))
    };
    let report = warm_with(&p.repo, &p.copy, &half_then_fail);
    let tmp = attempted.borrow().clone().expect("the copy was attempted");
    assert!(!tmp.exists(), "the half-made copy {tmp:?} was removed");
    assert!(!p.copy.join("target").exists(), "nothing at the real place either");
    assert!(matches!(why(&report, "target"), Some(Skip::Failed(m)) if m.contains("disk went away")));
    let leftovers: Vec<_> = [&p.copy, p.copy.parent().unwrap()]
        .iter()
        .flat_map(|d| fs::read_dir(d).unwrap().flatten())
        .filter(|e| e.file_name().to_string_lossy().contains("aura-warm"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[cfg(target_os = "macos")]
#[test]
fn a_failed_next_cache_takes_its_folder_away_again() {
    let p = repo("nextfail", "web/.next/\n");
    write(&p.repo.join("web/index.js"), "x\n");
    p.commit_and_branch();
    write(&p.repo.join("web/.next/cache/a"), "a\n");
    let fail = |_: &Path, _: &Path| -> std::io::Result<()> { Err(std::io::Error::other("no")) };
    let report = warm_with(&p.repo, &p.copy, &fail);
    assert!(matches!(why(&report, "web/.next/cache"), Some(Skip::Failed(_))));
    assert!(!p.copy.join("web/.next").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn a_target_the_original_is_building_into_is_left_alone() {
    use std::os::fd::AsRawFd;

    let p = repo("busy", "/target\n");
    p.commit_and_branch();
    write(&p.repo.join("target/debug/app"), "half written\n");
    write(&p.repo.join("target/debug/.cargo-lock"), "");
    let lock = fs::File::open(p.repo.join("target/debug/.cargo-lock")).unwrap();
    // What a running `cargo build` holds.
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
    let report = warm(&p.repo, &p.copy);
    assert_eq!(why(&report, "target"), Some(Skip::Busy));
    assert!(!p.copy.join("target").exists());
    drop(lock);
    let again = warm(&p.repo, &p.copy);
    assert_eq!(rels(&again), vec!["target"], "once the build is done it copies");
}

#[cfg(target_os = "macos")]
#[test]
fn links_into_the_original_are_pointed_at_the_new_copy() {
    let p = repo("links", "node_modules/\n");
    write(&p.repo.join("packages/ui/index.js"), "ui\n");
    p.commit_and_branch();
    write(&p.repo.join("node_modules/left-pad/bin.js"), "#!/bin/sh\necho padded\n");
    fs::create_dir_all(p.repo.join("node_modules/.bin")).unwrap();
    std::os::unix::fs::symlink("../left-pad/bin.js", p.repo.join("node_modules/.bin/left-pad")).unwrap();
    // A linked workspace package, the way `bun link` / `file:` installs write it.
    std::os::unix::fs::symlink(p.repo.join("packages/ui"), p.repo.join("node_modules/ui")).unwrap();
    // A link that leaves the checkout altogether is someone else's; untouched.
    std::os::unix::fs::symlink("/usr/bin/env", p.repo.join("node_modules/env")).unwrap();

    let report = warm(&p.repo, &p.copy);
    assert_eq!(rels(&report), vec!["node_modules"]);
    assert_eq!(report.copied[0].repointed, 1);
    let nm = p.copy.join("node_modules");
    assert_eq!(fs::read_link(nm.join(".bin/left-pad")).unwrap(), Path::new("../left-pad/bin.js"));
    assert_eq!(fs::read_link(nm.join("ui")).unwrap(), p.copy.join("packages/ui"));
    assert_eq!(fs::read_link(nm.join("env")).unwrap(), Path::new("/usr/bin/env"));
    // The original's links are as they were.
    assert_eq!(fs::read_link(p.repo.join("node_modules/ui")).unwrap(), p.repo.join("packages/ui"));
}

#[cfg(target_os = "macos")]
#[test]
fn a_write_in_the_copy_does_not_reach_the_original() {
    let p = repo("separate", "/target\n");
    p.commit_and_branch();
    write(&p.repo.join("target/debug/app"), "original\n");
    warm(&p.repo, &p.copy);
    fs::write(p.copy.join("target/debug/app"), "rebuilt in the copy\n").unwrap();
    assert_eq!(fs::read_to_string(p.repo.join("target/debug/app")).unwrap(), "original\n");
}

#[test]
fn the_same_folder_is_never_warmed_into_itself() {
    let p = repo("self", "/target\n");
    write(&p.repo.join("target/debug/app"), "built\n");
    let report = warm(&p.repo, &p.repo);
    assert!(report.copied.is_empty() && report.left.is_empty());
}

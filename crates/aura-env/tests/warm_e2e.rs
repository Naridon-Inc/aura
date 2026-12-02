//! A whole warm start on a scratch project: a cargo crate and a node package,
//! built in the original, then a workspace made from it.
//!
//! The storage test runs everywhere `cargo test` does on a Mac. The cargo one
//! builds a real crate with real dependencies (offline, from this machine's
//! cargo cache), so it is `#[ignore]`d out of the normal run:
//!
//! ```sh
//! cargo test -p aura-env --test warm_e2e -- --include-ignored --nocapture
//! ```
#![cfg(target_os = "macos")]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

fn tmp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("aura-warm-e2e-{tag}-{}", std::process::id()));
    if dir.exists() {
        fs::remove_dir_all(&dir).unwrap();
    }
    fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn write(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

/// Free space on the disk holding `p`, in KiB, as `df` reports it.
fn free_kib(p: &Path) -> u64 {
    let out = Command::new("/bin/df").arg("-k").arg(p).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let row = text.lines().nth(1).expect("df prints a row");
    row.split_whitespace().nth(3).and_then(|n| n.parse().ok()).expect("available column")
}

/// The project both tests share: `src/main.rs`, a `package.json`, and the
/// usual ignore rules. Returns the original and where the workspace goes.
fn project(tag: &str) -> (PathBuf, PathBuf) {
    let root = tmp(tag);
    let repo = root.join("app");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "t@t"]);
    git(&repo, &["config", "user.name", "t"]);
    write(&repo.join(".gitignore"), "/target\nnode_modules/\n.env\n");
    write(&repo.join("package.json"), "{\"name\":\"app\",\"private\":true}\n");
    write(&repo.join(".env"), "TOKEN=never-travels\n");
    (repo, root.join("app-work"))
}

fn worktree(repo: &Path, dest: &Path) {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "init"]);
    git(repo, &["worktree", "add", "-q", "-b", "work", dest.to_str().unwrap()]);
}

#[test]
fn a_warm_workspace_shares_storage_and_its_package_links_work() {
    let (repo, dest) = project("storage");
    write(&repo.join("src/main.rs"), "fn main() {}\n");
    worktree(&repo, &dest);

    // 512 MiB of real (not sparse, not zero) build output.
    let big = repo.join("target/debug/deps/libbig.rlib");
    fs::create_dir_all(big.parent().unwrap()).unwrap();
    let mut f = fs::File::create(&big).unwrap();
    let mut block = vec![0u8; 1 << 20];
    for i in 0..512u32 {
        for (j, b) in block.iter_mut().enumerate() {
            *b = (i as usize ^ j).wrapping_mul(2_654_435_761) as u8;
        }
        f.write_all(&block).unwrap();
    }
    f.sync_all().unwrap();
    drop(f);
    // A package with a command, linked the way npm and bun write `.bin`.
    write(&repo.join("node_modules/hello/cli.sh"), "#!/bin/sh\necho hello from $(pwd -P)\n");
    Command::new("chmod").arg("+x").arg(repo.join("node_modules/hello/cli.sh")).status().unwrap();
    fs::create_dir_all(repo.join("node_modules/.bin")).unwrap();
    std::os::unix::fs::symlink("../hello/cli.sh", repo.join("node_modules/.bin/hello")).unwrap();

    let before = free_kib(&dest);
    let report = aura_env::warm(&repo, &dest);
    let after = free_kib(&dest);
    let used_mib = before.saturating_sub(after) / 1024;
    println!("warm: {:?}, disk used {used_mib} MiB for a 512 MiB target", report.took);

    let mut copied: Vec<String> = report.copied.iter().map(|c| c.rel.display().to_string()).collect();
    copied.sort();
    assert_eq!(copied, vec!["node_modules", "target"]);
    assert_eq!(fs::metadata(dest.join("target/debug/deps/libbig.rlib")).unwrap().len(), 512 << 20);
    // Other writers share this disk, so leave room for them; a byte copy
    // would be 512.
    assert!(used_mib < 128, "the copy cost {used_mib} MiB");
    assert!(!dest.join(".env").exists(), "secrets are not copied");

    let out = Command::new(dest.join("node_modules/.bin/hello")).current_dir(&dest).output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("app-work"), "the link runs the copy's own file");
}

/// Units cargo compiled (`fresh == false`) and reused, from `--message-format=json`.
fn cargo_build(dir: &Path) -> Option<(usize, usize, f64)> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let t = Instant::now();
    let out = Command::new(cargo)
        .args(["build", "--offline", "--message-format=json"])
        .current_dir(dir)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .output()
        .unwrap();
    let secs = t.elapsed().as_secs_f64();
    if !out.status.success() {
        eprintln!("cargo build failed in {}:\n{}", dir.display(), String::from_utf8_lossy(&out.stderr));
        return None;
    }
    let (mut built, mut fresh) = (0, 0);
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if line.contains("\"reason\":\"compiler-artifact\"") {
            if line.contains("\"fresh\":true") {
                fresh += 1;
            } else {
                built += 1;
            }
        }
    }
    Some((built, fresh, secs))
}

#[test]
#[ignore = "builds a real crate from this machine's cargo cache"]
fn cargo_in_a_warm_workspace_rebuilds_only_the_project_itself() {
    let (repo, dest) = project("cargo");
    write(
        &repo.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n\
serde = { version = \"1\", features = [\"derive\"] }\nserde_json = \"1\"\n\n[workspace]\n",
    );
    write(
        &repo.join("src/main.rs"),
        "#[derive(serde::Serialize)]\nstruct A { x: u8 }\nfn main() { println!(\"{}\", serde_json::to_string(&A { x: 1 }).unwrap()); }\n",
    );
    let Some((cold_built, _, cold_secs)) = cargo_build(&repo) else {
        eprintln!("skipped: this machine's cargo cache can't build serde offline");
        return;
    };
    // Cargo.lock is written by the first build; commit it with the source.
    worktree(&repo, &dest);

    let report = aura_env::warm(&repo, &dest);
    assert!(report.copied.iter().any(|c| c.rel == Path::new("target")), "{report:?}");
    let (built, fresh, secs) = cargo_build(&dest).expect("the warm workspace builds");
    println!("cold: {cold_built} units in {cold_secs:.1} s; warm workspace: {built} built, {fresh} reused, {secs:.1} s");
    // Only the project's own crate: its files are new to this checkout.
    assert_eq!(built, 1, "everything but the project itself is reused");
    assert!(fresh >= cold_built - 1);
    assert!(secs < cold_secs, "warm {secs:.1} s vs cold {cold_secs:.1} s");
}

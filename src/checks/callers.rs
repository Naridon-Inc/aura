//! Finding the files that mention a name, and reading them.
//!
//! `git grep -w -F` narrows the repo to the files that contain one of the
//! changed names as a whole word; only those are parsed. It reads the working
//! tree (untracked files too), skips what `.gitignore` skips, and is the
//! fastest word search a repo already has. Everything here is bounded by a
//! deadline and a file cap, and says when it stopped early.

use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::syntax::{analyze, Analysis, Lang};

/// Biggest file the scan reads; generated bundles past this are skipped.
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

pub const SOURCE_GLOBS: &[&str] = &[
    "*.rs", "*.ts", "*.tsx", "*.mts", "*.cts", "*.js", "*.jsx", "*.mjs", "*.cjs", "*.py",
];

const EXCLUDES: &[&str] = &[
    ":(exclude,glob)**/node_modules/**",
    ":(exclude,glob)**/target/**",
    ":(exclude,glob)**/dist/**",
    ":(exclude,glob)**/build/**",
    ":(exclude,glob)**/.venv/**",
    ":(exclude,glob).aura/**",
];

pub struct Scanned {
    /// Path from the repo root, with `/` separators.
    pub rel: String,
    pub lang: Lang,
    pub analysis: Analysis,
}

#[derive(Default)]
pub struct Scan {
    pub files: Vec<Scanned>,
    /// The scan stopped before reading every file that mentions a name.
    pub truncated: bool,
    /// How many files mentioned a name at all.
    pub mentioned: usize,
}

/// Files under `root` that contain any of `names` as a whole word, paths
/// from the root. `None` when git couldn't answer in time.
pub fn grep(root: &Path, names: &HashSet<String>, deadline: Instant) -> Option<Vec<String>> {
    if names.is_empty() {
        return Some(Vec::new());
    }
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(root);
    cmd.args(["-c", "core.quotepath=off", "grep", "-l", "-z", "-w", "-F", "-I", "--untracked"]);
    let mut sorted: Vec<&String> = names.iter().collect();
    sorted.sort();
    for n in sorted {
        cmd.arg("-e").arg(n);
    }
    cmd.arg("--");
    cmd.args(SOURCE_GLOBS);
    cmd.args(EXCLUDES);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    let wait = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1));
    let Ok(buf) = rx.recv_timeout(wait) else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    let _ = child.wait();
    Some(
        buf.split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect(),
    )
}

/// Parse every file that mentions one of `names`, except those in `skip`.
/// `want` sees each file's text first and can turn it down without a parse.
pub fn scan(
    root: &Path,
    names: &HashSet<String>,
    skip: &HashSet<String>,
    deadline: Instant,
    max_files: usize,
    want: &dyn Fn(&str, &str) -> bool,
) -> Scan {
    let mut scan = Scan::default();
    let Some(mut hits) = grep(root, names, deadline) else {
        scan.truncated = true;
        return scan;
    };
    hits.retain(|h| !skip.contains(h) && Lang::of(h).is_some());
    scan.mentioned = hits.len();
    // Nearer files first: callers of a function usually sit beside it.
    hits.sort_by_key(|h| (h.matches('/').count(), h.clone()));
    for rel in hits {
        if Instant::now() >= deadline || scan.files.len() >= max_files {
            scan.truncated = true;
            break;
        }
        let path = root.join(&rel);
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        if meta.len() > MAX_FILE_BYTES {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        if !want(&rel, &text) {
            continue;
        }
        let Some(lang) = Lang::of(&rel) else { continue };
        if let Some(analysis) = analyze(&text, lang, Some(names)) {
            scan.files.push(Scanned { rel, lang, analysis });
        }
    }
    scan
}

/// The name a module is reached by: `src/auth.rs` → `auth`,
/// `src/auth/mod.rs` → `auth`, `pkg/__init__.py` → `pkg`, `ui/index.ts` → `ui`.
pub fn stem(rel: &str) -> String {
    let mut parts: Vec<&str> = rel.split('/').collect();
    let file = parts.pop().unwrap_or("");
    let base = file.split('.').next().unwrap_or(file);
    if matches!(base, "mod" | "index" | "__init__") {
        return parts.last().copied().unwrap_or(base).to_string();
    }
    base.to_string()
}

/// For a Rust file, the crate it belongs to: the directory holding the
/// nearest `Cargo.toml` (from the repo root) and the name other crates
/// `use` it by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Crate {
    pub dir: String,
    pub name: String,
}

pub fn crate_of(root: &Path, rel: &str) -> Option<Crate> {
    let mut dir = PathBuf::from(rel);
    while dir.pop() {
        let manifest = root.join(&dir).join("Cargo.toml");
        let Ok(text) = std::fs::read_to_string(&manifest) else {
            if dir.as_os_str().is_empty() {
                break;
            }
            continue;
        };
        let name = crate_name(&text).unwrap_or_default();
        let dir = dir.to_string_lossy().replace('\\', "/");
        // Integration tests, examples and benches are crates of their own
        // that only see the library's public items.
        let inside = if dir.is_empty() { rel } else { rel.strip_prefix(&format!("{dir}/")).unwrap_or(rel) };
        let dir = match inside.split('/').next() {
            Some(own @ ("tests" | "examples" | "benches")) if inside.contains('/') => {
                if dir.is_empty() { own.to_string() } else { format!("{dir}/{own}") }
            }
            _ => dir,
        };
        return Some(Crate { dir, name });
    }
    None
}

/// `[lib] name`, else `[package] name` with dashes made underscores.
fn crate_name(manifest: &str) -> Option<String> {
    let doc: toml_edit::DocumentMut = manifest.parse().ok()?;
    let lib = doc.get("lib").and_then(|l| l.get("name")).and_then(|n| n.as_str());
    let package = doc.get("package").and_then(|p| p.get("name")).and_then(|n| n.as_str());
    lib.or(package).map(|n| n.replace('-', "_"))
}

/// Is `rel` a crate root (`lib.rs`, `main.rs`, a `src/bin` file)?
pub fn is_crate_root(rel: &str) -> bool {
    rel.ends_with("/lib.rs") || rel.ends_with("/main.rs") || rel == "lib.rs" || rel == "main.rs" || rel.contains("/bin/")
}

/// The directory a module's own submodules live in: `src/auth.rs` and
/// `src/auth/mod.rs` both own `src/auth/`.
pub fn module_dir(rel: &str) -> String {
    let (dir, file) = rel.rsplit_once('/').unwrap_or(("", rel));
    let base = file.split('.').next().unwrap_or(file);
    if matches!(base, "mod" | "index" | "__init__" | "lib" | "main") {
        return dir.to_string();
    }
    if dir.is_empty() { base.to_string() } else { format!("{dir}/{base}") }
}

/// True when `word` appears in `text` with no identifier character on
/// either side.
pub fn has_word(text: &str, word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let bytes = text.as_bytes();
    let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut from = 0;
    while let Some(at) = text[from..].find(word) {
        let start = from + at;
        let end = start + word.len();
        let before_ok = start == 0 || !ident(bytes[start - 1]);
        let after_ok = end >= bytes.len() || !ident(bytes[end]);
        if before_ok && after_ok {
            return true;
        }
        from = start + 1;
        while from < text.len() && !text.is_char_boundary(from) {
            from += 1;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let ok = Command::new("git").arg("init").arg("-q").arg(dir.path()).status().unwrap();
        assert!(ok.success());
        dir
    }

    #[test]
    fn stems_follow_how_modules_are_named() {
        assert_eq!(stem("src/auth.rs"), "auth");
        assert_eq!(stem("src/auth/mod.rs"), "auth");
        assert_eq!(stem("pkg/__init__.py"), "pkg");
        assert_eq!(stem("web/ui/index.ts"), "ui");
        assert_eq!(stem("auth.test.ts"), "auth");
        assert_eq!(module_dir("src/auth.rs"), "src/auth");
        assert_eq!(module_dir("src/auth/mod.rs"), "src/auth");
        assert_eq!(module_dir("src/lib.rs"), "src");
    }

    #[test]
    fn words_need_edges() {
        assert!(has_word("use crate::auth::login;", "auth"));
        assert!(!has_word("use crate::author;", "auth"));
        assert!(has_word("auth", "auth"));
        assert!(!has_word("", "auth"));
        assert!(has_word("é auth é", "auth"));
    }

    #[test]
    fn grep_finds_untracked_files_and_skips_ignored_ones() {
        let dir = repo();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::write(root.join("src/a.rs"), "fn x() { login(1); }\n").unwrap();
        std::fs::write(root.join("src/b.rs"), "fn y() { logins(1); }\n").unwrap();
        std::fs::write(root.join("target/c.rs"), "fn z() { login(1); }\n").unwrap();
        std::fs::write(root.join("notes.txt"), "login\n").unwrap();
        let names: HashSet<String> = ["login".to_string()].into();
        let hits = grep(root, &names, Instant::now() + Duration::from_secs(5)).unwrap();
        assert_eq!(hits, vec!["src/a.rs".to_string()]);

        let scan = scan(root, &names, &HashSet::new(), Instant::now() + Duration::from_secs(5), 10, &|_, _| true);
        assert_eq!(scan.files.len(), 1);
        assert_eq!(scan.files[0].analysis.calls.len(), 1);
        assert!(!scan.truncated);
    }

    #[test]
    fn a_spent_deadline_says_it_stopped() {
        let dir = repo();
        std::fs::write(dir.path().join("a.py"), "login()\n").unwrap();
        let names: HashSet<String> = ["login".to_string()].into();
        let scan = scan(dir.path(), &names, &HashSet::new(), Instant::now(), 10, &|_, _| true);
        assert!(scan.truncated);
    }

    #[test]
    fn crates_are_found_by_their_manifest() {
        let dir = repo();
        let root = dir.path();
        std::fs::create_dir_all(root.join("core/src")).unwrap();
        std::fs::write(root.join("core/Cargo.toml"), "[package]\nname = \"my-core\"\n").unwrap();
        let c = crate_of(root, "core/src/auth.rs").unwrap();
        assert_eq!(c, Crate { dir: "core".into(), name: "my_core".into() });
        assert!(crate_of(root, "loose.rs").is_none());
        assert_eq!(crate_of(root, "core/tests/auth.rs").unwrap().dir, "core/tests");
        assert!(is_crate_root("core/src/lib.rs"));
        assert!(!is_crate_root("core/src/auth.rs"));
    }
}

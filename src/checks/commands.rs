//! Turning chosen tests into the commands the repo's own runners take.
//!
//! Rust tests run through `cargo test` in their crate, Python ones through
//! pytest, TypeScript and JavaScript ones through vitest or jest when the
//! package uses them and through `bun test` otherwise. Nothing is installed
//! or downloaded: a runner that isn't there is reported, not fetched.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::callers;
use super::select::TestId;
use super::syntax::Lang;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub enum Runner {
    Cargo,
    Pytest,
    Bun,
    Vitest,
    Jest,
}

impl Runner {
    pub fn label(self) -> &'static str {
        match self {
            Runner::Cargo => "cargo test",
            Runner::Pytest => "pytest",
            Runner::Bun => "bun test",
            Runner::Vitest => "vitest",
            Runner::Jest => "jest",
        }
    }

    /// Builds before it runs, so it takes the one heavy lane.
    pub fn heavy(self) -> bool {
        self == Runner::Cargo
    }
}

#[derive(Clone, Debug)]
pub struct Spec {
    pub runner: Runner,
    pub cwd: PathBuf,
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub tests: Vec<TestId>,
}

/// Why a group of tests couldn't be given a command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unrunnable {
    pub tests: Vec<TestId>,
    pub reason: String,
}

pub fn specs(root: &Path, tests: &BTreeSet<TestId>) -> (Vec<Spec>, Vec<Unrunnable>) {
    let mut cargo: BTreeMap<String, Vec<TestId>> = BTreeMap::new();
    let mut python: Vec<TestId> = Vec::new();
    let mut script: BTreeMap<String, Vec<TestId>> = BTreeMap::new();
    let mut lost = Vec::new();
    for t in tests {
        match t.lang() {
            Some(Lang::Rust) => match callers::crate_of(root, &t.rel) {
                Some(_) => cargo.entry(manifest_dir(root, &t.rel)).or_default().push(t.clone()),
                None => lost.push(Unrunnable { tests: vec![t.clone()], reason: "it isn't inside a Cargo package".into() }),
            },
            Some(Lang::Python) => python.push(t.clone()),
            Some(_) => script.entry(package_dir(root, &t.rel)).or_default().push(t.clone()),
            None => {}
        }
    }
    let mut out = Vec::new();
    for (dir, tests) in cargo {
        out.push(cargo_spec(root, &dir, tests));
    }
    if !python.is_empty() {
        out.push(pytest_spec(root, python));
    }
    for (dir, tests) in script {
        match script_spec(root, &dir, tests.clone()) {
            Ok(spec) => out.push(spec),
            Err(reason) => lost.push(Unrunnable { tests, reason }),
        }
    }
    (out, lost)
}

/// The directory of the nearest `Cargo.toml` above a file.
fn manifest_dir(root: &Path, rel: &str) -> String {
    let mut dir = PathBuf::from(rel);
    while dir.pop() {
        if root.join(&dir).join("Cargo.toml").is_file() {
            return dir.to_string_lossy().into_owned();
        }
        if dir.as_os_str().is_empty() {
            break;
        }
    }
    String::new()
}

fn cargo_spec(root: &Path, dir: &str, tests: Vec<TestId>) -> Spec {
    let base = root.join(dir);
    let mut targets: BTreeSet<String> = BTreeSet::new();
    for t in &tests {
        let inside = if dir.is_empty() { t.rel.as_str() } else { t.rel.strip_prefix(&format!("{dir}/")).unwrap_or(&t.rel) };
        let parts: Vec<&str> = inside.split('/').collect();
        match parts.as_slice() {
            ["tests", file] => {
                targets.insert(format!("--test={}", file.trim_end_matches(".rs")));
            }
            ["tests", sub, ..] => {
                // `tests/common/mod.rs` style helpers belong to every test file;
                // `tests/name/main.rs` is the test `name`.
                targets.insert(format!("--test={sub}"));
            }
            ["src", "main.rs"] => {
                targets.insert("--bins".into());
            }
            ["src", "bin", ..] => {
                targets.insert("--bins".into());
            }
            ["src", rest @ ..] => {
                let top = rest.first().map(|f| f.trim_end_matches(".rs")).unwrap_or("");
                let lib = std::fs::read_to_string(base.join("src/lib.rs")).unwrap_or_default();
                let in_lib = rest == ["lib.rs"] || callers::has_word(&lib, top) && lib.contains("mod ");
                let has_main = base.join("src/main.rs").is_file();
                if in_lib || !has_main {
                    targets.insert("--lib".into());
                } else {
                    targets.insert("--bins".into());
                }
            }
            _ => {
                targets.insert("--tests".into());
            }
        }
    }
    let mut args: Vec<String> = vec!["test".into(), "--color=never".into(), "--no-fail-fast".into()];
    args.push(format!("--manifest-path={}", base.join("Cargo.toml").display()));
    args.extend(targets);
    args.push("--".into());
    let names: BTreeSet<&str> = tests.iter().map(|t| t.name.as_str()).collect();
    args.extend(names.into_iter().map(String::from));
    // `CARGO_BUILD_JOBS` is the repo's own when set; see `exec::run`.
    let env = vec![("CARGO_TERM_COLOR".into(), "never".into())];
    Spec { runner: Runner::Cargo, cwd: base, program: "cargo".into(), args, env, tests }
}

fn pytest_spec(root: &Path, tests: Vec<TestId>) -> Spec {
    let python = [".venv/bin/python", "venv/bin/python", ".env/bin/python"]
        .iter()
        .map(|p| root.join(p))
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "python3".into());
    let mut args: Vec<String> = ["-m", "pytest", "-q", "-rA", "-p", "no:cacheprovider", "--color=no"].map(String::from).to_vec();
    for t in &tests {
        args.push(node_id(t));
    }
    let env = vec![("PYTHONDONTWRITEBYTECODE".into(), "1".into())];
    Spec { runner: Runner::Pytest, cwd: root.to_path_buf(), program: python, args, env, tests }
}

/// `tests/test_a.py::TestA::test_x`
pub fn node_id(t: &TestId) -> String {
    match &t.container {
        Some(c) => format!("{}::{}::{}", t.rel, c, t.name),
        None => format!("{}::{}", t.rel, t.name),
    }
}

/// The nearest directory with a `package.json`, else the repo root.
fn package_dir(root: &Path, rel: &str) -> String {
    let mut dir = PathBuf::from(rel);
    while dir.pop() {
        if root.join(&dir).join("package.json").is_file() {
            return dir.to_string_lossy().into_owned();
        }
        if dir.as_os_str().is_empty() {
            break;
        }
    }
    String::new()
}

fn script_spec(root: &Path, dir: &str, tests: Vec<TestId>) -> Result<Spec, String> {
    let base = root.join(dir);
    let manifest = std::fs::read_to_string(base.join("package.json")).unwrap_or_default();
    let uses = |pkg: &str| {
        serde_json::from_str::<serde_json::Value>(&manifest).ok().is_some_and(|v| {
            ["devDependencies", "dependencies"].iter().any(|k| v.get(k).and_then(|d| d.get(pkg)).is_some())
        })
    };
    let local_bin = |name: &str| {
        [base.join("node_modules/.bin").join(name), root.join("node_modules/.bin").join(name)].into_iter().find(|p| p.is_file())
    };
    let files: BTreeSet<String> = tests
        .iter()
        .map(|t| if dir.is_empty() { t.rel.clone() } else { t.rel.strip_prefix(&format!("{dir}/")).unwrap_or(&t.rel).to_string() })
        .collect();
    let pattern = title_pattern(&tests);
    let (runner, program, mut args) = if uses("vitest") {
        let bin = local_bin("vitest").ok_or("the package uses vitest but node_modules/.bin/vitest isn't installed")?;
        (Runner::Vitest, bin, vec!["run".to_string(), "--reporter=json".into()])
    } else if uses("jest") {
        let bin = local_bin("jest").ok_or("the package uses jest but node_modules/.bin/jest isn't installed")?;
        (Runner::Jest, bin, vec!["--json".to_string(), "--colors=false".into()])
    } else {
        let bun = which("bun").ok_or("no test runner was found (no vitest or jest in package.json, and no bun)")?;
        (Runner::Bun, bun, vec!["test".to_string()])
    };
    for f in &files {
        // A leading `./` makes every runner treat it as a path, not a filter.
        args.push(if f.starts_with('.') || f.starts_with('/') { f.clone() } else { format!("./{f}") });
    }
    args.push("-t".into());
    args.push(pattern);
    Ok(Spec { runner, cwd: base, program: program.to_string_lossy().into_owned(), args, env: vec![("NO_COLOR".into(), "1".into()), ("FORCE_COLOR".into(), "0".into())], tests })
}

/// A regex matching exactly the chosen titles (each runner matches it
/// against the full name, so it isn't anchored).
fn title_pattern(tests: &[TestId]) -> String {
    let titles: BTreeSet<String> = tests.iter().map(|t| regex::escape(&t.name)).collect();
    titles.into_iter().collect::<Vec<_>>().join("|")
}

pub fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(name)).find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(rel: &str, name: &str, container: Option<&str>) -> TestId {
        TestId { rel: rel.into(), name: name.into(), container: container.map(String::from) }
    }

    #[test]
    fn rust_tests_run_in_their_crate_with_their_targets() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("core/src")).unwrap();
        std::fs::create_dir_all(root.join("core/tests")).unwrap();
        std::fs::write(root.join("core/Cargo.toml"), "[package]\nname = \"core\"\n").unwrap();
        std::fs::write(root.join("core/src/lib.rs"), "pub mod auth;\n").unwrap();
        let tests: BTreeSet<TestId> =
            [id("core/src/auth.rs", "logs_in", Some("tests")), id("core/tests/api.rs", "handles", None)].into();
        let (specs, lost) = specs(root, &tests);
        assert!(lost.is_empty());
        assert_eq!(specs.len(), 1);
        let s = &specs[0];
        assert_eq!(s.runner, Runner::Cargo);
        assert_eq!(s.cwd, root.join("core"));
        assert!(s.args.contains(&"--lib".to_string()) && s.args.contains(&"--test=api".to_string()), "{:?}", s.args);
        let after: Vec<&String> = s.args.iter().skip_while(|a| *a != "--").skip(1).collect();
        assert_eq!(after, vec!["handles", "logs_in"]);
    }

    #[test]
    fn python_tests_are_node_ids() {
        let dir = tempfile::tempdir().unwrap();
        let tests: BTreeSet<TestId> = [id("tests/test_a.py", "test_x", Some("TestA")), id("tests/test_b.py", "test_y", None)].into();
        let (specs, _) = specs(dir.path(), &tests);
        assert_eq!(specs[0].runner, Runner::Pytest);
        assert!(specs[0].args.ends_with(&["tests/test_a.py::TestA::test_x".to_string(), "tests/test_b.py::test_y".to_string()]));
    }

    #[test]
    fn script_runner_follows_the_package() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("web/node_modules/.bin")).unwrap();
        std::fs::write(root.join("web/package.json"), r#"{"devDependencies":{"vitest":"1"}}"#).unwrap();
        let tests: BTreeSet<TestId> = [id("web/a.test.ts", "adds (1+1)", None)].into();
        let (specs, lost) = specs(root, &tests);
        assert!(specs.is_empty());
        assert!(lost[0].reason.contains("vitest isn't installed"), "{lost:?}");

        std::fs::write(root.join("web/node_modules/.bin/vitest"), "").unwrap();
        let (specs, _) = super::specs(root, &tests);
        assert_eq!(specs[0].runner, Runner::Vitest);
        assert_eq!(specs[0].cwd, root.join("web"));
        assert!(specs[0].args.contains(&"./a.test.ts".to_string()));
        assert_eq!(specs[0].args.last().unwrap(), r"adds \(1\+1\)");
    }
}

//! The meaning-edit tools over a real `aura mcp` session: read a definition,
//! replace it, rewind it from the snapshot the edit took, rename it across
//! files — and the bookkeeping a normal edit leaves behind.
#![cfg(target_os = "macos")]

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

struct Server {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next: u64,
}

impl Server {
    fn start(repo: &Path, home: &Path) -> Server {
        let mut child = Command::new(env!("CARGO_BIN_EXE_aura"))
            .arg("mcp")
            .current_dir(repo)
            .env("HOME", home)
            .env("AURA_RESIDENT", "0")
            .env("AURA_NO_DAEMON", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("AURA_AGENT")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in out.lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut s = Server { child, stdin, lines, next: 1 };
        let init = s.request(
            "initialize",
            json!({ "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": { "name": "claude-code", "version": "0" } }),
        );
        assert!(init.get("result").is_some(), "{init}");
        writeln!(s.stdin, r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#).unwrap();
        s
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        writeln!(self.stdin, "{}", json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })).unwrap();
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = self.lines.recv_timeout(left).unwrap_or_else(|e| panic!("no reply to {method}: {e}"));
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            if v["id"] == id {
                return v;
            }
        }
    }

    /// `(text, is_error)` of a `tools/call`.
    fn call(&mut self, tool: &str, args: Value) -> (String, bool) {
        let reply = self.request("tools/call", json!({ "name": tool, "arguments": args }));
        let result = &reply["result"];
        let text = result["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{reply}")).to_string();
        (text, result["isError"] == true)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const UTIL_COMMITTED: &str = "pub fn greet(name: &str) -> String {\n    format!(\"hello {name}\")\n}\n\npub fn shout(name: &str) -> String {\n    // greet is reused here\n    greet(name).to_uppercase()\n}\n";
const MAIN_RS: &str = "mod util;\nuse util::greet;\n\nfn main() {\n    let label = \"greet\";\n    println!(\"{label}: {}\", greet(\"you\"));\n    println!(\"{}\", util::shout(\"you\"));\n}\n";

fn git(repo: &Path, args: &[&str]) {
    let out = Command::new("git").args(args).current_dir(repo).env("GIT_CONFIG_NOSYSTEM", "1").output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn intent_rows(repo: &Path) -> Vec<Value> {
    std::fs::read_to_string(repo.join(".aura/intent_log.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn wait_for_rows(repo: &Path, want: impl Fn(&[Value]) -> bool) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let rows = intent_rows(repo);
        if want(&rows) || Instant::now() > deadline {
            return rows;
        }
        std::thread::park_timeout(Duration::from_millis(200));
    }
}

#[test]
fn read_edit_rewind_and_rename_over_a_real_session() {
    let base = tempfile::tempdir().unwrap();
    let home = base.path().join("home");
    let repo = base.path().join("repo");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/util.rs"), UTIL_COMMITTED).unwrap();
    std::fs::write(repo.join("src/main.rs"), MAIN_RS).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["-c", "user.name=t", "-c", "user.email=t@t", "add", "-A"]);
    git(&repo, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "init"]);
    // An uncommitted change: what the snapshot holds and git does not.
    let before_edit = UTIL_COMMITTED.replace("hello {name}", "hi {name}");
    std::fs::write(repo.join("src/util.rs"), &before_edit).unwrap();

    let mut s = Server::start(&repo, &home);
    let list = s.request("tools/list", json!({}));
    let names: Vec<&str> = list["result"]["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
    for tool in ["aura_symbol_source", "aura_edit_symbol", "aura_rename_symbol"] {
        assert!(names.contains(&tool), "{tool} not listed");
    }

    // Read.
    let (text, err) = s.call("aura_symbol_source", json!({ "file": "src/util.rs", "symbol": "greet" }));
    assert!(!err, "{text}");
    assert!(text.contains("lines: 1-3") && text.contains("format!(\"hi {name}\")"), "{text}");
    let hash = text.lines().find_map(|l| l.strip_prefix("hash: ")).unwrap().to_string();

    // Replace.
    let new_source = "pub fn greet(name: &str) -> String {\n    let name = name.trim();\n    format!(\"welcome {name}\")\n}";
    let (text, err) = s.call(
        "aura_edit_symbol",
        json!({ "file": "src/util.rs", "symbol": "greet", "new_source": new_source, "why": "a warmer greeting", "expect_hash": hash }),
    );
    assert!(!err, "{text}");
    assert!(text.starts_with("replaced `greet` in src/util.rs, 3 → 4 lines"), "{text}");
    let util = std::fs::read_to_string(repo.join("src/util.rs")).unwrap();
    assert!(util.starts_with("pub fn greet(name: &str) -> String {\n    let name = name.trim();\n    format!(\"welcome {name}\")\n}\n\npub fn shout"), "{util}");
    let snapshots = std::fs::read_dir(repo.join(".aura/snapshots")).map(|d| d.count()).unwrap_or(0);
    assert!(snapshots >= 1, "the edit took a pre-edit snapshot");

    // A stale hash is refused with what is there now.
    let (text, err) = s.call(
        "aura_edit_symbol",
        json!({ "file": "src/util.rs", "symbol": "greet", "new_source": "pub fn greet() {}", "why": "x", "expect_hash": hash }),
    );
    assert!(err && text.contains("welcome {name}"), "{text}");

    // Bookkeeping: the hook-shaped intent row, carrying the stated why.
    let rows = wait_for_rows(&repo, |r| r.iter().any(|v| v["tool"] == "aura_edit_symbol"));
    let row = rows.iter().find(|v| v["tool"] == "aura_edit_symbol").unwrap_or_else(|| panic!("no intent row: {rows:?}"));
    assert_eq!(row["intent"], "a warmer greeting", "{row}");
    assert_eq!(row["file"], "src/util.rs", "{row}");
    assert_eq!(row["change"], "Claude aura_edit_symbol on src/util.rs", "{row}");
    let radar = std::fs::read_to_string(repo.join(".aura/awareness/events.jsonl")).unwrap_or_default();
    assert!(radar.lines().any(|l| l.contains("src/util.rs") && l.contains("greet")), "radar: {radar}");

    // Rewind the one function from the edit's snapshot — the uncommitted
    // "hi", not git's "hello".
    let (text, err) = s.call("aura_rewind", json!({ "identifier": "greet", "file_path": "src/util.rs" }));
    assert!(!err, "{text}");
    assert_eq!(std::fs::read_to_string(repo.join("src/util.rs")).unwrap(), before_edit, "{text}");

    // Rename: a dry run lists every place and writes nothing.
    let (text, err) = s.call("aura_rename_symbol", json!({ "file": "src/util.rs", "symbol": "greet", "new_name": "welcome" }));
    assert!(!err, "{text}");
    assert!(text.contains("src/util.rs:1") && text.contains("src/util.rs:7") && text.contains("src/main.rs:2") && text.contains("src/main.rs:6"), "{text}");
    assert_eq!(std::fs::read_to_string(repo.join("src/main.rs")).unwrap(), MAIN_RS);

    let (text, err) = s.call(
        "aura_rename_symbol",
        json!({ "file": "src/util.rs", "symbol": "greet", "new_name": "welcome", "dry_run": false, "why": "the greeting is a welcome now" }),
    );
    assert!(!err, "{text}");
    let main = std::fs::read_to_string(repo.join("src/main.rs")).unwrap();
    assert!(main.contains("use util::welcome;") && main.contains("welcome(\"you\")"), "{main}");
    assert!(main.contains("let label = \"greet\";"), "string untouched: {main}");
    let util = std::fs::read_to_string(repo.join("src/util.rs")).unwrap();
    assert!(util.contains("pub fn welcome(name: &str)") && util.contains("welcome(name).to_uppercase()"), "{util}");
    assert!(util.contains("// greet is reused here"), "comment untouched: {util}");

    let rows = wait_for_rows(&repo, |r| r.iter().filter(|v| v["tool"] == "aura_rename_symbol").count() >= 2);
    let renamed: Vec<&Value> = rows.iter().filter(|v| v["tool"] == "aura_rename_symbol").collect();
    assert_eq!(renamed.len(), 2, "one row per file: {rows:?}");
    assert!(renamed.iter().all(|v| v["intent"] == "the greeting is a welcome now"), "{renamed:?}");
}

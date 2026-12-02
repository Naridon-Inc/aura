//! Which logged text Aura may send again.
//!
//! Versions up to 0.20.11 logged prompts, replies and commands as though they
//! were reasons, and most of those rows say nothing about where their text
//! came from. Old text can't be sorted by looking at it, so the question is
//! turned round: the writers that no longer copy such text mark what they
//! write, and a route that sends stored text sends only marked rows. An
//! unmarked row stays where it is and is not sent.
//!
//! The mark is a digest of the text. The app's "merge reasons" pastes an older
//! row's words into a newer row, and a plain flag would have carried them out.
//!
//! The mark says which writer wrote a row. It is not a signature, and it
//! can't promise that a reason somebody stated quotes nothing private.

use serde_json::Value;
use sha2::{Digest, Sha256};

/// The field a marked row carries.
pub const FIELD: &str = "text_policy";

const VERSION: &str = "1";

/// How labels end when nobody stated a reason.
const NO_REASON: &str = "; no reason was stated";

/// Openings only older writers used, each followed by text they had copied.
const COPIED: [&str; 8] = [
    "asked: ",
    "user prompt: ",
    "agent turn complete: ",
    "[Gemini CLI]",
    "[MCP Standard Protocol]",
    "[Scraped from Claude JSONL]",
    "[Scraped from OpenCode Transcript]",
    "[From intent log",
];

/// Tools whose "running/ran … on …" label names a file. For any other tool
/// older apps put the command there.
const FILE_TOOLS: [&str; 6] = ["write", "edit", "create", "multiedit", "notebookedit", "read"];

/// Mark `row` as text that may be sent. Call it once the row's text is final.
/// A row in a shape only older writers produced is left unmarked, because an
/// older app or proxy can hand its text to this binary.
pub fn stamp(row: &mut Value) {
    let mark = (!is_old_shape(row)).then(|| seal(row));
    let Some(fields) = row.as_object_mut() else { return };
    match mark {
        Some(mark) => fields.insert(FIELD.to_string(), Value::String(mark)),
        None => fields.remove(FIELD),
    };
}

/// Whether a route may send this row's text.
pub fn may_send(row: &Value) -> bool {
    row.get(FIELD).and_then(Value::as_str).is_some_and(|mark| mark == seal(row)) && !is_old_shape(row)
}

/// The row's reason, when there is one and it may be sent.
pub fn sendable_intent(row: &Value) -> Option<&str> {
    let said = field(row, "intent").trim();
    (!said.is_empty() && may_send(row)).then_some(said)
}

/// Whether `text` opens the way only copied text did.
pub fn is_copied(text: &str) -> bool {
    let text = text.trim_start();
    COPIED.iter().any(|opening| text.starts_with(opening))
}

fn seal(row: &Value) -> String {
    let mut digest = Sha256::new();
    digest.update(field(row, "intent").as_bytes());
    digest.update([0u8]);
    digest.update(field(row, "change").as_bytes());
    format!("{VERSION}:{}", hex::encode(digest.finalize()))
}

fn field<'a>(row: &'a Value, key: &str) -> &'a str {
    row.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn is_old_shape(row: &Value) -> bool {
    let source = field(row, "source");
    if matches!(source, "agent_prompt" | "session_prompt") {
        return true;
    }
    let intent = field(row, "intent").trim();
    if source == "import"
        && field(row, "kind") == "prompt"
        && intent != crate::import_history::IMPORTED_PROMPT_TEXT
    {
        return true;
    }
    // The proxy's turn row was the prompt until it became this one label.
    if (source == "acp_proxy" || field(row, "tool") == "acp-proxy")
        && !(intent.contains(" file(s) over ACP") && intent.ends_with(NO_REASON))
    {
        return true;
    }
    [intent, field(row, "change").trim()].into_iter().any(|text| is_old_text(row, text))
}

fn is_old_text(row: &Value, text: &str) -> bool {
    if is_copied(text) {
        return true;
    }
    if let Some(dispatched) = text.strip_prefix("Manager dispatch: ") {
        return !(dispatched.starts_with("task ") && dispatched.ends_with(NO_REASON));
    }
    let tool = row.get("tool").and_then(Value::as_str);
    if crate::hook_label::without_command(text, tool) != text {
        return true;
    }
    if field(row, "source") != "hook_auto" {
        return false;
    }
    let Some(rest) = text.strip_prefix("running ").or_else(|| text.strip_prefix("ran ")) else {
        return false;
    };
    let Some((named, _)) = rest.split_once(" on ") else { return false };
    // The listener names one tool and passes it as `--tool`; "ran the
    // migration on staging" is somebody's own sentence.
    let from_listener = named == "tool" || tool == Some(named);
    from_listener && !FILE_TOOLS.contains(&named.to_lowercase().as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn marked(mut row: Value) -> Value {
        stamp(&mut row);
        row
    }

    #[test]
    fn a_marked_reason_may_be_sent_and_an_unmarked_one_may_not() {
        let row = json!({"intent": "Retry with backoff", "source": "hook_auto"});
        assert!(!may_send(&row), "older versions left no mark");
        assert_eq!(sendable_intent(&row), None);
        let row = marked(row);
        assert_eq!(sendable_intent(&row), Some("Retry with backoff"));
    }

    #[test]
    fn text_changed_after_marking_is_held_and_restoring_it_releases_it() {
        let row = marked(json!({"intent": "Retry with backoff", "change": "Claude Edit on net.rs"}));

        let mut merged = row.clone();
        merged["intent"] = json!("Retry with backoff\nFAKE7731 what I typed");
        assert!(!may_send(&merged), "merged-in words were never marked");
        merged["intent"] = row["intent"].clone();
        assert!(may_send(&merged), "undoing the merge puts the marked words back");

        let mut relabelled = row.clone();
        relabelled["change"] = json!("FAKE7731");
        assert!(!may_send(&relabelled));

        let mut attributed = row;
        attributed["changeset"] = json!({"files": ["a.rs"], "source": "agent_prompt"});
        assert!(may_send(&attributed), "attributing files changes no words");
    }

    #[test]
    fn what_older_writers_copied_is_never_marked() {
        for row in [
            json!({"intent": "asked: FAKE7731"}),
            json!({"intent": "a reason", "change": "user prompt: FAKE7731"}),
            json!({"intent": "agent turn complete: FAKE7731"}),
            json!({"intent": "[Gemini CLI] FAKE7731"}),
            json!({"intent": "[Scraped from Claude JSONL] FAKE7731"}),
            json!({"intent": "Manager dispatch: FAKE7731"}),
            json!({"intent": "FAKE7731", "source": "agent_prompt"}),
            json!({"intent": "FAKE7731", "source": "import", "kind": "prompt"}),
            json!({"intent": "FAKE7731", "source": "acp_proxy", "tool": "acp-proxy"}),
            json!({"intent": "gemini edited 2 file(s) over ACP", "source": "acp_proxy"}),
            json!({"intent": "Gemini Bash: curl FAKE7731"}),
            json!({"intent": "Claude Bash: git push FAKE7731", "tool": "Bash"}),
            json!({"intent": "ran Bash on curl FAKE7731", "source": "hook_auto", "tool": "Bash"}),
            json!({"intent": "running tool on curl FAKE7731", "source": "hook_auto"}),
        ] {
            assert!(!may_send(&marked(row.clone())), "{row}");
        }
    }

    #[test]
    fn todays_labels_and_stated_reasons_are_marked() {
        for row in [
            json!({"intent": "gemini edited 2 file(s) over ACP; no reason was stated", "source": "acp_proxy", "tool": "acp-proxy"}),
            json!({"intent": crate::import_history::IMPORTED_PROMPT_TEXT, "source": "import", "kind": "prompt"}),
            json!({"intent": "Manager dispatch: task 12; no reason was stated"}),
            json!({"intent": "Work from a cloud chat; no reason was stated"}),
            json!({"intent": "user prompt submitted", "source": "hook_auto"}),
            json!({"intent": "agent turn complete", "source": "hook_auto"}),
            json!({"intent": "ran Bash", "source": "hook_auto", "tool": "Bash"}),
            json!({"intent": "ran Edit on main.rs", "source": "hook_auto", "tool": "Edit"}),
            json!({"intent": "ran the migration on staging", "source": "hook_auto"}),
            json!({"intent": "Claude Bash: git push", "tool": "Bash"}),
        ] {
            assert!(may_send(&marked(row.clone())), "{row}");
        }
    }

    #[test]
    fn an_old_shape_is_held_whatever_mark_it_carries() {
        let mut row = json!({"intent": "asked: FAKE7731"});
        row[FIELD] = json!(seal(&row));
        assert!(!may_send(&row));
    }
}

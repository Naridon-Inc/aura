//! Hook scripts from older versions hand `log-intent` the whole shell command.
//!
//! Those scripts stay on disk after an update, and an older app can put them
//! back, so fixing the scripts alone would not keep commands out of the log,
//! which is committed with the repo and can sync to the team. The command is
//! cut to its kind here, before anything is written or sent.

use std::borrow::Cow;

/// The kinds the hook scripts report. Nothing else of a command is kept.
const KINDS: [&str; 12] = [
    "rm",
    "mv",
    "cp",
    "sed -i",
    "npm install",
    "yarn add",
    "bun add",
    "git commit",
    "git reset",
    "git push",
    "git rebase",
    "git merge",
];

/// `text`, with the command of a hook's shell row cut to its kind.
///
/// Such a row reads `<agent> Bash: <command>` (or `Shell`, or `shell`) and
/// carries `--tool`; Gemini's older script sent no tool, so its exact label
/// counts on its own. Any other text is somebody's words and stays whole.
pub fn without_command<'a>(text: &'a str, tool: Option<&str>) -> Cow<'a, str> {
    let Some((label, command)) = text.split_once(": ") else { return Cow::Borrowed(text) };
    let Some((agent, shell)) = label.split_once(' ') else { return Cow::Borrowed(text) };
    let from_hook = label == "Gemini Bash"
        || (tool.is_some() && !agent.contains(char::is_whitespace) && matches!(shell, "Bash" | "Shell" | "shell"));
    if !from_hook {
        return Cow::Borrowed(text);
    }
    let kind = command.lines().find_map(kind_of).unwrap_or("command");
    Cow::Owned(format!("{label}: {kind}"))
}

fn kind_of(line: &str) -> Option<&'static str> {
    KINDS.iter().copied().find(|kind| {
        line.strip_prefix(kind).is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
    })
}

#[cfg(test)]
mod tests {
    use super::without_command;

    #[test]
    fn an_old_script_s_row_keeps_the_kind_and_none_of_the_command() {
        let cases = [
            ("Claude Bash: git push https://u:FAKE7731@host.invalid/r", Some("Bash"), "Claude Bash: git push"),
            ("Cursor Shell: git commit -m FAKE7731", Some("Shell"), "Cursor Shell: git commit"),
            ("Codex shell: TOKEN=FAKE7731\nmv a b", Some("exec_command"), "Codex shell: mv"),
            ("Gemini Bash: sed -i s/FAKE7731/x/ f", None, "Gemini Bash: sed -i"),
            ("Claude Bash: curl -H FAKE7731 host.invalid", Some("Bash"), "Claude Bash: command"),
        ];
        for (given, tool, kept) in cases {
            assert_eq!(without_command(given, tool), kept);
        }
    }

    #[test]
    fn a_new_script_s_row_passes_through_unchanged() {
        for row in ["Claude Bash: git commit", "Codex shell: cp", "Gemini Bash: rm"] {
            assert_eq!(without_command(row, Some("Bash")), row);
        }
    }

    #[test]
    fn a_stated_reason_is_left_whole() {
        for (said, tool) in [
            ("Fix shell: quote paths with spaces", None),
            ("Stop the hook running Bash: it hung", Some("Bash")),
            ("Claude Edit on main.rs", Some("Edit")),
        ] {
            assert_eq!(without_command(said, tool), said);
        }
    }
}

//! Every function body in one source file, found in one pass over it.
//!
//! [`crate::live_sync::extract_function_body`] answers for one name. It splits
//! the whole file into lines, tests every line against every declaration
//! keyword (building a fresh search string each time), and then joins every
//! line from the definition to the end of the file before it looks for the
//! closing brace. That is fine for one name. The callers that matter ask it
//! for every node a file parses into, so the work is the size of the file
//! times the number of functions in it: on this repo's own `mcp.rs` one
//! `aura log-intent` spent most of a second of CPU there, and on `main.rs`
//! tens of seconds, which is how a hook meant to be invisible came to run for
//! minutes on a loaded machine.
//!
//! [`FunctionBodies`] reads the file once: it splits it into lines once and
//! notes, for every name a line declares, the first line that declares it. A
//! body is then a hash lookup and a brace scan over that body alone.
//!
//! The answer is the old one, byte for byte. Callers record and push these
//! bodies, and a rewind compares them against what it recorded before, so a
//! faster path that answered differently would quietly break both. The tests
//! check the two against each other on real source.

use std::collections::HashMap;

use crate::live_sync::{defines_symbol, is_ident_char, DEF_KEYWORDS};

/// One file's text, indexed so any of its function bodies can be cut out
/// without rescanning the file.
pub struct FunctionBodies<'a> {
    source: &'a str,
    lines: Vec<&'a str>,
    /// For every plain identifier some line declares, the first such line.
    first_line: HashMap<&'a str, usize>,
    /// True when the file has no carriage returns. Then the text from a line
    /// to the end of the file is a slice of the source, which is what lets a
    /// body be cut out without joining the rest of the file back together.
    plain: bool,
    /// Where the last `{` in the file is. A definition that starts after it
    /// can have no braced body, so the brace scan can be skipped outright.
    last_open_brace: Option<usize>,
}

impl<'a> FunctionBodies<'a> {
    pub fn new(source: &'a str) -> Self {
        let lines: Vec<&'a str> = source.lines().collect();
        let mut first_line: HashMap<&'a str, usize> = HashMap::new();
        for (i, line) in lines.iter().enumerate() {
            for name in declared_names(line.trim()) {
                first_line.entry(name).or_insert(i);
            }
        }
        Self {
            source,
            lines,
            first_line,
            plain: !source.contains('\r'),
            last_open_brace: source.rfind('{'),
        }
    }

    /// The text of the definition of `name`: exactly what
    /// [`crate::live_sync::extract_function_body`] returns for it.
    pub fn body_of(&self, name: &str) -> Option<String> {
        let start = self.definition_line(name)?;

        let braced = if self.plain {
            let offset = self.lines[start].as_ptr() as usize - self.source.as_ptr() as usize;
            if self.last_open_brace.is_some_and(|at| at >= offset) {
                braced_prefix(&self.source[offset..]).map(str::to_string)
            } else {
                None
            }
        } else {
            let from_start = self.lines[start..].join("\n");
            braced_prefix(&from_start).map(str::to_string)
        };
        if braced.is_some() {
            return braced;
        }

        // No braces closed: an indentation-scoped definition (Python), cut
        // the same way the single-name lookup cuts it.
        let start_indent = self.lines[start].len() - self.lines[start].trim_start().len();
        let mut end_line = start + 1;
        while end_line < self.lines.len() {
            let line = self.lines[end_line];
            if !line.trim().is_empty() {
                let indent = line.len() - line.trim_start().len();
                if indent <= start_indent {
                    break;
                }
            }
            end_line += 1;
        }
        Some(self.lines[start..end_line].join("\n"))
    }

    /// The first line that declares `name`. A name made only of identifier
    /// characters is looked up; anything else (`$store`, a dotted path, an
    /// empty string) is rare enough to test line by line exactly as before.
    fn definition_line(&self, name: &str) -> Option<usize> {
        if is_plain_identifier(name) {
            self.first_line.get(name).copied()
        } else {
            self.lines.iter().position(|line| defines_symbol(line.trim(), name))
        }
    }
}

/// The text up to and including the brace that closes the first block, or
/// `None` when no block closes. The same depth count the single-name lookup
/// keeps, over bytes rather than chars: `{` and `}` are ASCII and never occur
/// inside a multi-byte character, so the offsets are identical.
fn braced_prefix(text: &str) -> Option<&str> {
    let mut depth: i64 = 0;
    let mut found_open = false;
    for (i, b) in text.bytes().enumerate() {
        match b {
            b'{' => {
                found_open = true;
                depth += 1;
            }
            b'}' => {
                depth -= 1;
                if found_open && depth == 0 {
                    return Some(&text[..=i]);
                }
            }
            _ => {}
        }
    }
    None
}

fn is_plain_identifier(name: &str) -> bool {
    !name.is_empty() && name.chars().all(is_ident_char)
}

/// Every plain identifier `trimmed` declares, in the sense of
/// [`defines_symbol`]: a declaration keyword on an identifier boundary, one
/// space, then the name as a whole token.
///
/// `defines_symbol(trimmed, name)` is true for a plain identifier `name`
/// exactly when `name` is in this list. It asks whether `<kw> <name>` occurs
/// with a non-identifier character (or nothing) on either side; because the
/// name is made of identifier characters and is preceded by a space, that is
/// the same as asking whether the longest identifier run after some `<kw> `
/// is `name`.
fn declared_names(trimmed: &str) -> Vec<&str> {
    let mut names = Vec::new();
    if trimmed.starts_with("//") || trimmed.starts_with('*') || trimmed.starts_with('#') {
        return names;
    }
    for kw in DEF_KEYWORDS {
        let mut search_start = 0;
        while let Some(rel) = trimmed[search_start..].find(kw) {
            let p = search_start + rel;
            search_start = p + 1;
            let after_kw = p + kw.len();
            if !trimmed[after_kw..].starts_with(' ') {
                continue;
            }
            let left_ok = trimmed[..p].chars().next_back().map_or(true, |c| !is_ident_char(c));
            if !left_ok {
                continue;
            }
            let name_start = after_kw + 1;
            let name_len: usize = trimmed[name_start..]
                .chars()
                .take_while(|c| is_ident_char(*c))
                .map(char::len_utf8)
                .sum();
            if name_len > 0 {
                names.push(&trimmed[name_start..name_start + name_len]);
            }
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::FunctionBodies;
    use crate::live_sync::extract_function_body;

    /// Every name the slow path is asked about, answered by both paths.
    fn assert_same_for(source: &str, names: &[&str]) {
        let bodies = FunctionBodies::new(source);
        for name in names {
            assert_eq!(
                bodies.body_of(name),
                extract_function_body(source, name),
                "the indexed body of {name:?} differs from the single-name lookup"
            );
        }
    }

    /// Every word in `source`, which is a superset of every name a parser
    /// could hand over for it.
    fn every_word(source: &str) -> Vec<String> {
        let mut words: Vec<String> = source
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter(|w| !w.is_empty())
            .map(str::to_string)
            .collect();
        words.sort();
        words.dedup();
        words
    }

    #[test]
    fn a_prefix_sibling_is_never_mistaken_for_the_name() {
        let src = "fn handle_request() {\n    a();\n}\n\nfn handle() {\n    b();\n}\n";
        assert_same_for(src, &["handle", "handle_request", "hand", "b"]);
        assert_eq!(
            FunctionBodies::new(src).body_of("handle").as_deref(),
            Some("fn handle() {\n    b();\n}")
        );
    }

    #[test]
    fn a_struct_and_its_impl_answer_as_they_always_did() {
        let src = "pub struct Server;\n\nimpl Server {\n    pub fn serve() {\n        loop {}\n    }\n}\n\nstruct Plain {\n    a: u8,\n}\n";
        assert_same_for(src, &["Server", "serve", "Plain", "a"]);
    }

    #[test]
    fn comments_strings_and_keywords_inside_words_do_not_declare() {
        let src = "// fn ghost() {}\n/* x */\n * fn star() {}\n# def hashed():\nlet s = \"fn quoted() {}\";\nconst myfn_x = 1;\nfn real() { 1 }\nconst fnord = { 2 };\n";
        assert_same_for(src, &["ghost", "star", "hashed", "quoted", "real", "myfn_x", "fnord", "s", "x"]);
    }

    #[test]
    fn python_definitions_are_cut_by_indentation() {
        let src = "class Store:\n    def get(self, k):\n        return self.d[k]\n\n    def put(self, k, v):\n        self.d[k] = v\n\ndef main():\n    pass\n";
        assert_same_for(src, &["Store", "get", "put", "main", "self"]);
    }

    #[test]
    fn a_dict_literal_after_a_python_def_is_scanned_the_same_way() {
        let src = "def make():\n    x = 1\n\ndef other():\n    return {'a': 1}\n\ndef last():\n    pass\n";
        assert_same_for(src, &["make", "other", "last", "x"]);
    }

    #[test]
    fn carriage_return_line_endings_answer_the_same() {
        let src = "fn one() {\r\n    1\r\n}\r\n\r\nfn two() {\r\n    2\r\n}\r\n";
        assert_same_for(src, &["one", "two"]);
        let mixed = "fn one() {\n    1\r\n}\nfn two()\r\n{ 2 }";
        assert_same_for(mixed, &["one", "two"]);
    }

    #[test]
    fn javascript_shapes_and_names_that_are_not_plain_identifiers() {
        let src = "export default function App() {\n  return <div/>;\n}\nexport const $store = () => { return 1; };\nclass Widget extends Base {\n  render() { return 2; }\n}\nlet value = { a: 1 };\n";
        assert_same_for(src, &["App", "$store", "Widget", "render", "value", "", "a b", "Base"]);
    }

    #[test]
    fn unbalanced_and_missing_braces_fall_through_identically() {
        let src = "fn early() }\n{ x }\nfn open() {\n    never closed\nfn tail()\n";
        assert_same_for(src, &["early", "open", "tail", "x"]);
        let no_newline = "fn last() { 1 }";
        assert_same_for(no_newline, &["last"]);
        assert_same_for("", &["anything", ""]);
    }

    #[test]
    fn identifiers_outside_ascii_are_whole_tokens_too() {
        let src = "fn größe() {\n    1\n}\nfn größer() {\n    2\n}\nconst ñ = { 3 };\n";
        assert_same_for(src, &["größe", "größer", "ñ", "gr"]);
    }

    #[test]
    fn every_word_of_real_source_answers_the_same() {
        for source in [include_str!("function_history.rs"), include_str!("function_body.rs")] {
            let words = every_word(source);
            let names: Vec<&str> = words.iter().map(String::as_str).collect();
            assert_same_for(source, &names);
        }
    }

    #[test]
    fn every_parsed_node_of_a_large_file_answers_the_same() {
        let source = include_str!("live_sync.rs");
        let mut parser = crate::parser::SemanticParser::new().expect("parser");
        let nodes = parser.parse_file(source, "rs").expect("parse");
        let names: Vec<&str> = nodes.iter().filter_map(|n| n.identifier.as_deref()).collect();
        assert!(names.len() > 50, "the file parses into enough nodes to be a real test");
        assert_same_for(source, &names);
    }
}

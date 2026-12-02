//! The definitions in one parsed file: each one's name, what it sits
//! inside, and the byte ranges it owns. `resolve` picks one by name.

use std::ops::Range;

use tree_sitter::{Node, Tree};

use crate::parser::SemanticParser;

/// What kind of thing a definition sits inside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    /// A class, struct, impl block, trait or interface: its functions are methods.
    Type,
    /// A module or namespace: its functions are still free functions.
    Module,
    /// A function body: what is defined there is a local.
    Callable,
}

#[derive(Debug, Clone)]
pub(crate) struct Segment {
    pub name: String,
    pub scope: Scope,
    /// For a Rust `impl Trait for Type` block, the trait.
    pub trait_name: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct Def {
    pub kind: String,
    pub name: String,
    pub name_range: Range<usize>,
    /// Enclosing definitions, outermost first.
    pub container: Vec<Segment>,
    /// `impl Trait for Type`: the trait. `None` everywhere else.
    pub trait_name: Option<String>,
    /// The definition node itself (for `const f = …` the whole declaration).
    pub core: Range<usize>,
    /// `core` plus what belongs to it: attributes, decorators, the doc
    /// comment directly above it, an `export` wrapper.
    pub outer: Range<usize>,
    /// The nodes `outer` is made of, in order — what its hash is taken over.
    pub parts: Vec<Range<usize>>,
    /// 1-based lines of `outer`.
    pub start_line: usize,
    pub end_line: usize,
}

impl Def {
    /// Container names then the name: `["Auth", "login"]`.
    pub fn path(&self) -> Vec<&str> {
        self.container.iter().map(|s| s.name.as_str()).chain(std::iter::once(self.name.as_str())).collect()
    }

    /// A method: the nearest enclosing definition is a type.
    pub fn is_member(&self) -> bool {
        self.container.last().is_some_and(|s| s.scope == Scope::Type)
    }

    /// Defined inside a function body.
    pub fn is_local(&self) -> bool {
        self.container.iter().any(|s| s.scope == Scope::Callable)
    }

    /// The word a person puts in front of the name: `fn`, `impl`, `class`…
    pub fn kind_word(&self) -> &'static str {
        kind_word(&self.kind)
    }

    pub fn qualified(&self, ext: &str) -> String {
        self.path().join(separator(ext))
    }

    /// `fn Auth::login`, `impl Display for Token`, `class Session`.
    pub fn label(&self, ext: &str) -> String {
        let mut path = self
            .container
            .iter()
            .map(|s| match &s.trait_name {
                Some(t) => format!("<{} as {t}>", s.name),
                None => s.name.clone(),
            })
            .collect::<Vec<_>>();
        let tail = match &self.trait_name {
            Some(t) => format!("{t} for {}", self.name),
            None => self.name.clone(),
        };
        path.push(tail);
        format!("{} {}", self.kind_word(), path.join(separator(ext)))
    }

    pub fn same_as(&self, other: &Def) -> bool {
        self.name_range == other.name_range && self.core == other.core
    }
}

pub(crate) fn separator(ext: &str) -> &'static str {
    match ext {
        "rs" | "cpp" | "cc" | "cxx" | "hpp" | "c" | "h" | "php" | "rb" => "::",
        _ => ".",
    }
}

fn kind_word(kind: &str) -> &'static str {
    match kind {
        "function_item" | "function_signature_item" => "fn",
        "struct_item" => "struct",
        "impl_item" => "impl",
        "enum_item" | "enum_declaration" => "enum",
        "trait_item" => "trait",
        "type_item" | "type_alias_declaration" | "type_spec" => "type",
        "const_item" => "const",
        "static_item" => "static",
        "mod_item" => "mod",
        "union_item" => "union",
        "macro_definition" => "macro_rules",
        "function_definition" | "function_declaration" | "generator_function_declaration" => "function",
        "class_definition" | "class_declaration" | "abstract_class_declaration" | "class_specifier" | "class" => "class",
        "method_definition" | "method_declaration" | "method" | "singleton_method" => "method",
        "variable_declarator" => "const",
        "interface_declaration" => "interface",
        "struct_declaration" | "struct_specifier" => "struct",
        "constructor_declaration" => "constructor",
        "module" => "module",
        "object_declaration" => "object",
        "protocol_declaration" => "protocol",
        _ => "definition",
    }
}

/// Definition kinds beyond the graph's own: things a person edits by name
/// that the graph does not track as nodes.
fn extra_def_kind(ext: &str, kind: &str) -> bool {
    match ext {
        "rs" => matches!(
            kind,
            "enum_item" | "trait_item" | "type_item" | "const_item" | "static_item" | "mod_item" | "union_item"
                | "macro_definition" | "function_signature_item"
        ),
        "ts" | "tsx" | "js" | "jsx" => matches!(
            kind,
            "interface_declaration" | "type_alias_declaration" | "enum_declaration" | "abstract_class_declaration"
                | "generator_function_declaration"
        ),
        "go" => kind == "type_spec",
        _ => false,
    }
}

fn is_def_kind(ext: &str, kind: &str) -> bool {
    // An arrow function has no name of its own (its declarator does), a C++
    // template and a Go type declaration are wrappers around the definition.
    if matches!(kind, "arrow_function" | "template_declaration" | "type_declaration") {
        return false;
    }
    SemanticParser::is_target_block(ext, kind) || extra_def_kind(ext, kind)
}

/// What a definition opens for the ones nested in it, if anything.
fn scope_of(kind: &str) -> Option<Scope> {
    if kind.contains("class") || kind.contains("struct") || kind.contains("interface") || kind.contains("trait")
        || kind == "impl_item" || kind.contains("protocol") || kind.contains("object") || kind.contains("enum")
    {
        Some(Scope::Type)
    } else if kind == "mod_item" || kind == "module" || kind.contains("namespace") || kind == "internal_module" {
        Some(Scope::Module)
    } else if kind.contains("function") || kind.contains("method") || kind.contains("constructor")
        || kind == "variable_declarator" || kind == "closure_expression" || kind == "arrow_function"
        || kind == "lambda" || kind == "func_literal"
    {
        Some(Scope::Callable)
    } else {
        None
    }
}

/// The identifier a name-ish node comes down to: `Foo<T>` → `Foo`,
/// `fmt::Display` → `Display`, `&mut Foo` → `Foo`.
pub(crate) fn base_name<'a>(node: Node, src: &'a str) -> Option<(&'a str, Range<usize>)> {
    if node.child_count() == 0 {
        return Some((&src[node.byte_range()], node.byte_range()));
    }
    for field in ["name", "type", "declarator"] {
        if let Some(inner) = node.child_by_field_name(field) {
            return base_name(inner, src);
        }
    }
    let mut cursor = node.walk();
    let last = node.named_children(&mut cursor).last()?;
    base_name(last, src)
}

fn def_name<'a>(node: Node, src: &'a str, ext: &str) -> Option<(&'a str, Range<usize>)> {
    let kind = node.kind();
    if kind == "impl_item" {
        return base_name(node.child_by_field_name("type")?, src);
    }
    if kind == "function_definition" && matches!(ext, "c" | "h" | "cpp" | "cc" | "cxx" | "hpp") {
        // C's name sits at the bottom of a declarator chain.
        return base_name(node.child_by_field_name("declarator")?, src);
    }
    let name = node.child_by_field_name("name")?;
    if kind == "variable_declarator" && name.kind() != "identifier" {
        return None; // a destructuring pattern names several things, not one
    }
    base_name(name, src)
}

/// For a Go method, the receiver's type: `func (s *Server) Run()` → `Server`.
fn go_receiver(node: Node, src: &str) -> Option<String> {
    let receiver = node.child_by_field_name("receiver")?;
    let mut cursor = receiver.walk();
    let param = receiver.named_children(&mut cursor).find(|n| n.kind() == "parameter_declaration")?;
    base_name(param.child_by_field_name("type")?, src).map(|(n, _)| n.to_string())
}

pub(crate) fn collect(tree: &Tree, src: &str, ext: &str) -> Vec<Def> {
    let mut out = Vec::new();
    let mut stack = Vec::new();
    let lines = LineIndex::new(src);
    walk(tree.root_node(), src, ext, &lines, &mut stack, &mut out);
    out
}

/// Where each line break sits, so a definition's line is a binary search
/// rather than a count from the top of the file for every definition.
struct LineIndex(Vec<usize>);

impl LineIndex {
    fn new(src: &str) -> Self {
        LineIndex(src.bytes().enumerate().filter(|(_, b)| *b == b'\n').map(|(i, _)| i).collect())
    }

    /// Same as [`line_of`].
    fn line(&self, offset: usize) -> usize {
        self.0.partition_point(|&nl| nl < offset) + 1
    }
}

fn walk(node: Node, src: &str, ext: &str, lines: &LineIndex, stack: &mut Vec<Segment>, out: &mut Vec<Def>) {
    let kind = node.kind();
    let mut pushed = false;
    if is_def_kind(ext, kind) {
        if let Some((name, name_range)) = def_name(node, src, ext) {
            let trait_name = (kind == "impl_item")
                .then(|| node.child_by_field_name("trait").and_then(|t| base_name(t, src)).map(|(t, _)| t.to_string()))
                .flatten();
            let mut container = stack.clone();
            if kind == "method_declaration" && ext == "go" {
                if let Some(recv) = go_receiver(node, src) {
                    container.push(Segment { name: recv, scope: Scope::Type, trait_name: None });
                }
            }
            let (core, outer, parts) = extents(node, src, ext);
            out.push(Def {
                kind: kind.to_string(),
                name: name.to_string(),
                name_range,
                container,
                trait_name: trait_name.clone(),
                start_line: lines.line(outer.start),
                end_line: lines.line(outer.end.saturating_sub(1).max(outer.start)),
                core,
                outer,
                parts,
            });
            if let Some(scope) = scope_of(kind) {
                stack.push(Segment { name: name.to_string(), scope, trait_name });
                pushed = true;
            }
        }
    } else if matches!(kind, "closure_expression" | "arrow_function" | "lambda" | "func_literal" | "function_expression") {
        // An anonymous function body still makes what is inside it local.
        let named_by_parent = node.parent().is_some_and(|p| p.kind() == "variable_declarator");
        if !named_by_parent {
            stack.push(Segment { name: "<closure>".into(), scope: Scope::Callable, trait_name: None });
            pushed = true;
        }
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk(child, src, ext, lines, stack, out);
    }
    if pushed {
        stack.pop();
    }
}

/// 1-based line of a byte offset.
pub(crate) fn line_of(src: &str, offset: usize) -> usize {
    src.as_bytes()[..offset.min(src.len())].iter().filter(|b| **b == b'\n').count() + 1
}

pub(crate) fn line_start(src: &str, offset: usize) -> usize {
    src[..offset].rfind('\n').map_or(0, |i| i + 1)
}

fn is_comment(kind: &str) -> bool {
    kind.contains("comment")
}

fn is_attribute(ext: &str, kind: &str) -> bool {
    match ext {
        "rs" => kind == "attribute_item",
        "ts" | "tsx" | "js" | "jsx" => kind == "decorator",
        "cs" => kind == "attribute_list",
        _ => false,
    }
}

/// The definition's core range, the range it owns, and the nodes that make
/// the owned range up.
fn extents(node: Node, src: &str, ext: &str) -> (Range<usize>, Range<usize>, Vec<Range<usize>>) {
    let mut core = node;
    if let Some(parent) = node.parent() {
        let single = |p: Node| {
            let mut c = p.walk();
            p.named_children(&mut c).filter(|n| n.kind() == node.kind()).count() == 1
        };
        let wraps = match (node.kind(), parent.kind()) {
            ("variable_declarator", "lexical_declaration" | "variable_declaration") => single(parent),
            ("type_spec", "type_declaration") => single(parent),
            _ => false,
        };
        if wraps {
            core = parent;
        }
    }
    let mut top = core;
    while let Some(parent) = top.parent() {
        let wrapper = match ext {
            "ts" | "tsx" | "js" | "jsx" => parent.kind() == "export_statement",
            "py" => parent.kind() == "decorated_definition",
            "cpp" | "cc" | "cxx" | "hpp" => parent.kind() == "template_declaration",
            _ => false,
        };
        if !wrapper {
            break;
        }
        top = parent;
    }
    let mut parts = vec![top.byte_range()];
    let mut first = top;
    let mut prev = top.prev_sibling();
    while let Some(p) = prev {
        let gap = &src[p.end_byte()..first.start_byte()];
        let attached = if is_attribute(ext, p.kind()) {
            gap.trim().is_empty()
        } else if is_comment(p.kind()) {
            // Directly above (no blank line), and on a line of its own — not
            // the trailing comment of the statement before.
            gap.trim().is_empty()
                && gap.matches('\n').count() <= 1
                && src[line_start(src, p.start_byte())..p.start_byte()].trim().is_empty()
        } else {
            false
        };
        if !attached {
            break;
        }
        parts.insert(0, p.byte_range());
        first = p;
        prev = p.prev_sibling();
    }
    (core.byte_range(), first.start_byte()..top.end_byte(), parts)
}

/// The node with exactly this range.
pub(crate) fn node_at<'t>(tree: &'t Tree, range: &Range<usize>) -> Option<Node<'t>> {
    let mut node = tree.root_node().descendant_for_byte_range(range.start, range.end)?;
    loop {
        if node.byte_range() == *range {
            return Some(node);
        }
        node = node.parent()?;
    }
}

/// The content hash of what the definition owns. Equal to the graph's
/// `content_hash` for the definition whenever it has no attributes,
/// decorators or export wrapper; comments never count, so a doc-comment
/// change is not drift.
pub(crate) fn hash(tree: &Tree, src: &str, def: &Def) -> String {
    let nodes: Vec<Node> = def.parts.iter().filter_map(|r| node_at(tree, r)).collect();
    SemanticParser::content_hash_of(&nodes, src)
}

/// True when the parser could not read the definition cleanly: a syntax
/// error inside it, or the whole thing sitting inside one.
pub(crate) fn damaged(tree: &Tree, def: &Def) -> bool {
    let Some(node) = node_at(tree, &def.outer).or_else(|| node_at(tree, &def.core)) else {
        return true;
    };
    if node.has_error() {
        return true;
    }
    let mut up = node.parent();
    while let Some(p) = up {
        if p.is_error() {
            return true;
        }
        up = p.parent();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_index_agrees_with_counting_from_the_top() {
        for src in ["", "a", "a\n", "\n\nfn f() {}\r\n  x\r\n\nlast", "one\ntwo\nthree\n"] {
            let lines = LineIndex::new(src);
            for offset in 0..=src.len() + 2 {
                assert_eq!(lines.line(offset), line_of(src, offset), "{src:?} at {offset}");
            }
        }
    }
}

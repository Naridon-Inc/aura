//! Reading Rust: definitions, visibility, calls and macro arguments.

use tree_sitter::Node;

use super::*;

impl<'a> Walker<'a> {
    pub(super) fn rust(&mut self, node: Node, depth: usize) {
        match node.kind() {
            "function_item" | "function_signature_item" => {
                let Some(name) = node.child_by_field_name("name") else { return self.children(node, depth) };
                let place = self.place();
                let (mut vis, vis_text) = rust_vis(node, self.src);
                if place.inherits {
                    vis = Vis::Unknown;
                }
                let shape = node.child_by_field_name("parameters").map(|p| rust_params(p));
                let kind = if place.in_type { Kind::Method } else { Kind::Function };
                let test = rust_is_test(node, self.src);
                let i = self.push_def(node, name, kind, shape, vis, &vis_text, test);
                self.inside(i, node, node.child_by_field_name("body"), depth);
            }
            "struct_item" | "enum_item" | "union_item" | "type_item" => {
                if let Some(name) = node.child_by_field_name("name") {
                    let (vis, vis_text) = rust_vis(node, self.src);
                    self.push_def(node, name, Kind::Type, None, vis, &vis_text, false);
                }
                self.children(node, depth);
            }
            "trait_item" => {
                let Some(name) = node.child_by_field_name("name") else { return self.children(node, depth) };
                let (vis, vis_text) = rust_vis(node, self.src);
                let i = self.push_def(node, name, Kind::Type, None, vis, &vis_text, false);
                let n = self.text(name).to_string();
                self.scopes.push(Scope::Type { name: n, inherits: true, def: Some(i) });
                if let Some(body) = node.child_by_field_name("body") {
                    self.visit(body, depth + 1);
                }
                self.scopes.pop();
            }
            "impl_item" => {
                let name = node.child_by_field_name("type").map(|t| rust_type_name(t, self.src)).unwrap_or_default();
                let inherits = node.child_by_field_name("trait").is_some();
                if let Some(t) = node.child_by_field_name("type") {
                    self.visit(t, depth + 1);
                }
                if let Some(t) = node.child_by_field_name("trait") {
                    self.visit(t, depth + 1);
                }
                self.scopes.push(Scope::Type { name, inherits, def: None });
                if let Some(body) = node.child_by_field_name("body") {
                    self.visit(body, depth + 1);
                }
                self.scopes.pop();
            }
            "mod_item" => {
                let name = node.child_by_field_name("name").map(|n| self.text(n).to_string()).unwrap_or_default();
                self.scopes.push(Scope::Mod(name));
                if let Some(body) = node.child_by_field_name("body") {
                    self.visit(body, depth + 1);
                }
                self.scopes.pop();
            }
            "call_expression" => {
                self.rust_call(node);
                self.children(node, depth);
            }
            "macro_invocation" => {
                let name = node.child_by_field_name("macro").map(|m| self.text(m)).unwrap_or("");
                if name != "macro_rules" {
                    let mut cursor = node.walk();
                    let trees: Vec<Node> = node.children(&mut cursor).filter(|c| c.kind() == "token_tree").collect();
                    for tree in trees {
                        self.token_tree(tree, depth + 1);
                    }
                }
            }
            "use_declaration" => self.import(node),
            "type_identifier" => self.push_ref(node, false),
            "attribute_item" | "inner_attribute_item" | "line_comment" | "block_comment" | "string_literal" | "raw_string_literal" => {}
            _ => self.children(node, depth),
        }
    }

    pub(super) fn rust_call(&mut self, node: Node) {
        let Some(mut func) = node.child_by_field_name("function") else { return };
        if func.kind() == "generic_function" {
            match func.child_by_field_name("function") {
                Some(inner) => func = inner,
                None => return,
            }
        }
        let args = node.child_by_field_name("arguments").map(count_args).unwrap_or(0);
        let line = node.start_position().row + 1;
        match func.kind() {
            "identifier" => {
                let name = self.text(func);
                self.push_call(name, Form::Bare, args, Vec::new(), false, line, false);
            }
            "field_expression" => {
                let Some(field) = func.child_by_field_name("field") else { return };
                let recv = func
                    .child_by_field_name("value")
                    .filter(|v| matches!(v.kind(), "identifier" | "self"))
                    .map(|v| self.text(v).to_string());
                let name = self.text(field);
                self.push_call(name, Form::Member(recv), args, Vec::new(), false, line, false);
            }
            "scoped_identifier" => {
                let Some(name) = func.child_by_field_name("name") else { return };
                let qual_node = func.child_by_field_name("path");
                let qual = qual_node.map(|p| last_segment(p, self.src)).unwrap_or_default();
                if let Some(q) = qual_node {
                    // `Foo::new(..)` is a use of `Foo`.
                    let mut leaves = Vec::new();
                    collect_leaves(q, &mut leaves, &|k| matches!(k, "identifier" | "type_identifier"));
                    for leaf in leaves {
                        self.push_ref(leaf, false);
                    }
                }
                let name = self.text(name);
                self.push_call(name, Form::Path(qual), args, Vec::new(), false, line, false);
            }
            _ => {}
        }
    }

    /// Calls inside a macro's tokens: `name(..)`, `x.name(..)`, `A::name(..)`.
    pub(super) fn token_tree(&mut self, tree: Node, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        let mut cursor = tree.walk();
        let kids: Vec<Node> = tree.children(&mut cursor).collect();
        for (i, kid) in kids.iter().enumerate() {
            if kid.kind() != "token_tree" {
                continue;
            }
            let opens_paren = kid.child(0).is_some_and(|c| c.kind() == "(");
            if i > 0 && opens_paren && kids[i - 1].kind() == "identifier" {
                let name = self.text(kids[i - 1]);
                let before = |back: usize| i.checked_sub(back).map(|j| kids[j]);
                let form = match before(2).map(|n| n.kind()) {
                    Some(".") => Form::Member(
                        before(3).filter(|n| matches!(n.kind(), "identifier" | "self")).map(|n| self.text(n).to_string()),
                    ),
                    Some("::") => Form::Path(before(3).map(|n| self.text(n).to_string()).unwrap_or_default()),
                    _ => Form::Bare,
                };
                let line = kid.start_position().row + 1;
                self.push_call(name, form, token_tree_args(*kid), Vec::new(), false, line, true);
            }
            self.token_tree(*kid, depth + 1);
        }
    }
}

pub(super) fn rust_vis(node: Node, src: &[u8]) -> (Vis, String) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "visibility_modifier" {
            let t: String = child.utf8_text(src).unwrap_or("").split_whitespace().collect();
            return match t.as_str() {
                "pub" => (Vis::Public, t),
                "pub(self)" => (Vis::Private, t),
                _ => (Vis::Restricted, t),
            };
        }
    }
    (Vis::Private, String::new())
}

pub(super) fn rust_params(params: Node) -> Shape {
    let mut s = Shape::default();
    let mut variadic = false;
    let mut cursor = params.walk();
    for p in params.named_children(&mut cursor) {
        match p.kind() {
            "self_parameter" => s.has_self = true,
            "parameter" => s.required += 1,
            "variadic_parameter" => variadic = true,
            _ => {}
        }
    }
    s.max = if variadic { None } else { Some(s.required) };
    s
}

/// `#[test]`, `#[tokio::test]`, `#[rstest]`, `#[test_case(..)]` just above.
pub(super) fn rust_is_test(node: Node, src: &[u8]) -> bool {
    let mut prev = node.prev_named_sibling();
    while let Some(p) = prev {
        match p.kind() {
            "attribute_item" => {
                let t = p.utf8_text(src).unwrap_or("");
                let inner = t.trim_start_matches("#[").trim_end_matches(']');
                let path = inner.split('(').next().unwrap_or("").trim();
                let last = path.rsplit("::").next().unwrap_or("");
                if last == "test" || last == "rstest" || last == "quickcheck" || last.starts_with("test_case") {
                    return true;
                }
            }
            "line_comment" | "block_comment" => {}
            _ => return false,
        }
        prev = p.prev_named_sibling();
    }
    false
}

pub(super) fn rust_type_name(node: Node, src: &[u8]) -> String {
    match node.kind() {
        "generic_type" | "reference_type" | "pointer_type" => node
            .child_by_field_name("type")
            .map(|t| rust_type_name(t, src))
            .unwrap_or_default(),
        "scoped_type_identifier" => node
            .child_by_field_name("name")
            .and_then(|n| n.utf8_text(src).ok())
            .unwrap_or("")
            .to_string(),
        _ => node.utf8_text(src).unwrap_or("").to_string(),
    }
}

/// The last segment of a path: `crate::auth` → `auth`, `Self` → `Self`.
pub(super) fn last_segment(node: Node, src: &[u8]) -> String {
    match node.kind() {
        "scoped_identifier" | "scoped_type_identifier" => node
            .child_by_field_name("name")
            .map(|n| last_segment(n, src))
            .unwrap_or_default(),
        "generic_type" => node.child_by_field_name("type").map(|t| last_segment(t, src)).unwrap_or_default(),
        _ => node.utf8_text(src).unwrap_or("").to_string(),
    }
}

pub(super) fn token_tree_args(tree: Node) -> usize {
    let mut cursor = tree.walk();
    let kids: Vec<Node> = tree.children(&mut cursor).collect();
    if kids.len() <= 2 {
        return 0;
    }
    let inner = &kids[1..kids.len() - 1];
    let commas = inner.iter().filter(|k| k.kind() == ",").count();
    let trailing = inner.last().is_some_and(|k| k.kind() == ",");
    commas + 1 - usize::from(trailing)
}

//! Reading TypeScript and JavaScript: functions, classes, exports, calls.

use tree_sitter::Node;

use super::*;

impl<'a> Walker<'a> {
    pub(super) fn script(&mut self, node: Node, depth: usize) {
        match node.kind() {
            "function_declaration" | "generator_function_declaration" | "function_signature" => {
                let Some(name) = node.child_by_field_name("name") else { return self.children(node, depth) };
                let shape = node.child_by_field_name("parameters").map(|p| script_params(p));
                let (vis, vis_text) = self.script_export(node);
                let i = self.push_def(node, name, Kind::Function, shape, vis, vis_text, false);
                self.inside(i, node, node.child_by_field_name("body"), depth);
            }
            "class_declaration" | "abstract_class_declaration" | "interface_declaration" | "type_alias_declaration" => {
                let Some(name) = node.child_by_field_name("name") else { return self.children(node, depth) };
                let (vis, vis_text) = self.script_export(node);
                let i = self.push_def(node, name, Kind::Type, None, vis, vis_text, false);
                if matches!(node.kind(), "interface_declaration" | "type_alias_declaration") {
                    return self.children(node, depth);
                }
                let n = self.text(name).to_string();
                let mut cursor = node.walk();
                let heritage: Vec<Node> = node.children(&mut cursor).filter(|c| c.kind() == "class_heritage").collect();
                for h in heritage {
                    let mut leaves = Vec::new();
                    collect_leaves(h, &mut leaves, &|k| matches!(k, "identifier" | "type_identifier"));
                    for leaf in leaves {
                        self.push_ref(leaf, false);
                    }
                }
                self.scopes.push(Scope::Type { name: n, inherits: false, def: Some(i) });
                if let Some(body) = node.child_by_field_name("body") {
                    self.visit(body, depth + 1);
                }
                self.scopes.pop();
            }
            "method_definition" | "abstract_method_signature" => {
                let Some(name) = node.child_by_field_name("name") else { return self.children(node, depth) };
                let mut cursor = node.walk();
                let accessor = node.children(&mut cursor).any(|c| matches!(c.kind(), "get" | "set"));
                let shape = node.child_by_field_name("parameters").map(|p| script_params(p));
                let body = node.child_by_field_name("body");
                if self.text(name) == "constructor" {
                    if let Some(Scope::Type { def: Some(class), .. }) = self.scopes.last() {
                        let class = *class;
                        self.out.defs[class].shape = shape;
                    }
                    return self.visit_body_as_fn(body, depth);
                }
                if accessor {
                    return self.visit_body_as_fn(body, depth);
                }
                let (vis, vis_text) = script_member_vis(node, name, self.src);
                let i = self.push_def(node, name, Kind::Method, shape, vis, &vis_text, false);
                self.inside(i, node, body, depth);
            }
            "public_field_definition" | "field_definition" => {
                let name = node.child_by_field_name("name").or_else(|| node.child_by_field_name("property"));
                let value = node.child_by_field_name("value");
                match (name, value) {
                    (Some(name), Some(value)) if is_function_value(value) => {
                        let shape = function_value_params(value);
                        let (vis, vis_text) = script_member_vis(node, name, self.src);
                        let i = self.push_def(node, name, Kind::Method, Some(shape), vis, &vis_text, false);
                        self.inside(i, value, value.child_by_field_name("body"), depth);
                    }
                    _ => self.children(node, depth),
                }
            }
            "variable_declarator" => {
                let name = node.child_by_field_name("name").filter(|n| n.kind() == "identifier");
                let value = node.child_by_field_name("value");
                match (name, value) {
                    (Some(name), Some(value)) if is_function_value(value) => {
                        let shape = function_value_params(value);
                        let decl = node.parent().unwrap_or(node);
                        let (vis, vis_text) = self.script_export(decl);
                        let i = self.push_def(node, name, Kind::Function, Some(shape), vis, vis_text, false);
                        self.inside(i, value, value.child_by_field_name("body"), depth);
                    }
                    _ => self.children(node, depth),
                }
            }
            "call_expression" => {
                if !self.script_call(node, depth) {
                    self.children(node, depth);
                }
            }
            "new_expression" => {
                if let Some(ctor) = node.child_by_field_name("constructor").filter(|c| c.kind() == "identifier") {
                    let (args, splat) = node.child_by_field_name("arguments").map(script_args).unwrap_or((0, false));
                    let name = self.text(ctor);
                    let line = node.start_position().row + 1;
                    self.push_call(name, Form::New, args, Vec::new(), splat, line, false);
                }
                self.children(node, depth);
            }
            "import_statement" => self.import(node),
            "export_statement" => {
                let mut cursor = node.walk();
                let clauses: Vec<Node> = node.children(&mut cursor).filter(|c| c.kind() == "export_clause").collect();
                for clause in &clauses {
                    let mut c2 = clause.walk();
                    for spec in clause.named_children(&mut c2) {
                        if let Some(n) = spec.child_by_field_name("name") {
                            self.exported.insert(self.text(n).to_string());
                        }
                    }
                }
                if node.child_by_field_name("source").is_some() {
                    // `export { x } from './y'` re-exports: it is an import too.
                    self.import(node);
                } else if let Some(v) = node.child_by_field_name("value").filter(|v| v.kind() == "identifier") {
                    self.exported.insert(self.text(v).to_string());
                }
                self.children(node, depth);
            }
            "type_identifier" => self.push_ref(node, false),
            "comment" | "string" | "regex" => {}
            _ => self.children(node, depth),
        }
    }

    pub(super) fn visit_body_as_fn(&mut self, body: Option<Node>, depth: usize) {
        self.scopes.push(Scope::Fn);
        if let Some(body) = body {
            self.visit(body, depth + 1);
        }
        self.scopes.pop();
    }

    pub(super) fn script_export(&self, node: Node) -> (Vis, &'static str) {
        if self.commonjs {
            return (Vis::Unknown, "");
        }
        let exported = node.parent().is_some_and(|p| p.kind() == "export_statement");
        if exported { (Vis::Public, "export") } else { (Vis::Private, "") }
    }

    /// A call; returns true when it was a test or suite block whose inside
    /// has been visited already.
    pub(super) fn script_call(&mut self, node: Node, depth: usize) -> bool {
        let Some(func) = node.child_by_field_name("function") else { return false };
        let Some(args_node) = node.child_by_field_name("arguments").filter(|a| a.kind() == "arguments") else { return false };
        let (name, form) = match func.kind() {
            "identifier" => (self.text(func), Form::Bare),
            "member_expression" => {
                let Some(prop) = func.child_by_field_name("property") else { return false };
                let recv = func
                    .child_by_field_name("object")
                    .filter(|o| matches!(o.kind(), "identifier" | "this"))
                    .map(|o| self.text(o).to_string());
                (self.text(prop), Form::Member(recv))
            }
            _ => return false,
        };
        let line = node.start_position().row + 1;
        let first = args_node.named_child(0);
        let title = first.filter(|f| matches!(f.kind(), "string" | "template_string")).map(|f| unquote(self.text(f)));
        let base = match &form {
            Form::Bare => Some(name),
            Form::Member(Some(r)) if matches!(name, "only" | "skip" | "concurrent" | "failing" | "todo") => Some(r.as_str()),
            _ => None,
        };
        if let (Some(base), Some(title)) = (base, title) {
            if matches!(base, "test" | "it") {
                let container = (!self.suites.is_empty()).then(|| self.suites.join(" "));
                let text = hash(&[node.utf8_text(self.src).unwrap_or("").as_bytes()]);
                self.out.defs.push(Def {
                    name: title,
                    container,
                    kind: Kind::Function,
                    shape: None,
                    vis: Vis::Unknown,
                    vis_text: String::new(),
                    masked: text,
                    text,
                    test: true,
                    local: false,
                });
                let i = self.out.defs.len() - 1;
                self.stack.push(i);
                self.children(args_node, depth);
                self.stack.pop();
                return true;
            }
            if base == "describe" {
                self.suites.push(title);
                self.children(args_node, depth);
                self.suites.pop();
                return true;
            }
        }
        if name == "require" && form == Form::Bare {
            if let Some(path) = first.filter(|f| f.kind() == "string") {
                let text = self.text(path).to_string();
                self.out.imports.push(text);
            }
        }
        let (args, splat) = script_args(args_node);
        self.push_call(name, form, args, Vec::new(), splat, line, false);
        false
    }
}

pub(super) fn script_params(params: Node) -> Shape {
    let mut s = Shape::default();
    let (mut optional, mut variadic) = (0usize, false);
    let mut cursor = params.walk();
    for p in params.named_children(&mut cursor) {
        match p.kind() {
            "required_parameter" => {
                let pattern = p.child_by_field_name("pattern").or_else(|| p.child_by_field_name("name"));
                match pattern.map(|n| n.kind()) {
                    Some("this") => {}
                    Some("rest_pattern") => variadic = true,
                    _ if p.child_by_field_name("value").is_some() => optional += 1,
                    _ => s.required += 1,
                }
            }
            "optional_parameter" | "assignment_pattern" => optional += 1,
            "rest_pattern" => variadic = true,
            "identifier" | "object_pattern" | "array_pattern" => s.required += 1,
            _ => {}
        }
    }
    s.max = if variadic { None } else { Some(s.required + optional) };
    s
}

pub(super) fn is_function_value(value: Node) -> bool {
    matches!(value.kind(), "arrow_function" | "function_expression" | "function" | "generator_function")
}

pub(super) fn function_value_params(value: Node) -> Shape {
    if let Some(p) = value.child_by_field_name("parameters") {
        return script_params(p);
    }
    if value.child_by_field_name("parameter").is_some() {
        return Shape { required: 1, max: Some(1), ..Shape::default() };
    }
    Shape { max: Some(0), ..Shape::default() }
}

pub(super) fn script_member_vis(node: Node, name: Node, src: &[u8]) -> (Vis, String) {
    if name.kind() == "private_property_identifier" {
        return (Vis::Private, "#private".into());
    }
    let mut cursor = node.walk();
    for c in node.children(&mut cursor) {
        if c.kind() == "accessibility_modifier" {
            let t = c.utf8_text(src).unwrap_or("").to_string();
            return match t.as_str() {
                "private" => (Vis::Private, t),
                "protected" => (Vis::Restricted, t),
                _ => (Vis::Public, t),
            };
        }
    }
    (Vis::Public, String::new())
}

pub(super) fn script_args(args: Node) -> (usize, bool) {
    let (mut n, mut splat) = (0usize, false);
    let mut cursor = args.walk();
    for a in args.named_children(&mut cursor) {
        match a.kind() {
            "spread_element" => splat = true,
            "comment" => {}
            _ => n += 1,
        }
    }
    (n, splat)
}

pub(super) fn unquote(s: &str) -> String {
    s.trim_matches(|c| c == '"' || c == '\'' || c == '`').to_string()
}

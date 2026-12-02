//! Reading Python: definitions, parameters with defaults and keywords, calls.

use tree_sitter::Node;

use super::*;

impl<'a> Walker<'a> {
    pub(super) fn python(&mut self, node: Node, depth: usize) {
        match node.kind() {
            "decorated_definition" => {
                let mut cursor = node.walk();
                let decorators: Vec<String> = node
                    .children(&mut cursor)
                    .filter(|c| c.kind() == "decorator")
                    .map(|c| self.text(c).to_string())
                    .collect();
                if let Some(def) = node.child_by_field_name("definition") {
                    self.decorators = decorators;
                    self.visit(def, depth + 1);
                }
            }
            "function_definition" => {
                let decorators = std::mem::take(&mut self.decorators);
                let Some(name) = node.child_by_field_name("name") else { return self.children(node, depth) };
                let place = self.place();
                let is_static = decorators.iter().any(|d| d.contains("staticmethod"));
                let is_property = decorators.iter().any(|d| d.contains("property") || d.ends_with(".setter") || d.ends_with(".getter"));
                let shape = if is_property {
                    None
                } else {
                    node.child_by_field_name("parameters").map(|p| self.py_params(p, place.in_type && !is_static))
                };
                let name_text = self.text(name);
                let test = name_text.starts_with("test")
                    && place.container.as_deref().is_none_or(|c| c.starts_with("Test"));
                let kind = if place.in_type { Kind::Method } else { Kind::Function };
                let init_shape = (name_text == "__init__" && place.in_type).then(|| shape.clone()).flatten();
                let i = self.push_def(node, name, kind, shape, Vis::Unknown, "", test);
                if let Some(init) = init_shape {
                    if let Some(Scope::Type { def: Some(class), .. }) = self.scopes.last() {
                        let class = *class;
                        self.out.defs[class].shape = Some(init);
                    }
                }
                self.inside(i, node, node.child_by_field_name("body"), depth);
            }
            "class_definition" => {
                self.decorators.clear();
                let Some(name) = node.child_by_field_name("name") else { return self.children(node, depth) };
                let i = self.push_def(node, name, Kind::Type, None, Vis::Unknown, "", false);
                if let Some(bases) = node.child_by_field_name("superclasses") {
                    let mut leaves = Vec::new();
                    collect_leaves(bases, &mut leaves, &|k| k == "identifier");
                    for leaf in leaves {
                        self.push_ref(leaf, false);
                    }
                }
                let n = self.text(name).to_string();
                self.scopes.push(Scope::Type { name: n, inherits: false, def: Some(i) });
                if let Some(body) = node.child_by_field_name("body") {
                    self.visit(body, depth + 1);
                }
                self.scopes.pop();
            }
            "call" => {
                self.py_call(node);
                self.children(node, depth);
            }
            "import_statement" | "import_from_statement" | "future_import_statement" => self.import(node),
            "comment" | "string" => {}
            _ => self.children(node, depth),
        }
    }

    pub(super) fn py_params(&self, params: Node, method: bool) -> Shape {
        let mut s = Shape::default();
        let (mut keyword_only, mut first, mut variadic) = (false, method, false);
        let mut cursor = params.walk();
        for p in params.named_children(&mut cursor) {
            let (kind, name, has_default) = match p.kind() {
                "identifier" => ("plain", self.text(p).to_string(), false),
                "typed_parameter" => match p.named_child(0) {
                    Some(inner) if inner.kind() == "list_splat_pattern" => ("args", String::new(), false),
                    Some(inner) if inner.kind() == "dictionary_splat_pattern" => ("kwargs", String::new(), false),
                    Some(inner) => ("plain", self.text(inner).to_string(), false),
                    None => continue,
                },
                "default_parameter" | "typed_default_parameter" => {
                    let n = p.child_by_field_name("name").map(|n| self.text(n).to_string()).unwrap_or_default();
                    ("plain", n, true)
                }
                "list_splat_pattern" => ("args", String::new(), false),
                "dictionary_splat_pattern" => ("kwargs", String::new(), false),
                "keyword_separator" => ("star", String::new(), false),
                "tuple_pattern" => ("plain", String::new(), false),
                _ => continue,
            };
            if first {
                first = false;
                if kind == "plain" && !has_default {
                    s.has_self = true;
                    continue;
                }
            }
            match kind {
                "plain" if keyword_only => s.kw_only.push((name, !has_default)),
                "plain" => {
                    if !has_default {
                        s.required += 1;
                    }
                    s.names.push(name);
                }
                "args" => {
                    variadic = true;
                    keyword_only = true;
                }
                "star" => keyword_only = true,
                "kwargs" => s.kw_rest = true,
                _ => {}
            }
        }
        s.max = if variadic { None } else { Some(s.names.len()) };
        s
    }

    pub(super) fn py_call(&mut self, node: Node) {
        let Some(func) = node.child_by_field_name("function") else { return };
        let (name, form) = match func.kind() {
            "identifier" => (self.text(func), Form::Bare),
            "attribute" => {
                let Some(attr) = func.child_by_field_name("attribute") else { return };
                let recv = func
                    .child_by_field_name("object")
                    .filter(|o| o.kind() == "identifier")
                    .map(|o| self.text(o).to_string());
                (self.text(attr), Form::Member(recv))
            }
            _ => return,
        };
        let (mut args, mut keywords, mut splat) = (0usize, Vec::new(), false);
        if let Some(list) = node.child_by_field_name("arguments") {
            if list.kind() == "generator_expression" {
                args = 1;
            } else {
                let mut cursor = list.walk();
                for a in list.named_children(&mut cursor) {
                    match a.kind() {
                        "keyword_argument" => {
                            if let Some(k) = a.child_by_field_name("name") {
                                keywords.push(self.text(k).to_string());
                            }
                        }
                        "list_splat" | "dictionary_splat" => splat = true,
                        "comment" => {}
                        _ => args += 1,
                    }
                }
            }
        }
        let line = node.start_position().row + 1;
        self.push_call(name, form, args, keywords, splat, line, false);
    }
}

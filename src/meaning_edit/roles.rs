//! What each occurrence of a name is, according to the parser.
//!
//! A rename may only touch identifier tokens, and only the ones that refer to
//! the thing being renamed. The first half is free: the parser never produces
//! an identifier token inside a string or a comment (string content and
//! comments are tokens of their own), so walking identifier leaves can't
//! touch either. The second half is this module: for every identifier whose
//! text is the name, the syntax around it says whether it defines something,
//! binds a local, refers to something, or reaches into a member — and the
//! rename decides from that.

use std::ops::Range;

use tree_sitter::{Node, Tree};

use super::defs;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Role {
    /// The name in a definition: `fn login`, `class Login`, `const login =`.
    Def,
    /// A parameter, local, pattern or import alias that introduces the name.
    Binding,
    /// A plain use: a call, a type, an import of it.
    Ref { import: bool },
    /// `Q::name` — the last segment of a path whose qualifier ends in `Q`.
    Path { qualifier: String },
    /// `name::…` — the head of a path: a module or a type.
    PathHead,
    /// `x.name`. `call` when it is called; `assigned` when it is the target
    /// of an assignment (`self.name = …`, which in Python and JavaScript
    /// declares the member); `object` is `x` when `x` is a plain name, `self`
    /// or `this`.
    Member { call: bool, assigned: bool, object: Option<String> },
    /// The name of a member being declared: a method, a field, an object key.
    MemberDef,
    /// `{ name }` in an object literal: a use that also names a key.
    Shorthand,
    /// Seen and deliberately left alone, with the reason.
    Skip(&'static str),
}

#[derive(Debug, Clone)]
pub(crate) struct Token {
    pub range: Range<usize>,
    /// 1-based.
    pub line: usize,
    pub col: usize,
    pub role: Role,
    /// The class, impl or trait the token sits inside.
    pub enclosing_type: Option<String>,
}

fn is_name_leaf(kind: &str) -> bool {
    kind.ends_with("identifier") || matches!(kind, "constant" | "name")
}

/// The field `child` occupies in `parent`, if any.
fn field_of(parent: Node, child: Node) -> Option<&'static str> {
    let mut cursor = parent.walk();
    if !cursor.goto_first_child() {
        return None;
    }
    loop {
        if cursor.node().id() == child.id() {
            return cursor.field_name();
        }
        if !cursor.goto_next_sibling() {
            return None;
        }
    }
}

/// Every identifier token spelled `name`, with its role.
pub(crate) fn tokens(tree: &Tree, src: &str, ext: &str, name: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        if node.child_count() == 0
            && node.byte_range().len() == name.len()
            && is_name_leaf(node.kind())
            && &src[node.byte_range()] == name
        {
            let role = match node.parent() {
                Some(parent) => {
                    let field = field_of(parent, node);
                    match ext {
                        "rs" => rust(node, parent, field, src),
                        "ts" | "tsx" | "js" | "jsx" => script(node, parent, field, src),
                        "py" => python(node, parent, field, src),
                        _ => generic(node, parent, field),
                    }
                }
                None => Role::Ref { import: false },
            };
            let pos = node.start_position();
            out.push(Token {
                range: node.byte_range(),
                line: pos.row + 1,
                col: pos.column + 1,
                role,
                enclosing_type: enclosing_type(node, src),
            });
        }
        if cursor.goto_first_child() {
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return out;
            }
        }
    }
}

fn text<'a>(node: Node, src: &'a str) -> &'a str {
    &src[node.byte_range()]
}

fn in_import(node: Node) -> bool {
    let mut up = node.parent();
    while let Some(p) = up {
        if matches!(p.kind(), "use_declaration" | "import_statement" | "import_from_statement" | "import_declaration") {
            return true;
        }
        up = p.parent();
    }
    false
}

fn plain_ref(node: Node) -> Role {
    Role::Ref { import: in_import(node) }
}

/// `x.name` where `parent` is the member expression and `object_field` names
/// its receiver.
fn member(parent: Node, src: &str, object_field: &str) -> Role {
    let call = parent.parent().is_some_and(|gp| {
        matches!(gp.kind(), "call_expression" | "call")
            && gp.child_by_field_name("function").is_some_and(|f| f.id() == parent.id())
    });
    let assigned = parent.parent().is_some_and(|gp| {
        matches!(gp.kind(), "assignment" | "assignment_expression" | "augmented_assignment")
            && gp.child_by_field_name("left").is_some_and(|l| l.id() == parent.id())
    });
    let object = parent
        .child_by_field_name(object_field)
        .filter(|o| matches!(o.kind(), "identifier" | "self" | "this" | "super" | "type_identifier"))
        .map(|o| text(o, src).to_string());
    Role::Member { call, assigned, object }
}

/// The class, impl block or trait around a node.
fn enclosing_type(node: Node, src: &str) -> Option<String> {
    let mut up = node.parent();
    while let Some(p) = up {
        let field = match p.kind() {
            "impl_item" => Some("type"),
            "trait_item" | "class_declaration" | "abstract_class_declaration" | "class_definition" | "class"
            | "class_specifier" | "struct_specifier" | "interface_declaration" | "struct_item" => Some("name"),
            _ => None,
        };
        if let Some(f) = field {
            if let Some((name, _)) = p.child_by_field_name(f).and_then(|n| defs::base_name(n, src)) {
                return Some(name.to_string());
            }
        }
        up = p.parent();
    }
    None
}

/// Macros whose arguments are ordinary expressions. Inside any other macro
/// the parser sees only a stream of tokens and can't say what they mean.
const EXPR_MACROS: &[&str] = &[
    "assert", "assert_eq", "assert_ne", "debug_assert", "debug_assert_eq", "debug_assert_ne", "println",
    "eprintln", "print", "eprint", "format", "format_args", "write", "writeln", "panic", "vec", "dbg",
    "matches", "unreachable", "info", "warn", "error", "debug", "trace", "bail", "ensure", "anyhow",
];

const RUST_DEF_PARENTS: &[&str] = &[
    "function_item", "function_signature_item", "struct_item", "enum_item", "trait_item", "type_item",
    "const_item", "static_item", "mod_item", "union_item", "macro_definition", "enum_variant",
];

fn rust(node: Node, parent: Node, field: Option<&str>, src: &str) -> Role {
    let pk = parent.kind();
    if pk == "token_tree" {
        return rust_macro_token(node, src);
    }
    match (pk, field) {
        ("macro_invocation", Some("macro")) => Role::Skip("the name of a macro"),
        ("field_expression", Some("field")) => member(parent, src, "value"),
        ("scoped_identifier" | "scoped_type_identifier", Some("name")) => match parent.child_by_field_name("path") {
            Some(path) => Role::Path {
                qualifier: defs::base_name(path, src).map(|(n, _)| n.to_string()).unwrap_or_default(),
            },
            None => plain_ref(node),
        },
        ("scoped_identifier" | "scoped_type_identifier", Some("path")) => Role::PathHead,
        ("use_as_clause", Some("alias")) => Role::Binding,
        ("field_initializer" | "field_declaration" | "field_pattern" | "shorthand_field_initializer", _) => {
            Role::Skip("a struct field name")
        }
        (k, Some("name")) if RUST_DEF_PARENTS.contains(&k) => Role::Def,
        ("parameter" | "let_declaration" | "for_expression" | "let_condition", Some("pattern")) => Role::Binding,
        ("closure_parameters" | "tuple_pattern" | "slice_pattern" | "ref_pattern" | "mut_pattern" | "or_pattern"
        | "captured_pattern" | "match_pattern", _) => Role::Binding,
        ("tuple_struct_pattern", f) if f != Some("type") => Role::Binding,
        ("type_parameters" | "type_parameter" | "lifetime", _) => Role::Binding,
        ("constrained_type_parameter", Some("left")) => Role::Binding,
        _ => plain_ref(node),
    }
}

fn rust_macro_token(node: Node, src: &str) -> Role {
    let mut up = node.parent();
    while let Some(p) = up {
        if p.kind() == "macro_invocation" {
            let name = p
                .child_by_field_name("macro")
                .and_then(|m| defs::base_name(m, src))
                .map(|(n, _)| n)
                .unwrap_or("");
            if !EXPR_MACROS.contains(&name) {
                return Role::Skip("inside a macro whose arguments the parser can't read");
            }
            break;
        }
        if p.kind() != "token_tree" {
            break;
        }
        up = p.parent();
    }
    let prev = node.prev_sibling();
    let next = node.next_sibling();
    match prev.map(|p| text(p, src)) {
        Some(".") => {
            let call = next.is_some_and(|n| n.kind() == "token_tree" && text(n, src).starts_with('('));
            let object = prev
                .and_then(|p| p.prev_sibling())
                .filter(|o| matches!(o.kind(), "identifier" | "self"))
                .map(|o| text(o, src).to_string());
            Role::Member { call, assigned: false, object }
        }
        Some("::") => Role::Path {
            qualifier: prev.and_then(|p| p.prev_sibling()).map(|q| text(q, src).to_string()).unwrap_or_default(),
        },
        _ if next.is_some_and(|n| text(n, src) == "::") => Role::PathHead,
        _ => Role::Ref { import: false },
    }
}

const SCRIPT_DEF_PARENTS: &[&str] = &[
    "function_declaration", "generator_function_declaration", "class_declaration", "abstract_class_declaration",
    "interface_declaration", "type_alias_declaration", "enum_declaration", "function_expression", "class",
    "internal_module", "module", "function_signature", "variable_declarator",
];

fn script(node: Node, parent: Node, field: Option<&str>, src: &str) -> Role {
    let pk = parent.kind();
    match node.kind() {
        "property_identifier" => match pk {
            "member_expression" if field == Some("property") => member(parent, src, "object"),
            "method_definition" | "method_signature" | "abstract_method_signature" | "public_field_definition"
            | "property_signature" | "field_definition" | "pair" => Role::MemberDef,
            _ => Role::Skip("a property name"),
        },
        "shorthand_property_identifier" => Role::Shorthand,
        "shorthand_property_identifier_pattern" => Role::Binding,
        "private_property_identifier" => Role::Skip("a private field name"),
        "statement_identifier" => Role::Skip("a label"),
        _ => match (pk, field) {
            (k, Some("name")) if SCRIPT_DEF_PARENTS.contains(&k) => Role::Def,
            ("required_parameter" | "optional_parameter", Some("pattern")) => Role::Binding,
            ("formal_parameters" | "array_pattern" | "object_pattern" | "rest_pattern", _) => Role::Binding,
            ("arrow_function", Some("parameter")) => Role::Binding,
            ("assignment_pattern", Some("left")) | ("pair_pattern", Some("value")) => Role::Binding,
            ("catch_clause", Some("parameter")) | ("for_in_statement", Some("left")) => Role::Binding,
            ("type_parameter", Some("name")) => Role::Binding,
            ("import_specifier", Some("alias")) => Role::Binding,
            ("import_specifier", _) => Role::Ref { import: true },
            ("import_clause" | "namespace_import", _) => Role::Binding,
            ("export_specifier", Some("alias")) => Role::Skip("exported under another name"),
            ("member_expression", Some("property")) => member(parent, src, "object"),
            _ => plain_ref(node),
        },
    }
}

fn python(node: Node, parent: Node, field: Option<&str>, src: &str) -> Role {
    match (parent.kind(), field) {
        ("attribute", Some("attribute")) => member(parent, src, "object"),
        ("function_definition" | "class_definition", Some("name")) => Role::Def,
        ("keyword_argument", Some("name")) => Role::Skip("a keyword argument name"),
        ("parameters" | "lambda_parameters" | "list_splat_pattern" | "dictionary_splat_pattern" | "pattern_list"
        | "tuple_pattern" | "list_pattern" | "as_pattern_target" | "global_statement" | "nonlocal_statement", _) => {
            Role::Binding
        }
        ("default_parameter" | "typed_default_parameter", Some("name")) => Role::Binding,
        ("typed_parameter", f) if f != Some("type") => Role::Binding,
        ("assignment" | "augmented_assignment" | "for_statement" | "for_in_clause", Some("left")) => Role::Binding,
        ("named_expression", Some("name")) | ("aliased_import", Some("alias")) => Role::Binding,
        ("dotted_name", _) => python_dotted(parent),
        _ => plain_ref(node),
    }
}

/// An identifier in a dotted import path: only the imported name itself
/// (`from auth import login`) refers to a definition; the rest is a module.
fn python_dotted(dotted: Node) -> Role {
    let mut cursor = dotted.walk();
    let parts = dotted.named_children(&mut cursor).count();
    let Some(gp) = dotted.parent() else { return Role::Skip("a module path") };
    let field = field_of(gp, dotted);
    let imported_name = match (gp.kind(), field) {
        ("import_from_statement", Some("name")) => true,
        ("aliased_import", Some("name")) => gp.parent().is_some_and(|g| g.kind() == "import_from_statement"),
        _ => false,
    };
    if imported_name && parts == 1 {
        Role::Ref { import: true }
    } else {
        Role::Skip("a module path")
    }
}

/// Languages without hand-written rules: the shape of the parent decides.
fn generic(node: Node, parent: Node, field: Option<&str>) -> Role {
    let pk = parent.kind();
    let declares = pk.ends_with("declaration")
        || pk.ends_with("definition")
        || pk.contains("declarator")
        || pk.ends_with("specifier")
        || pk.contains("method")
        || pk.contains("function")
        || matches!(pk, "class" | "module");
    if field == Some("name") && declares {
        return Role::Def;
    }
    if pk.contains("parameter") {
        return Role::Binding;
    }
    if pk.contains("member") || pk.contains("field") || pk.contains("navigation") || pk.contains("selector")
        || pk.contains("property")
    {
        return Role::Member { call: false, assigned: false, object: None };
    }
    plain_ref(node)
}

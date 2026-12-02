//! What a source file defines and what it calls, read off its syntax tree.
//!
//! The check that runs after every edit needs more than the outline the rest
//! of Aura keeps: how many arguments each function takes, whether it is
//! public, and every call with the number of arguments it passes. One
//! tree-sitter parse per file gives all of that for Rust, TypeScript,
//! JavaScript and Python. Nothing here builds or runs code, so what it sees
//! is what is written: a call made through a trait object, a callback or a
//! name a macro builds is invisible to it.

use std::collections::HashSet;
use std::hash::{Hash, Hasher};

use tree_sitter::{Node, Parser, TreeCursor};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lang {
    Rust,
    TypeScript,
    Tsx,
    JavaScript,
    Python,
}

impl Lang {
    /// The language of a path, by its extension. `None` for anything the
    /// check doesn't read.
    pub fn of(path: &str) -> Option<Lang> {
        let name = path.rsplit('/').next().unwrap_or(path);
        let ext = name.rsplit_once('.')?.1;
        Some(match ext {
            "rs" => Lang::Rust,
            "ts" | "mts" | "cts" => Lang::TypeScript,
            "tsx" => Lang::Tsx,
            "js" | "jsx" | "mjs" | "cjs" => Lang::JavaScript,
            "py" => Lang::Python,
            _ => return None,
        })
    }

    fn grammar(self) -> tree_sitter::Language {
        match self {
            Lang::Rust => tree_sitter_rust::LANGUAGE.into(),
            Lang::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Lang::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Lang::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
            Lang::Python => tree_sitter_python::LANGUAGE.into(),
        }
    }

    pub fn is_script(self) -> bool {
        matches!(self, Lang::TypeScript | Lang::Tsx | Lang::JavaScript)
    }
}

/// What a call has to pass. Counts never include `self`/`this`.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Shape {
    /// Positional arguments a call must pass.
    pub required: usize,
    /// The most it may pass; `None` when it takes any number.
    pub max: Option<usize>,
    /// Takes a receiver, which a qualified call (`Type::m(x, ..)`,
    /// `Class.m(obj, ..)`) passes explicitly.
    pub has_self: bool,
    /// Python only: positional-or-keyword names, in order.
    pub names: Vec<String>,
    /// Python only: keyword-only names and whether each is required.
    pub kw_only: Vec<(String, bool)>,
    /// Python only: takes `**kwargs`.
    pub kw_rest: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
    Function,
    Method,
    /// A struct, enum, trait, class, interface or type alias.
    Type,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vis {
    Public,
    /// `pub(crate)`, `pub(super)`, `protected`.
    Restricted,
    Private,
    /// The language has no visibility the check can compare.
    Unknown,
}

impl Vis {
    fn rank(self) -> Option<u8> {
        match self {
            Vis::Public => Some(2),
            Vis::Restricted => Some(1),
            Vis::Private => Some(0),
            Vis::Unknown => None,
        }
    }

    /// True when `after` lets fewer places in than `self` did.
    pub fn narrowed_to(self, after: Vis) -> bool {
        matches!((self.rank(), after.rank()), (Some(b), Some(a)) if a < b)
    }
}

#[derive(Clone, Debug)]
pub struct Def {
    pub name: String,
    /// The impl, trait or class it belongs to, or the inline module path.
    pub container: Option<String>,
    pub kind: Kind,
    /// For a type, its constructor's shape when it has one.
    pub shape: Option<Shape>,
    pub vis: Vis,
    /// The visibility as written: `pub`, `pub(crate)`, `export`, or empty.
    pub vis_text: String,
    /// Hash of the definition with its own name left out, so a rename with
    /// an unchanged body is recognised as the same definition.
    pub masked: u64,
    /// Hash of the whole definition.
    pub text: u64,
    /// A test: `#[test]`, a pytest `test_*`, a `test(..)`/`it(..)` block.
    pub test: bool,
    /// Defined inside a function body, so nothing outside it can call it.
    pub local: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Form {
    /// `name(..)`
    Bare,
    /// `recv.name(..)`, with the receiver when it is a plain name.
    Member(Option<String>),
    /// `qual::name(..)`, with the last segment of the qualifier.
    Path(String),
    /// `new Name(..)`
    New,
}

#[derive(Clone, Debug)]
pub struct Call {
    pub name: String,
    pub form: Form,
    /// Positional arguments passed, receiver excluded.
    pub args: usize,
    pub keywords: Vec<String>,
    /// Passes `...xs`, `*args` or `**kw`, so its count can't be judged.
    pub splat: bool,
    pub line: usize,
    pub in_macro: bool,
    /// Index into [`Analysis::defs`] of the definition the call sits in.
    pub caller: Option<usize>,
}

/// A use of a name that isn't a call: an import, a type position, a base class.
#[derive(Clone, Debug)]
pub struct Ref {
    pub name: String,
    pub line: usize,
    pub import: bool,
    pub caller: Option<usize>,
}

#[derive(Clone, Debug, Default)]
pub struct Analysis {
    pub defs: Vec<Def>,
    pub calls: Vec<Call>,
    pub refs: Vec<Ref>,
    /// The text of each import/use statement (and JS `require` path), for
    /// telling which files can reach which.
    pub imports: Vec<String>,
    /// First line the parser couldn't read, when there is one.
    pub error_line: Option<usize>,
}

/// Parse `source` and read its definitions and calls. With `watch`, only
/// calls and references to those names are kept (definitions are always
/// kept); without it, every call is.
pub fn analyze(source: &str, lang: Lang, watch: Option<&HashSet<String>>) -> Option<Analysis> {
    let mut parser = Parser::new();
    parser.set_language(&lang.grammar()).ok()?;
    let tree = parser.parse(source, None)?;
    let root = tree.root_node();
    let commonjs = lang == Lang::JavaScript && (source.contains("module.exports") || source.contains("exports."));
    let mut w = Walker {
        src: source.as_bytes(),
        lang,
        watch,
        out: Analysis::default(),
        scopes: Vec::new(),
        stack: Vec::new(),
        decorators: Vec::new(),
        suites: Vec::new(),
        exported: HashSet::new(),
        commonjs,
    };
    w.visit(root, 0);
    if root.has_error() {
        w.out.error_line = first_error(root).map(|n| n.start_position().row + 1);
    }
    w.finish();
    Some(w.out)
}

const MAX_DEPTH: usize = 400;

enum Scope {
    /// An impl, trait or class; `inherits` when its members take their
    /// visibility from a trait. `def` is the type's own definition.
    Type { name: String, inherits: bool, def: Option<usize> },
    Fn,
    Mod(String),
}

struct Walker<'a> {
    src: &'a [u8],
    lang: Lang,
    watch: Option<&'a HashSet<String>>,
    out: Analysis,
    scopes: Vec<Scope>,
    stack: Vec<usize>,
    decorators: Vec<String>,
    suites: Vec<String>,
    exported: HashSet<String>,
    commonjs: bool,
}

/// Where a new definition sits.
struct Place {
    container: Option<String>,
    in_type: bool,
    inherits: bool,
    local: bool,
}

impl<'a> Walker<'a> {
    fn text(&self, node: Node) -> &'a str {
        node.utf8_text(self.src).unwrap_or("")
    }

    fn watched(&self, name: &str) -> bool {
        self.watch.is_none_or(|w| w.contains(name))
    }

    fn place(&self) -> Place {
        for scope in self.scopes.iter().rev() {
            match scope {
                Scope::Type { name, inherits, .. } => {
                    return Place { container: Some(name.clone()), in_type: true, inherits: *inherits, local: false };
                }
                Scope::Fn => return Place { container: None, in_type: false, inherits: false, local: true },
                Scope::Mod(_) => break,
            }
        }
        let mods: Vec<&str> = self
            .scopes
            .iter()
            .filter_map(|s| if let Scope::Mod(m) = s { Some(m.as_str()) } else { None })
            .collect();
        let container = if mods.is_empty() { None } else { Some(mods.join("::")) };
        Place { container, in_type: false, inherits: false, local: false }
    }

    fn visit(&mut self, node: Node, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        match self.lang {
            Lang::Rust => self.rust(node, depth),
            Lang::Python => self.python(node, depth),
            _ => self.script(node, depth),
        }
    }

    fn children(&mut self, node: Node, depth: usize) {
        let mut cursor: TreeCursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                self.visit(cursor.node(), depth + 1);
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Visit a function's signature and `body` as the inside of definition
    /// `i`: type names in the signature are uses too.
    fn inside(&mut self, i: usize, func: Node, body: Option<Node>, depth: usize) {
        self.scopes.push(Scope::Fn);
        self.stack.push(i);
        for field in ["parameters", "return_type", "type_parameters"] {
            if let Some(n) = func.child_by_field_name(field) {
                self.visit(n, depth + 1);
            }
        }
        if let Some(body) = body {
            self.visit(body, depth + 1);
        }
        self.stack.pop();
        self.scopes.pop();
    }

    #[allow(clippy::too_many_arguments)]
    fn push_def(&mut self, node: Node, name_node: Node, kind: Kind, shape: Option<Shape>, vis: Vis, vis_text: &str, test: bool) -> usize {
        let place = self.place();
        let name = self.text(name_node).to_string();
        let (s, e) = (node.start_byte(), node.end_byte());
        let (ns, ne) = (name_node.start_byte().max(s), name_node.end_byte().min(e));
        let masked = hash(&[&[kind as u8], &self.src[s..ns], &self.src[ne..e]]);
        let text = hash(&[&self.src[s..e]]);
        self.out.defs.push(Def {
            name,
            container: place.container,
            kind,
            shape,
            vis: if place.local { Vis::Private } else { vis },
            vis_text: vis_text.to_string(),
            masked,
            text,
            test,
            local: place.local,
        });
        self.out.defs.len() - 1
    }

    fn push_call(&mut self, name: &str, form: Form, args: usize, keywords: Vec<String>, splat: bool, line: usize, in_macro: bool) {
        if name.is_empty() || !self.watched(name) {
            return;
        }
        self.out.calls.push(Call {
            name: name.to_string(),
            form,
            args,
            keywords,
            splat,
            line,
            in_macro,
            caller: self.stack.last().copied(),
        });
    }

    fn push_ref(&mut self, node: Node, import: bool) {
        let name = self.text(node);
        if self.watch.is_none() || !self.watched(name) || (!import && is_own_name(node)) {
            return;
        }
        self.out.refs.push(Ref {
            name: name.to_string(),
            line: node.start_position().row + 1,
            import,
            caller: self.stack.last().copied(),
        });
    }

    /// Record an import statement and the watched names it brings in.
    fn import(&mut self, node: Node) {
        let text = self.text(node);
        self.out.imports.push(text.chars().take(400).collect());
        if self.watch.is_none() {
            return;
        }
        let mut found = Vec::new();
        collect_leaves(node, &mut found, &|k| matches!(k, "identifier" | "type_identifier"));
        for leaf in found {
            self.push_ref(leaf, true);
        }
    }

    fn finish(&mut self) {
        if self.lang.is_script() {
            for d in &mut self.out.defs {
                if self.commonjs && !d.local && d.container.is_none() {
                    d.vis = Vis::Unknown;
                } else if !d.local && d.container.is_none() && self.exported.contains(&d.name) {
                    d.vis = Vis::Public;
                    d.vis_text = "export".into();
                }
            }
        }
    }
}

mod python;
mod rust;
mod script;

fn count_args(args: Node) -> usize {
    let mut cursor = args.walk();
    args.named_children(&mut cursor)
        .filter(|a| !matches!(a.kind(), "line_comment" | "block_comment" | "attribute_item" | "comment"))
        .count()
}

/// True when `node` is the name its parent defines (`struct Foo`'s `Foo`).
fn is_own_name(node: Node) -> bool {
    node.parent()
        .and_then(|p| p.child_by_field_name("name"))
        .is_some_and(|n| n.id() == node.id())
}

fn collect_leaves<'t>(node: Node<'t>, out: &mut Vec<Node<'t>>, want: &dyn Fn(&str) -> bool) {
    let mut cursor = node.walk();
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        if want(n.kind()) {
            out.push(n);
            continue;
        }
        cursor.reset(n);
        if cursor.goto_first_child() {
            loop {
                stack.push(cursor.node());
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }
}

fn first_error(root: Node) -> Option<Node> {
    let mut stack = vec![root];
    let mut cursor = root.walk();
    while let Some(n) = stack.pop() {
        if n.is_error() || n.is_missing() {
            return Some(n);
        }
        if !n.has_error() {
            continue;
        }
        cursor.reset(n);
        let mut kids = Vec::new();
        if cursor.goto_first_child() {
            loop {
                kids.push(cursor.node());
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        // Earliest child first.
        stack.extend(kids.into_iter().rev());
    }
    None
}

fn hash(parts: &[&[u8]]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for p in parts {
        p.hash(&mut h);
    }
    h.finish()
}

//! Per-file extraction: definitions, references and imports.
//!
//! Each language is a small tree-sitter query. A file is parsed, the query is
//! run once, a compact `Facts` record is built and the syntax tree is dropped
//! straight away, so memory per worker is bounded by one file.

use crate::lang::Lang;
use std::collections::HashMap;
use tree_sitter::{Node, Parser, Query, QueryCursor, StreamingIterator};

// Definition kinds.
pub const D_FUNC: u8 = 1;
pub const D_TYPE: u8 = 2;
pub const D_CONST: u8 = 3;
pub const D_NS: u8 = 4;
pub const D_MACRO: u8 = 5;
pub const D_IMPL: u8 = 6;
/// A C# property: callable (a delegate property, its accessor bodies make calls) but not a method.
pub const D_PROP: u8 = 7;

// Reference kinds.
pub const R_CALL: u8 = 1;
pub const R_NEW: u8 = 2;
pub const R_TYPE: u8 = 3;
/// A type names a trait, interface or base class it implements or extends. The
/// enclosing definition is the implementer (for Rust, its `impl` block).
pub const R_IMPL: u8 = 4;
/// A procedure or function named as a value (passed as an argument, stored, returned):
/// `thread.create(worker)`. Binds only to callable definitions.
pub const R_FN: u8 = 5;

/// Bump when extraction changes what is stored; files are then re-indexed.
pub const EXTRACT_VERSION: &str = "12";

pub fn def_kind_name(k: u8) -> &'static str {
    match k {
        D_FUNC => "function",
        D_TYPE => "type",
        D_CONST => "constant",
        D_NS => "namespace",
        D_MACRO => "macro",
        D_IMPL => "impl",
        D_PROP => "property",
        _ => "symbol",
    }
}

/// Definitions that can be called or that contain calls.
pub fn is_callable(k: u8) -> bool {
    matches!(k, D_FUNC | D_MACRO | D_PROP)
}

pub fn def_kind_from_name(s: &str) -> Option<u8> {
    Some(match s {
        "function" | "func" | "method" => D_FUNC,
        "type" | "struct" | "class" => D_TYPE,
        "constant" | "const" => D_CONST,
        "namespace" => D_NS,
        "macro" => D_MACRO,
        "property" => D_PROP,
        _ => return None,
    })
}

pub const F_STATIC: u8 = 1;
/// A test function or test module, from its attributes. Test files are
/// recognised by path instead (`files.test`).
pub const F_TEST: u8 = 2;
/// A C# extension method (`this` on its first parameter): callable as `x.M(..)` too.
pub const F_EXT: u8 = 4;

pub struct Def {
    pub name: String,
    pub kind: u8,
    pub flags: u8,
    pub line: u32,
    pub end_line: u32,
    /// Index of the enclosing definition in the same file.
    pub parent: i32,
    /// Platforms the definition is built for (Odin `when` blocks); `plat::ALL` otherwise.
    pub plat: i64,
    /// C# namespace, dotted (`A.B`); `None` for the global namespace and other languages.
    pub ns: Option<String>,
    /// Accepted argument counts of a C# method or constructor, `min | max << 8`
    /// (max 255 = any number); -1 when unknown.
    pub arity: i32,
}

pub struct Ref {
    pub name: String,
    pub qual: Option<String>,
    pub kind: u8,
    pub line: u32,
    pub col: u32,
    /// Index of the enclosing definition, or -1.
    pub def: i32,
    /// Number of arguments at a C# call or `new`; -1 when unknown.
    pub argc: i32,
}

/// `using static T;`
pub const IMP_STATIC: u8 = 1;
/// `using A = X.Y;`
pub const IMP_ALIAS: u8 = 2;
/// `global using X;`: applies to the whole project.
pub const IMP_GLOBAL: u8 = 4;

/// A member of a type with the simple name of the type it holds or returns.
pub struct Member {
    pub owner: String,
    pub name: String,
    pub ty: String,
}

pub struct Import {
    pub alias: Option<String>,
    pub path: String,
    pub kind: u8,
}

pub struct Facts {
    pub defs: Vec<Def>,
    pub refs: Vec<Ref>,
    pub imports: Vec<Import>,
    /// C# declared member types: fields, properties and method return types.
    pub members: Vec<Member>,
    /// Platforms the whole file is built for, from its `#+build` lines.
    pub plat: i64,
}

impl Default for Facts {
    fn default() -> Self {
        Facts { defs: vec![], refs: vec![], imports: vec![], members: vec![], plat: crate::plat::ALL }
    }
}

impl Facts {
    /// Rough heap size, used for the in-flight byte budget.
    pub fn approx_bytes(&self) -> usize {
        self.defs.iter().map(|d| 64 + d.name.len()).sum::<usize>()
            + self.refs.iter().map(|r| 64 + r.name.len() + r.qual.as_ref().map_or(0, |q| q.len())).sum::<usize>()
            + self.imports.iter().map(|i| 48 + i.path.len()).sum::<usize>()
    }
}

/// A name used as the left side of a member access (`Limits.Max`): a type when no
/// variable has that name. Becomes `R_TYPE` once checked.
const R_USE: u8 = 200;
/// The same for the right-hand name of `Outer.Inner.Member`: a type nested in `Outer`.
const R_NEST: u8 = 201;

#[derive(Clone, Copy)]
enum Cap {
    Name,
    Def(u8),
    Ref(u8),
    Import,
    Alias,
    /// A name declared here (a parameter or local variable): it is not a procedure.
    Local,
    Skip,
}

struct LangQ {
    parser: Parser,
    query: Query,
    caps: Vec<Cap>,
}

pub struct Extractor {
    langs: HashMap<Lang, LangQ>,
    cursor: QueryCursor,
}

impl Extractor {
    pub fn new() -> Self {
        Extractor { langs: HashMap::new(), cursor: QueryCursor::new() }
    }

    fn lang(&mut self, l: Lang) -> &mut LangQ {
        self.langs.entry(l).or_insert_with(|| {
            let g = l.grammar();
            let mut parser = Parser::new();
            parser.set_language(&g).expect("grammar");
            let query = Query::new(&g, query_src(l)).unwrap_or_else(|e| panic!("{} query: {e}", l.name()));
            let caps = query
                .capture_names()
                .iter()
                .map(|n| match *n {
                    "name" => Cap::Name,
                    "import" => Cap::Import,
                    "alias" => Cap::Alias,
                    "def.function" => Cap::Def(D_FUNC),
                    "def.type" => Cap::Def(D_TYPE),
                    "def.const" => Cap::Def(D_CONST),
                    "def.ns" => Cap::Def(D_NS),
                    "def.macro" => Cap::Def(D_MACRO),
                    "def.impl" => Cap::Def(D_IMPL),
                    "def.property" => Cap::Def(D_PROP),
                    "ref.call" => Cap::Ref(R_CALL),
                    "ref.new" => Cap::Ref(R_NEW),
                    "ref.type" => Cap::Ref(R_TYPE),
                    "ref.use" => Cap::Ref(R_USE),
                    "ref.nested" => Cap::Ref(R_NEST),
                    "ref.impl" => Cap::Ref(R_IMPL),
                    "ref.fn" => Cap::Ref(R_FN),
                    "local" => Cap::Local,
                    _ => Cap::Skip,
                })
                .collect();
            LangQ { parser, query, caps }
        })
    }

    pub fn extract(&mut self, lang: Lang, src: &[u8]) -> Option<Facts> {
        self.lang(lang);
        let Extractor { langs, cursor: qc } = self;
        let lq = langs.get_mut(&lang)?;
        let tree = lq.parser.parse(src, None)?;
        let root = tree.root_node();
        let mut facts = Facts::default();
        if lang == Lang::Odin {
            facts.plat = crate::plat::from_build_tags(src);
        }
        // C#: the file-scoped namespace (`namespace A.B;`) covers the rest of the file.
        let file_ns = if lang == Lang::CSharp { cs_file_namespace(root, src) } else { None };
        let mut cs = CsTypes::default();
        // Open definitions: (end byte, index).
        let mut stack: Vec<(usize, i32)> = Vec::new();
        let mut locals: std::collections::HashSet<(i32, String)> = Default::default();
        let mut it = qc.matches(&lq.query, root, src);
        while let Some(m) = it.next() {
            let mut def: Option<(Node, u8)> = None;
            let mut name: Option<Node> = None;
            let mut rf: Option<(Node, u8)> = None;
            let mut imp: Option<Node> = None;
            let mut alias: Option<Node> = None;
            let mut local: Option<Node> = None;
            for c in m.captures() {
                match lq.caps[c.index as usize] {
                    Cap::Name => name = Some(c.node),
                    Cap::Def(k) => def = Some((c.node, k)),
                    Cap::Ref(k) => rf = Some((c.node, k)),
                    Cap::Import => imp = Some(c.node),
                    Cap::Alias => alias = Some(c.node),
                    Cap::Local => local = Some(c.node),
                    Cap::Skip => {}
                }
            }
            if let Some(n) = local {
                while stack.last().map_or(false, |&(end, _)| end <= n.start_byte()) {
                    stack.pop();
                }
                locals.insert((stack.last().map_or(-1, |&(_, i)| i), text(n, src).to_string()));
                continue;
            }
            if let (Some(n), Lang::CSharp) = (imp, lang) {
                if let Some(i) = cs_using(n, src) {
                    facts.imports.push(i);
                }
                continue;
            }
            if let Some(n) = imp {
                let path = text(n, src).trim_matches(|c| c == '"' || c == '<' || c == '>').to_string();
                let a = alias.map(|a| text(a, src).to_string()).or_else(|| default_alias(lang, &path));
                if !path.is_empty() {
                    facts.imports.push(Import { alias: a, path, kind: 0 });
                }
                continue;
            }
            if let Some((node, kind)) = def {
                let nm = match name {
                    Some(n) => text(n, src).to_string(),
                    None => match fallback_name(lang, node, src) {
                        Some(s) => s,
                        None => continue,
                    },
                };
                if nm.is_empty() {
                    continue;
                }
                // Odin enum members and similar are bare identifier children;
                // only the first one (after attributes) names the declaration.
                if lang == Lang::Odin && name.is_some() {
                    if let Some(p) = name.unwrap().prev_named_sibling() {
                        if p.kind() != "attributes" {
                            continue;
                        }
                    }
                }
                while stack.last().map_or(false, |&(end, _)| end <= node.start_byte()) {
                    stack.pop();
                }
                let parent = stack.last().map_or(-1, |&(_, i)| i);
                let idx = facts.defs.len() as i32;
                let mut flags = if lang == Lang::C && has_static(node, src) { F_STATIC } else { 0 };
                let inherited = if parent >= 0 { facts.defs[parent as usize].flags & F_TEST } else { 0 };
                if inherited != 0 || is_test_def(lang, node, src) {
                    flags |= F_TEST;
                }
                let (ns, arity) = if lang == Lang::CSharp {
                    let (ar, ext) = cs_arity(node, src);
                    if ext {
                        flags |= F_EXT;
                    }
                    (cs_namespace(node, src, &file_ns), ar)
                } else {
                    (None, -1)
                };
                let plat = match lang {
                    Lang::Odin => when_platforms(node, src),
                    Lang::C => c_platforms(node, src),
                    _ => crate::plat::ALL,
                };
                facts.defs.push(Def {
                    ns,
                    arity,
                    plat,
                    name: nm,
                    kind,
                    flags,
                    line: node.start_position().row as u32 + 1,
                    end_line: node.end_position().row as u32 + 1,
                    parent,
                });
                stack.push((node.end_byte(), idx));
            }
            // A match can carry both (a Rust `impl Trait for Type` is a
            // definition and a reference to the trait).
            if let Some((node, mut kind)) = rf {
                let nm = text(node, src);
                let mut used = false;
                let mut nested_qual = None;
                if kind == R_NEST {
                    // `Outer.Inner.X`: `Inner` is a type when `Outer` (or `Ns.Outer`) is written
                    // out as a name and no variable is called that.
                    let path = node.parent().and_then(|p| p.child_by_field_name("expression")).and_then(|e| dotted(e, src));
                    let first = path.as_deref().and_then(|d| d.split('.').next()).unwrap_or("");
                    if !nm.starts_with(|c: char| c.is_ascii_uppercase())
                        || !first.starts_with(|c: char| c.is_ascii_uppercase())
                        || cs.lookup(first, node, src).is_some()
                    {
                        continue;
                    }
                    kind = R_TYPE;
                    nested_qual = path;
                }
                if kind == R_USE {
                    // Only a capitalised name that is no local, parameter or member of this type.
                    if !nm.starts_with(|c: char| c.is_ascii_uppercase()) || cs.lookup(nm, node, src).is_some() {
                        continue;
                    }
                    kind = R_TYPE;
                    used = true;
                }
                if kind == R_FN && lang == Lang::CSharp && cs.lookup(nm, node, src).is_some() {
                    continue; // a local, parameter or field, not a method group
                }
                let callish = matches!(kind, R_CALL | R_FN);
                if nm.is_empty() || (!callish && is_primitive(lang, nm)) || (callish && is_builtin(lang, nm)) {
                    continue;
                }
                while stack.last().map_or(false, |&(end, _)| end <= node.start_byte()) {
                    stack.pop();
                }
                facts.refs.push(Ref {
                    name: nm.to_string(),
                    qual: if used {
                        None
                    } else if nested_qual.is_some() {
                        nested_qual
                    } else if lang == Lang::CSharp {
                        cs_qualifier(node, src, &mut cs)
                    } else {
                        qualifier(lang, node, src)
                    },
                    argc: if lang == Lang::CSharp && matches!(kind, R_CALL | R_NEW) { cs_argc(node) } else { -1 },
                    kind,
                    line: node.start_position().row as u32 + 1,
                    col: node.start_position().column as u32,
                    def: stack.last().map_or(-1, |&(_, i)| i),
                });
            }
        }
        if lang == Lang::CSharp {
            cs_collect_members(root, src, &mut facts.members);
        }
        // A name the same definition declares as a parameter or variable is not a procedure passed around.
        if !locals.is_empty() {
            facts.refs.retain(|r| r.kind != R_FN || !locals.contains(&(r.def, r.name.clone())));
        }
        Some(facts)
    }
}

/// Is this definition a test, judging by its attributes?
fn is_test_def(lang: Lang, node: Node, src: &[u8]) -> bool {
    match lang {
        // `@(test)` on a procedure.
        Lang::Odin => {
            let mut c = node.walk();
            node.children(&mut c).filter(|ch| ch.kind() == "attributes").any(|a| {
                let mut c2 = a.walk();
                a.children(&mut c2).any(|at| {
                    let mut c3 = at.walk();
                    let r = at.children(&mut c3).any(|id| id.kind() == "identifier" && text(id, src) == "test");
                    r
                })
            })
        }
        // `#[test]`, `#[tokio::test]`, `#[cfg(test)]` are attribute items just before the item.
        Lang::Rust => {
            let mut s = node.prev_sibling();
            while let Some(n) = s {
                match n.kind() {
                    "attribute_item" => {
                        if rust_attr_is_test(text(n, src)) {
                            return true;
                        }
                    }
                    "line_comment" | "block_comment" => {}
                    _ => break,
                }
                s = n.prev_sibling();
            }
            false
        }
        // `[Test]`, `[Fact]`, `[TestMethod]`, `[TestClass]` ...
        Lang::CSharp => {
            const NAMES: &[&str] = &[
                "Test", "TestCase", "TestCaseSource", "Fact", "Theory", "TestMethod", "DataTestMethod", "TestClass",
                "TestFixture", "SetUp", "TearDown", "OneTimeSetUp", "OneTimeTearDown", "ClassInitialize",
                "TestInitialize", "ClassCleanup", "TestCleanup", "SetUpFixture",
            ];
            let mut c = node.walk();
            let lists: Vec<Node> = node.children(&mut c).filter(|ch| ch.kind() == "attribute_list").collect();
            lists.iter().any(|l| {
                let mut c2 = l.walk();
                let r = l.children(&mut c2).filter(|a| a.kind() == "attribute").any(|a| {
                    let t = a.child_by_field_name("name").map_or("", |n| text(n, src));
                    let last = t.rsplit('.').next().unwrap_or(t);
                    NAMES.contains(&last.strip_suffix("Attribute").unwrap_or(last))
                });
                r
            })
        }
        Lang::C => false,
    }
}

fn rust_attr_is_test(attr: &str) -> bool {
    let inner = attr.trim().trim_start_matches('#').trim_start_matches('!').trim_start_matches('[').trim_end_matches(']');
    let path: String = inner.chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == ':').collect();
    if path == "test" || path == "bench" || path.ends_with("::test") {
        return true;
    }
    if path == "cfg" {
        let words: Vec<&str> = inner.split(|c: char| !(c.is_alphanumeric() || c == '_')).collect();
        return words.contains(&"test") && !words.contains(&"not");
    }
    false
}

/// The platforms an Odin definition is built for, from the `when ODIN_OS ==`
/// blocks around it.
fn when_platforms(node: Node, src: &[u8]) -> i64 {
    use crate::plat::{self, ALL};
    let mut set = ALL;
    let mut cur = node;
    while let Some(p) = cur.parent() {
        if p.kind() == "when_statement" {
            let first = p.named_child(0);
            match cur.kind() {
                "block" => {
                    if let Some(m) = first.and_then(|c| when_cond(c, src)) {
                        set &= m;
                    }
                }
                "else_when_clause" | "else_clause" => {
                    // Taken when no earlier branch was.
                    let mut earlier = first.and_then(|c| when_cond(c, src));
                    let mut w = p.walk();
                    for sib in p.children(&mut w) {
                        if sib.id() == cur.id() {
                            break;
                        }
                        if sib.kind() == "else_when_clause" {
                            earlier = match (earlier, sib.named_child(0).and_then(|c| when_cond(c, src))) {
                                (Some(a), Some(b)) => Some(a | b),
                                _ => None,
                            };
                        }
                    }
                    if let Some(e) = earlier {
                        set &= plat::not(e);
                    }
                    if cur.kind() == "else_when_clause" {
                        if let Some(m) = cur.named_child(0).and_then(|c| when_cond(c, src)) {
                            set &= m;
                        }
                    }
                }
                _ => {}
            }
        }
        cur = p;
    }
    set
}

/// The platforms a C definition is compiled for, from the `#if` / `#ifdef` /
/// `#elif` / `#else` blocks around it. Only platform macros are understood
/// (`_WIN32`, `__linux__`, `__x86_64__`, `CONFIG_ARM64`, ...); any other
/// condition leaves the definition unrestricted.
fn c_platforms(node: Node, src: &[u8]) -> i64 {
    use crate::plat::{self, ALL};
    let mut set = ALL;
    let mut cur = node;
    while let Some(p) = cur.parent() {
        let is = |f: &str| p.child_by_field_name(f).map_or(false, |c| c.id() == cur.id());
        if matches!(p.kind(), "preproc_ifdef" | "preproc_if" | "preproc_elif") {
            if is("alternative") {
                // Reached through the `#elif` / `#else` of this block: its test failed.
                // Only an exact condition can be turned around.
                if let Some((m, true)) = c_branch_cond(p, src) {
                    set &= plat::not(m);
                }
            } else if !is("condition") && !is("name") {
                if let Some((m, _)) = c_branch_cond(p, src) {
                    set &= m;
                }
            }
        }
        cur = p;
    }
    set
}

/// The platforms where the test of a `preproc_if*` node holds, and whether
/// that set is exact (false: the test also depends on things we do not know,
/// so the set only bounds it from above).
fn c_branch_cond(p: Node, src: &[u8]) -> Option<(i64, bool)> {
    match p.kind() {
        "preproc_ifdef" => {
            let m = crate::plat::c_macro(text(p.child_by_field_name("name")?, src))?;
            let mut c = p.walk();
            let neg = p.children(&mut c).next().map_or(false, |t| t.kind() == "#ifndef");
            Some((if neg { crate::plat::not(m) } else { m }, true))
        }
        _ => c_cond(p.child_by_field_name("condition")?, src),
    }
}

fn c_cond(n: Node, src: &[u8]) -> Option<(i64, bool)> {
    use crate::plat;
    match n.kind() {
        "parenthesized_expression" => c_cond(n.named_child(0)?, src),
        "preproc_defined" => Some((plat::c_macro(text(n.named_child(0)?, src))?, true)),
        "identifier" => Some((plat::c_macro(text(n, src))?, true)),
        "call_expression" => {
            // `IS_ENABLED(CONFIG_X)`, `IS_BUILTIN(CONFIG_X)`
            let f = text(n.child_by_field_name("function")?, src);
            if matches!(f, "IS_ENABLED" | "IS_BUILTIN" | "IS_MODULE") {
                Some((plat::c_macro(text(n.child_by_field_name("arguments")?.named_child(0)?, src))?, true))
            } else {
                None
            }
        }
        "unary_expression" => {
            let op = n.child_by_field_name("operator").map(|o| text(o, src))?;
            match (op, c_cond(n.child_by_field_name("argument")?, src)) {
                ("!", Some((a, true))) => Some((plat::not(a), true)),
                _ => None,
            }
        }
        "binary_expression" => {
            let op = n.child_by_field_name("operator").map(|o| text(o, src))?;
            let (l, r) = (c_cond(n.child_by_field_name("left")?, src), c_cond(n.child_by_field_name("right")?, src));
            match (op, l, r) {
                ("&&", Some((a, ea)), Some((b, eb))) => Some((a & b, ea && eb)),
                // The part we do not know can only narrow it further.
                ("&&", Some((a, _)), None) | ("&&", None, Some((a, _))) => Some((a, false)),
                ("||", Some((a, ea)), Some((b, eb))) => Some((a | b, ea && eb)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// The platforms where a `when` condition holds, when it only uses
/// `ODIN_OS` / `ODIN_ARCH` comparisons joined by `&&`, `||` and `!`.
fn when_cond(n: Node, src: &[u8]) -> Option<i64> {
    use crate::plat;
    match n.kind() {
        "parenthesized_expression" => when_cond(n.named_child(0)?, src),
        "unary_expression" => {
            let t = text(n, src).trim_start();
            if t.starts_with('!') {
                Some(plat::not(when_cond(n.named_child(0)?, src)?))
            } else {
                None
            }
        }
        "binary_expression" => {
            let (l, r) = (n.named_child(0)?, n.named_child(1)?);
            let between = std::str::from_utf8(&src[l.end_byte()..r.start_byte()]).unwrap_or("").trim();
            match between {
                "&&" => Some(when_cond(l, src)? & when_cond(r, src)?),
                "||" => Some(when_cond(l, src)? | when_cond(r, src)?),
                "==" | "!=" => {
                    let var = text(l, src);
                    let member = if r.kind() == "member_expression" { text(r.named_child(0)?, src) } else { return None };
                    let m = plat::when_operand(var, member)?;
                    Some(if between == "==" { m } else { plat::not(m) })
                }
                _ => None,
            }
        }
        _ => None,
    }
}

// ---- C#: namespaces, arity, usings, receiver types ---------------------------

fn cs_file_namespace(root: Node, src: &[u8]) -> Option<String> {
    let mut c = root.walk();
    let found = root
        .children(&mut c)
        .find(|n| n.kind() == "file_scoped_namespace_declaration")
        .and_then(|n| n.child_by_field_name("name"))
        .map(|n| text(n, src).to_string());
    found
}

/// The namespace a definition is in: the file-scoped one plus every
/// `namespace X { }` around it (a namespace definition is not in itself).
fn cs_namespace(node: Node, src: &[u8], file_ns: &Option<String>) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut cur = node.parent();
    while let Some(p) = cur {
        if p.kind() == "namespace_declaration" {
            if let Some(n) = p.child_by_field_name("name") {
                parts.push(text(n, src).to_string());
            }
        }
        cur = p.parent();
    }
    parts.reverse();
    if let Some(f) = file_ns {
        // A file-scoped namespace declares itself; do not put it inside itself.
        if node.kind() != "file_scoped_namespace_declaration" {
            parts.insert(0, f.clone());
        }
    }
    if parts.is_empty() { None } else { Some(parts.join(".")) }
}

/// `(min | max << 8, is_extension)` for a method, constructor or local function.
fn cs_arity(node: Node, src: &[u8]) -> (i32, bool) {
    if !matches!(node.kind(), "method_declaration" | "constructor_declaration" | "local_function_statement") {
        return (-1, false);
    }
    let Some(pl) = node.child_by_field_name("parameters") else { return (-1, false) };
    let (mut min, mut max, mut ext, mut params) = (0i32, 0i32, false, false);
    let mut c = pl.walk();
    for (i, p) in pl.children(&mut c).filter(|p| p.kind() == "parameter").enumerate() {
        let t = text(p, src);
        if t.starts_with("this ") && i == 0 {
            ext = true;
        }
        max += 1;
        if !t.contains('=') {
            min += 1;
        }
    }
    // The grammar puts a `params` array directly in the list, not in a `parameter`.
    let mut c = pl.walk();
    if pl.children(&mut c).any(|p| p.kind() == "params" || (p.kind() != "parameter" && text(p, src) == "params")) {
        params = true;
    }
    if params {
        max = 255;
    }
    (min | (max.min(255) << 8), ext)
}

/// Arguments at the call or `new` whose name is `n`.
fn cs_argc(n: Node) -> i32 {
    let mut cur = n.parent();
    for _ in 0..4 {
        let Some(p) = cur else { return -1 };
        match p.kind() {
            "invocation_expression" | "object_creation_expression" => {
                return match p.child_by_field_name("arguments") {
                    Some(a) => {
                        let mut c = a.walk();
                        let k = a.children(&mut c).filter(|x| x.kind() == "argument").count() as i32;
                        k
                    }
                    None => 0,
                };
            }
            _ => cur = p.parent(),
        }
    }
    -1
}

/// `using X;`, `using static X.T;`, `using A = X.Y;`, `global using X;`.
fn cs_using(n: Node, src: &[u8]) -> Option<Import> {
    let mut kind = 0u8;
    let mut c = n.walk();
    for ch in n.children(&mut c) {
        match ch.kind() {
            "static" => kind |= IMP_STATIC,
            "global" => kind |= IMP_GLOBAL,
            _ => {}
        }
    }
    let alias = n.child_by_field_name("name").map(|a| text(a, src).to_string());
    if alias.is_some() {
        kind |= IMP_ALIAS;
    }
    let mut c = n.walk();
    let target = n
        .children(&mut c)
        .filter(|x| matches!(x.kind(), "identifier" | "qualified_name" | "generic_name") && Some(x.id()) != n.child_by_field_name("name").map(|a| a.id()))
        .last()?;
    let path = text(target, src).to_string();
    if path.is_empty() {
        return None;
    }
    Some(Import { alias, path, kind })
}

/// Collections whose single type argument is the element type.
const CS_SEQUENCES: &[&str] = &[
    "List", "IList", "IEnumerable", "ICollection", "IReadOnlyList", "IReadOnlyCollection", "HashSet", "ISet",
    "IReadOnlySet", "Queue", "Stack", "Collection", "ReadOnlyCollection", "ImmutableArray", "ImmutableList",
    "ImmutableHashSet", "IAsyncEnumerable", "Span", "ReadOnlySpan", "Memory", "ReadOnlyMemory", "ConcurrentBag",
    "ConcurrentQueue", "ConcurrentStack", "BlockingCollection", "LinkedList", "SortedSet", "ObservableCollection",
];
/// Maps whose second type argument is what an indexer returns.
const CS_MAPS: &[&str] = &[
    "Dictionary", "IDictionary", "IReadOnlyDictionary", "ConcurrentDictionary", "SortedDictionary", "ImmutableDictionary",
];

/// The base name of a type string: `List[Foo]` is `List`, `[][Foo]` is `[]`.
pub fn ty_base(t: &str) -> &str {
    if t.starts_with("[]") {
        return "[]";
    }
    match t.find(|c| c == '[' || c == '{' || c == '(') {
        Some(i) => &t[..i],
        None => t,
    }
}

/// The element type of a type string and how it was written: `[` is a sequence
/// (it can be enumerated), `{` a map (only its indexer returns the value type).
pub fn ty_elem(t: &str) -> Option<(char, &str)> {
    let (i, close) = if let Some(r) = t.strip_prefix("[]") {
        if !(r.starts_with('[') && r.ends_with(']')) {
            return None;
        }
        (2, ']')
    } else {
        let i = t.find(|c| c == '[' || c == '{')?;
        (i, if t.as_bytes()[i] == b'[' { ']' } else { '}' })
    };
    let open = t.as_bytes()[i] as char;
    if t.ends_with(close) && t.len() > i + 2 {
        Some((open, &t[i + 1..t.len() - 1]))
    } else {
        None
    }
}

/// The type arguments of a generic type string: `Box(A,B(C))` gives `A` and `B(C)`.
pub fn ty_args(t: &str) -> Vec<&str> {
    let Some(i) = t.find('(') else { return vec![] };
    if !t.ends_with(')') || t.starts_with("[]") {
        return vec![];
    }
    let inner = &t[i + 1..t.len() - 1];
    let (mut out, mut depth, mut from) = (vec![], 0i32, 0);
    for (k, ch) in inner.char_indices() {
        match ch {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                out.push(&inner[from..k]);
                from = k + 1;
            }
            _ => {}
        }
    }
    out.push(&inner[from..]);
    out
}

/// The type of a C# type expression as a string: the simple name (`Foo<T>` and
/// `A.Foo` are `Foo`), with the element type of a collection in brackets
/// (`List<Foo>` is `List[Foo]`, `Foo[]` is `[][Foo]`, a map is `Dictionary{Foo}`;
/// any other generic keeps its arguments: `Box<A,B>` is `Box(A,B)`).
/// Built-in types keep a name no definition has, so a call on them binds to nothing.
fn cs_type_name(t: Node, src: &[u8]) -> Option<String> {
    match t.kind() {
        "identifier" => Some(text(t, src).to_string()),
        "generic_name" => {
            let mut c = t.walk();
            let name = t.children(&mut c).find(|x| x.kind() == "identifier").map(|x| text(x, src).to_string())?;
            let mut c2 = t.walk();
            let args: Vec<Node> = match t.children(&mut c2).find(|x| x.kind() == "type_argument_list") {
                Some(a) => {
                    let mut c3 = a.walk();
                    a.named_children(&mut c3).collect()
                }
                None => vec![],
            };
            if args.len() == 1 && CS_SEQUENCES.contains(&name.as_str()) {
                if let Some(e) = cs_type_name(args[0], src) {
                    return Some(format!("{name}[{e}]"));
                }
            } else if args.len() == 2 && CS_MAPS.contains(&name.as_str()) {
                if let Some(e) = cs_type_name(args[1], src) {
                    return Some(format!("{name}{{{e}}}"));
                }
            }
            let named: Option<Vec<String>> = args.iter().map(|a| cs_type_name(*a, src)).collect();
            match named {
                Some(v) if !v.is_empty() => Some(format!("{name}({})", v.join(","))),
                _ => Some(name),
            }
        }
        "qualified_name" => cs_type_name(t.child_by_field_name("name")?, src),
        // `(Foo a, Bar b)`: `ValueTuple(a:Foo,b:Bar)`; an unnamed element is `:Foo`, one we
        // cannot name is `?`.
        "tuple_type" => {
            let mut c = t.walk();
            let parts: Vec<String> = t
                .named_children(&mut c)
                .filter(|e| e.kind() == "tuple_element")
                .map(|e| {
                    let ty = e.child_by_field_name("type").and_then(|x| cs_type_name(x, src)).unwrap_or_else(|| "?".into());
                    format!("{}:{ty}", e.child_by_field_name("name").map_or("", |n| text(n, src)))
                })
                .collect();
            if parts.len() < 2 { None } else { Some(format!("ValueTuple({})", parts.join(","))) }
        }
        "nullable_type" => cs_type_name(t.named_child(0)?, src),
        "predefined_type" => Some(text(t, src).to_string()),
        "array_type" => match t.child_by_field_name("type").and_then(|e| cs_type_name(e, src)) {
            Some(e) => Some(format!("[][{e}]")),
            None => Some("[]".to_string()),
        },
        _ => None,
    }
}

/// The type a `var` declarator is initialised with, when it says so
/// (`new T(..)`, `(T)x`, `x as T`).
fn cs_init_type(decl: Node, src: &[u8]) -> Option<String> {
    let mut c = decl.walk();
    let init = decl.children(&mut c).find(|x| {
        matches!(x.kind(), "object_creation_expression" | "cast_expression" | "as_expression")
    })?;
    match init.kind() {
        "object_creation_expression" | "cast_expression" => cs_type_name(init.child_by_field_name("type")?, src),
        _ => cs_type_name(init.child_by_field_name("right")?, src),
    }
}

/// `@v:start:end` stands for the type of the expression at that range, to be worked
/// out when a name is looked up (`var x = Make();`).
fn init_marker(decl: Node, name: Node, kind: &str) -> Option<String> {
    let mut c = decl.walk();
    let init = decl.named_children(&mut c).filter(|x| x.id() != name.id()).last()?;
    let init = if init.kind() == "equals_value_clause" { init.named_child(0)? } else { init };
    Some(format!("@{kind}:{}:{}", init.start_byte(), init.end_byte()))
}

/// `@l:start:end`: the first parameter of the lambda at that range.
fn lambda_marker(param: Node) -> Option<String> {
    let mut cur = param.parent();
    for _ in 0..2 {
        let n = cur?;
        if n.kind() == "lambda_expression" {
            // Only the first parameter is the element of a sequence method.
            if param.kind() == "parameter" && param.prev_named_sibling().is_some() {
                return None;
            }
            return Some(format!("@l:{}:{}", n.start_byte(), n.end_byte()));
        }
        cur = n.parent();
    }
    None
}

/// Library methods that return the type they are given: `GetRequiredService<T>()`.
const CS_RETURNS_TYPE_ARG: &[&str] = &[
    "GetService", "GetRequiredService", "GetKeyedService", "GetRequiredKeyedService", "Deserialize", "DeserializeAsync",
    "ReadFromJsonAsync", "GetFromJsonAsync", "As", "Resolve", "ResolveRequired", "FindObjectOfType", "GetComponent",
];

/// Sequence methods whose lambda gets the element as its first argument.
const CS_ELEM_LAMBDAS: &[&str] = &[
    "Where", "Select", "SelectMany", "Any", "All", "First", "FirstOrDefault", "Single", "SingleOrDefault", "Last",
    "LastOrDefault", "Count", "Sum", "Min", "Max", "OrderBy", "OrderByDescending", "ThenBy", "ThenByDescending",
    "GroupBy", "TakeWhile", "SkipWhile", "ForEach", "Find", "FindAll", "Exists", "RemoveAll", "ToDictionary",
    "ToLookup", "Average", "FindIndex", "TrueForAll",
];

/// Declared types of names in a C# scope.
#[derive(Default)]
struct CsTypes {
    /// per method-like node: name -> [(position, type)]
    locals: HashMap<usize, HashMap<String, Vec<(usize, String)>>>,
    /// per type declaration: member name -> type
    members: HashMap<usize, HashMap<String, String>>,
    /// nesting of lazy lookups, to stop a variable defined by itself
    busy: u32,
}

/// The variables a `(a, b, (c, _))` pattern declares, with their path of positions
/// (`"0"`, `"1.0"`); a discard declares nothing.
fn tuple_names(tp: Node) -> Vec<(String, Node)> {
    fn walk<'a>(tp: Node<'a>, prefix: &str, out: &mut Vec<(String, Node<'a>)>) {
        let mut c = tp.walk();
        for (i, x) in tp.named_children(&mut c).enumerate() {
            let path = if prefix.is_empty() { i.to_string() } else { format!("{prefix}.{i}") };
            match x.kind() {
                "identifier" => out.push((path, x)),
                "tuple_pattern" => walk(x, &path, out),
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    walk(tp, "", &mut out);
    out
}

/// The steps (`#0`, `#1`) that a tuple path `1.0` follows.
fn tuple_steps(path: &str) -> Vec<String> {
    path.split('.').map(|i| format!("#{i}")).collect()
}

/// What a pattern variable is matched against: an expression whose type is the value, or a type
/// named in a pattern, then the members (`P`) and tuple positions (`#0`) followed from it.
enum PatBase<'a> {
    Expr(Node<'a>),
    Ty(Node<'a>),
}

/// For a pattern inside `is`, a `switch` arm or a `case`, what it matches. A positional
/// pattern with a type (`Point(var x, _)`) calls a `Deconstruct` and has no known shape.
fn pattern_base<'a>(pat: Node<'a>, src: &[u8]) -> Option<(PatBase<'a>, Vec<String>)> {
    let mut segs: Vec<String> = Vec::new();
    let mut cur = pat;
    loop {
        let p = cur.parent()?;
        match p.kind() {
            "subpattern" => {
                let clause = p.parent()?;
                let rp = clause.parent().filter(|r| r.kind() == "recursive_pattern")?;
                let seg = if clause.kind() == "property_pattern_clause" {
                    let nm = p.named_child(0).filter(|n| n.kind() == "identifier" && n.id() != cur.id())?;
                    text(nm, src).to_string()
                } else {
                    let mut c = clause.walk();
                    let i = clause.named_children(&mut c).position(|x| x.id() == p.id())?;
                    format!("#{i}")
                };
                segs.insert(0, seg);
                if let Some(t) = rp.child_by_field_name("type") {
                    if segs[0].starts_with('#') {
                        return None;
                    }
                    return Some((PatBase::Ty(t), segs));
                }
                cur = rp;
            }
            "switch_expression_arm" => return Some((PatBase::Expr(p.parent()?.named_child(0)?), segs)),
            "is_pattern_expression" => return Some((PatBase::Expr(p.child_by_field_name("expression")?), segs)),
            "switch_section" => {
                let st = p.parent()?.parent()?;
                return Some((PatBase::Expr(st.child_by_field_name("value")?), segs));
            }
            _ => return None,
        }
    }
}

/// `@pm:start:end:P.#0` (the value of the expression, then members) or `@pn:start:end:P` (a
/// type written in the pattern, then members) for a pattern variable; see `PatBase`.
fn pattern_marker(pat: Node, src: &[u8]) -> Option<String> {
    let (base, segs) = pattern_base(pat, src)?;
    let (k, n) = match base {
        PatBase::Expr(n) => ("pm", n),
        PatBase::Ty(n) => ("pn", n),
    };
    Some(format!("@{k}:{}:{}:{}", n.start_byte(), n.end_byte(), segs.join(".")))
}

/// `(var a, (var b, _)) = e;`: the variable `decl` is item `0`, `1.0`.. of `e`.
fn deconstruct_marker(decl: Node) -> Option<String> {
    let mut path: Vec<usize> = Vec::new();
    let mut cur = decl;
    loop {
        let arg = cur.parent().filter(|a| a.kind() == "argument")?;
        let tup = arg.parent().filter(|t| t.kind() == "tuple_expression")?;
        let mut c = tup.walk();
        path.insert(0, tup.named_children(&mut c).position(|x| x.id() == arg.id())?);
        match tup.parent() {
            Some(a) if a.kind() == "assignment_expression" && a.child_by_field_name("left").map(|l| l.id()) == Some(tup.id()) => {
                let r = a.child_by_field_name("right")?;
                let p: Vec<String> = path.iter().map(|i| i.to_string()).collect();
                return Some(format!("@t{}:{}:{}", p.join("."), r.start_byte(), r.end_byte()));
            }
            Some(a) if a.kind() == "argument" => cur = tup,
            _ => return None,
        }
    }
}

fn scan_locals(root: Node, src: &[u8]) -> HashMap<String, Vec<(usize, String)>> {
    let mut out: HashMap<String, Vec<(usize, String)>> = HashMap::new();
    let mut add = |name: Node, ty: Option<String>, pos: usize| {
        if let Some(t) = ty {
            out.entry(text(name, src).to_string()).or_default().push((pos, t));
        }
    };
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        match n.kind() {
            "parameter" => {
                match (n.child_by_field_name("type"), n.child_by_field_name("name")) {
                    (Some(t), Some(nm)) => add(nm, cs_type_name(t, src), n.start_byte()),
                    // `x => ..` and `(x) => ..`: a lambda's first parameter.
                    (None, Some(nm)) => add(nm, lambda_marker(n), n.start_byte()),
                    _ => {}
                }
            }
            "implicit_parameter" => add(n, lambda_marker(n), n.start_byte()),
            "variable_declaration" => {
                let t = n.child_by_field_name("type");
                let implicit = t.map_or(true, |t| t.kind() == "implicit_type");
                let mut c = n.walk();
                for d in n.children(&mut c).filter(|x| x.kind() == "variable_declarator") {
                    // `var (a, b) = Pair();`
                    let mut cd = d.walk();
                    if let Some(tp) = d.children(&mut cd).find(|x| x.kind() == "tuple_pattern") {
                        if implicit {
                            for (path, nm) in tuple_names(tp) {
                                add(nm, init_marker(d, tp, &format!("t{path}")), d.start_byte());
                            }
                        }
                        continue;
                    }
                    if let Some(nm) = d.child_by_field_name("name") {
                        let ty = if implicit { cs_init_type(d, src).or_else(|| init_marker(d, nm, "v")) } else { t.and_then(|t| cs_type_name(t, src)) };
                        add(nm, ty, d.start_byte());
                    }
                }
            }
            "foreach_statement" | "catch_declaration" | "declaration_pattern" | "declaration_expression" => {
                let t = n.child_by_field_name("type");
                let nm = n.child_by_field_name("left").or_else(|| n.child_by_field_name("name"));
                // `foreach (var (k, v) in pairs)`
                if let (Some(nm), "foreach_statement") = (nm.filter(|x| x.kind() == "tuple_pattern"), n.kind()) {
                    if let Some(r) = n.child_by_field_name("right") {
                        for (path, nm) in tuple_names(nm) {
                            add(nm, Some(format!("@et{path}:{}:{}", r.start_byte(), r.end_byte())), n.start_byte());
                        }
                    }
                } else if let (Some(t), Some(nm)) = (t, nm) {
                    if t.kind() != "implicit_type" {
                        add(nm, cs_type_name(t, src), n.start_byte());
                    } else if n.kind() == "declaration_pattern" && nm.kind() == "identifier" {
                        // `o is var x`, `{ Name: var n }`, `(var a, _)`, `case var v:`
                        if let Some(m) = pattern_marker(n, src) {
                            add(nm, Some(m), n.start_byte());
                        }
                    } else if n.kind() == "declaration_expression" && nm.kind() == "identifier" {
                        // `(var a, var b) = Pair();` takes item i of the value; `Try(out var x)`: the
                        // type of that parameter of the method.
                        let m = deconstruct_marker(n).unwrap_or_else(|| format!("@o:{}:{}", n.start_byte(), n.end_byte()));
                        add(nm, Some(m), n.start_byte());
                    } else if n.kind() == "foreach_statement" && nm.kind() == "identifier" {
                        // `foreach (var f in xs)`: the element of `xs`.
                        if let Some(r) = n.child_by_field_name("right") {
                            add(nm, Some(format!("@e:{}:{}", r.start_byte(), r.end_byte())), n.start_byte());
                        }
                    }
                }
            }
            // `o is Foo { .. } g`: `g` is a `Foo`, or what `o` is.
            "recursive_pattern" => {
                if let Some(nm) = n.child_by_field_name("name") {
                    match n.child_by_field_name("type") {
                        Some(t) => add(nm, cs_type_name(t, src), n.start_byte()),
                        None => add(nm, pattern_marker(n, src), n.start_byte()),
                    }
                }
            }
            "class_declaration" | "struct_declaration" | "record_declaration" | "interface_declaration" => {
                if n.id() != root.id() {
                    continue; // a nested type has its own members
                }
            }
            _ => {}
        }
        let mut c = n.walk();
        for ch in n.children(&mut c) {
            stack.push(ch);
        }
    }
    out
}

fn scan_members(class: Node, src: &[u8]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut c = class.walk();
    for ch in class.children(&mut c) {
        match ch.kind() {
            // Record / primary-constructor parameters.
            "parameter_list" => {
                let mut c2 = ch.walk();
                for p in ch.children(&mut c2).filter(|x| x.kind() == "parameter") {
                    if let (Some(t), Some(n)) = (p.child_by_field_name("type"), p.child_by_field_name("name")) {
                        if let Some(t) = cs_type_name(t, src) {
                            out.insert(text(n, src).to_string(), t);
                        }
                    }
                }
            }
            "declaration_list" => {
                let mut c2 = ch.walk();
                for m in ch.children(&mut c2) {
                    match m.kind() {
                        "field_declaration" | "event_field_declaration" => {
                            let mut c3 = m.walk();
                            for vd in m.children(&mut c3).filter(|x| x.kind() == "variable_declaration") {
                                let t = vd.child_by_field_name("type").and_then(|t| cs_type_name(t, src));
                                let mut c4 = vd.walk();
                                for d in vd.children(&mut c4).filter(|x| x.kind() == "variable_declarator") {
                                    if let (Some(t), Some(n)) = (&t, d.child_by_field_name("name")) {
                                        out.insert(text(n, src).to_string(), t.clone());
                                    }
                                }
                            }
                        }
                        "property_declaration" => {
                            if let (Some(t), Some(n)) = (m.child_by_field_name("type"), m.child_by_field_name("name")) {
                                if let Some(t) = cs_type_name(t, src) {
                                    out.insert(text(n, src).to_string(), t);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    out
}

impl CsTypes {
    /// The type of a variable declared with `@v`, `@e` or `@l` (see `init_marker`),
    /// as a type string or a `~` chain.
    fn lazy(&mut self, marker: &str, at: Node, src: &[u8]) -> Option<String> {
        if self.busy >= 6 {
            return None;
        }
        let mut it = marker[1..].split(':');
        let kind = it.next()?;
        let (a, b): (usize, usize) = (it.next()?.parse().ok()?, it.next()?.parse().ok()?);
        let mut root = at;
        while let Some(p) = root.parent() {
            root = p;
        }
        let node = root.descendant_for_byte_range(a, b)?;
        self.busy += 1;
        let r = match kind {
            "v" => cs_chain(node, node, src, self, 0).map(|c| chain_string(c, &[])),
            "e" => cs_chain(node, node, src, self, 0).map(|c| chain_string(c, &["<>"])),
            // `var (a, b) = e;`: item i of `e`. `foreach (var (k, v) in e)`: item i of its element.
            k if k.starts_with("et") => {
                let mut steps = vec!["<>".to_string()];
                steps.extend(tuple_steps(&k[2..]));
                cs_chain(node, node, src, self, 0).map(|c| chain_string(c, &steps.iter().map(|s| s.as_str()).collect::<Vec<_>>()))
            }
            k if k.starts_with('t') => {
                let steps = tuple_steps(&k[1..]);
                cs_chain(node, node, src, self, 0).map(|c| chain_string(c, &steps.iter().map(|s| s.as_str()).collect::<Vec<_>>()))
            }
            // A pattern variable: the matched value (or the type the pattern names), then members.
            "pm" | "pn" => {
                let segs: Vec<&str> = it.next().unwrap_or("").split('.').filter(|s| !s.is_empty()).collect();
                let base = if kind == "pm" { cs_chain(node, node, src, self, 0)? } else { (cs_type_name(node, src)?, vec![], true) };
                Some(chain_string(base, &segs))
            }
            "o" => self.lazy_out(node, src),
            "l" => {
                // `xs.Where(x => ..)`: the element of `xs`.
                let call = node.parent().and_then(|p| p.parent()).and_then(|p| p.parent()).filter(|c| c.kind() == "invocation_expression");
                let f = call.and_then(|c| c.child_by_field_name("function")).filter(|f| f.kind() == "member_access_expression");
                match f {
                    Some(f) if CS_ELEM_LAMBDAS.contains(&member_name(f.child_by_field_name("name").unwrap_or(f), src).as_str()) => {
                        let recv = f.child_by_field_name("expression");
                        recv.and_then(|e| cs_chain(e, e, src, self, 0)).map(|c| chain_string(c, &["<>"]))
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        self.busy -= 1;
        r
    }

    /// `M(.., out var x)`: the type of that parameter of `M`, from a member `M!o<i>`
    /// (see `cs_collect_members`); `TryGetValue` gives the value type of a map.
    fn lazy_out(&mut self, node: Node, src: &[u8]) -> Option<String> {
        let arg = if node.kind() == "argument" { node } else { node.parent().filter(|p| p.kind() == "argument")? };
        let list = arg.parent().filter(|l| l.kind() == "argument_list")?;
        let call = list.parent().filter(|c| c.kind() == "invocation_expression")?;
        let idx = {
            let mut c = list.walk();
            list.named_children(&mut c).position(|x| x.id() == arg.id())?
        };
        let f = call.child_by_field_name("function")?;
        let (name, recv) = match f.kind() {
            "member_access_expression" => {
                let r = cs_chain(f.child_by_field_name("expression")?, node, src, self, 0)?;
                (member_name(f.child_by_field_name("name")?, src), r)
            }
            "identifier" | "generic_name" => (member_name(f, src), (cs_enclosing_type(f, src)?, vec![], true)),
            _ => return None,
        };
        let seg = if name == "TryGetValue" && idx == 1 { "[]".to_string() } else { format!("{name}!o{idx}") };
        Some(chain_string(recv, &[seg.as_str()]))
    }

    /// The declared type of the variable, parameter, field or property `name`
    /// as seen from `at`: nearest enclosing method first, then its types.
    fn lookup(&mut self, name: &str, at: Node, src: &[u8]) -> Option<String> {
        let pos = at.start_byte();
        let mut cur = at.parent();
        while let Some(n) = cur {
            match n.kind() {
                "method_declaration" | "constructor_declaration" | "local_function_statement" | "lambda_expression"
                | "accessor_declaration" | "operator_declaration" | "destructor_declaration"
                | "anonymous_method_expression" => {
                    let m = self.locals.entry(n.id()).or_insert_with(|| scan_locals(n, src));
                    if let Some(v) = m.get(name) {
                        let best = v.iter().filter(|(p, _)| *p <= pos).max_by_key(|(p, _)| *p).or_else(|| v.first());
                        let t = best.map(|(_, t)| t.clone());
                        return match t {
                            Some(t) if t.starts_with('@') => self.lazy(&t, at, src),
                            t => t,
                        };
                    }
                }
                "class_declaration" | "struct_declaration" | "record_declaration" | "interface_declaration" => {
                    let m = self.members.entry(n.id()).or_insert_with(|| scan_members(n, src));
                    if let Some(t) = m.get(name) {
                        return Some(t.clone());
                    }
                }
                _ => {}
            }
            cur = n.parent();
        }
        None
    }
}


/// The type a member holds or a method returns. `Task<T>` and `ValueTask<T>`
/// give `T`, so `(await M()).X` and `M().Result.X` both follow it.
fn cs_value_type(t: Node, src: &[u8]) -> Option<String> {
    if t.kind() == "generic_name" {
        let mut c = t.walk();
        let name = t.children(&mut c).find(|x| x.kind() == "identifier").map(|x| text(x, src))?;
        if matches!(name, "Task" | "ValueTask") {
            let mut c2 = t.walk();
            let args = t.children(&mut c2).find(|x| x.kind() == "type_argument_list")?;
            if args.named_child_count() == 1 {
                return cs_type_name(args.named_child(0)?, src);
            }
            return None;
        }
    }
    cs_type_name(t, src)
}

fn cs_type_params(n: Node, src: &[u8], out: &mut Vec<String>) {
    let mut c = n.walk();
    for ch in n.children(&mut c).filter(|x| x.kind() == "type_parameter_list") {
        let mut c2 = ch.walk();
        for p in ch.children(&mut c2).filter(|x| x.kind() == "type_parameter") {
            out.push(p.child_by_field_name("name").map_or_else(|| text(p, src).trim(), |n| text(n, src)).to_string());
        }
    }
}

/// Fields, properties and methods of every type, with the type each holds or returns.
fn cs_collect_members(root: Node, src: &[u8], out: &mut Vec<Member>) {
    let mut stack = vec![(root, Vec::<String>::new())];
    while let Some((n, tparams)) = stack.pop() {
        let mut tparams = tparams;
        if matches!(n.kind(), "class_declaration" | "struct_declaration" | "record_declaration" | "interface_declaration") {
            let Some(owner) = n.child_by_field_name("name").map(|x| text(x, src).to_string()) else { continue };
            cs_type_params(n, src, &mut tparams);
            let class_tp = tparams.clone();
            let mut add = |name: &str, ty: Option<String>, tp: &[String]| {
                if let Some(t) = ty {
                    // The class's own type parameter is `$i`: the i-th argument of the receiver.
                    if let Some(i) = class_tp.iter().position(|p| *p == t) {
                        if !tp.get(class_tp.len()..).map_or(false, |own| own.contains(&t)) {
                            out.push(Member { owner: owner.clone(), name: name.to_string(), ty: format!("${i}") });
                            return;
                        }
                    }
                    if !tp.iter().any(|p| p == ty_base(&t) || ty_elem(&t).map_or(false, |(_, e)| p == ty_base(e))) {
                        out.push(Member { owner: owner.clone(), name: name.to_string(), ty: t });
                    }
                }
            };
            let mut c = n.walk();
            for ch in n.children(&mut c) {
                match ch.kind() {
                    "parameter_list" => {
                        let mut c2 = ch.walk();
                        for p in ch.children(&mut c2).filter(|x| x.kind() == "parameter") {
                            if let (Some(t), Some(nm)) = (p.child_by_field_name("type"), p.child_by_field_name("name")) {
                                add(text(nm, src), cs_type_name(t, src), &tparams);
                            }
                        }
                    }
                    "declaration_list" => {
                        let mut c2 = ch.walk();
                        for m in ch.children(&mut c2) {
                            match m.kind() {
                                "field_declaration" | "event_field_declaration" => {
                                    let mut c3 = m.walk();
                                    for vd in m.children(&mut c3).filter(|x| x.kind() == "variable_declaration") {
                                        let t = vd.child_by_field_name("type");
                                        let implicit = t.map_or(true, |t| t.kind() == "implicit_type");
                                        let mut c4 = vd.walk();
                                        for d in vd.children(&mut c4).filter(|x| x.kind() == "variable_declarator") {
                                            if let Some(nm) = d.child_by_field_name("name") {
                                                let ty = if implicit { cs_init_type(d, src) } else { t.and_then(|t| cs_type_name(t, src)) };
                                                add(text(nm, src), ty, &tparams);
                                            }
                                        }
                                    }
                                }
                                "property_declaration" => {
                                    if let (Some(t), Some(nm)) = (m.child_by_field_name("type"), m.child_by_field_name("name")) {
                                        add(text(nm, src), cs_type_name(t, src), &tparams);
                                    }
                                }
                                "indexer_declaration" => {
                                    if let Some(t) = m.child_by_field_name("type") {
                                        add("[]", cs_type_name(t, src), &tparams);
                                    }
                                }
                                "method_declaration" => {
                                    if let (Some(t), Some(nm)) = (m.child_by_field_name("returns"), m.child_by_field_name("name")) {
                                        let mut mp = tparams.clone();
                                        cs_type_params(m, src, &mut mp);
                                        add(text(nm, src), cs_value_type(t, src), &mp);
                                        // `Try(k, out Foo f)`: `Try!o1` is the type of that argument.
                                        if let Some(pl) = m.child_by_field_name("parameters") {
                                            let mut c5 = pl.walk();
                                            for (i, p) in pl.named_children(&mut c5).filter(|x| x.kind() == "parameter").enumerate() {
                                                let mut c6 = p.walk();
                                                let is_out = p.children(&mut c6).any(|x| x.kind() == "modifier" && text(x, src) == "out");
                                                if let (true, Some(pt)) = (is_out, p.child_by_field_name("type")) {
                                                    add(&format!("{}!o{i}", text(nm, src)), cs_type_name(pt, src), &mp);
                                                }
                                            }
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut c = n.walk();
        for ch in n.children(&mut c) {
            // Method bodies hold no member declarations worth the walk.
            if !matches!(ch.kind(), "block" | "arrow_expression_clause") {
                stack.push((ch, tparams.clone()));
            }
        }
    }
}

/// The nearest enclosing type declaration's name.
fn cs_enclosing_type(n: Node, src: &[u8]) -> Option<String> {
    let mut cur = n.parent();
    while let Some(x) = cur {
        if matches!(x.kind(), "class_declaration" | "struct_declaration" | "record_declaration" | "interface_declaration") {
            return x.child_by_field_name("name").map(|n| text(n, src).to_string());
        }
        cur = x.parent();
    }
    None
}

/// A member's name without its type arguments (`Get<T>` is `Get`).
fn member_name(n: Node, src: &[u8]) -> String {
    if n.kind() == "generic_name" {
        let mut c = n.walk();
        if let Some(id) = n.children(&mut c).find(|x| x.kind() == "identifier") {
            return text(id, src).to_string();
        }
    }
    text(n, src).to_string()
}

/// What an expression's value is, as a starting type and the members followed
/// from it: `a.B.C()` with `a: T` is `(T, [B, C])`. `exact` is false when the
/// start is a name the file does not declare (a type or namespace written out).
fn cs_chain(e: Node, at: Node, src: &[u8], cs: &mut CsTypes, depth: u32) -> Option<(String, Vec<String>, bool)> {
    if depth > 8 {
        return None;
    }
    match e.kind() {
        "identifier" => {
            let name = text(e, src);
            match cs.lookup(name, at, src) {
                Some(t) if t.starts_with('~') => parse_chain(&t),
                Some(t) => Some((t, vec![], true)),
                None => {
                    let first = name.chars().next()?;
                    if first.is_ascii_uppercase() {
                        Some((name.to_string(), vec![], false)) // a type, or a property of this type
                    } else {
                        // A field of a base type.
                        Some((cs_enclosing_type(at, src)?, vec![name.to_string()], true))
                    }
                }
            }
        }
        "this_expression" | "this" => Some((cs_enclosing_type(at, src)?, vec![], true)),
        "member_access_expression" => {
            let inner = e.child_by_field_name("expression")?;
            let (t, mut segs, ex) = cs_chain(inner, at, src, cs, depth + 1)?;
            segs.push(member_name(e.child_by_field_name("name")?, src));
            Some((t, segs, ex))
        }
        "invocation_expression" => {
            let f = e.child_by_field_name("function")?;
            // `sp.GetRequiredService<T>()`, `Deserialize<T>(..)`: the value is a `T`.
            let gname = match f.kind() {
                "generic_name" => Some(f),
                "member_access_expression" => f.child_by_field_name("name").filter(|n| n.kind() == "generic_name"),
                _ => None,
            };
            if let Some(g) = gname {
                if CS_RETURNS_TYPE_ARG.contains(&member_name(g, src).as_str()) {
                    let mut c = g.walk();
                    let args = g.children(&mut c).find(|x| x.kind() == "type_argument_list");
                    if let Some(a) = args.filter(|a| a.named_child_count() == 1) {
                        return Some((cs_type_name(a.named_child(0)?, src)?, vec![], true));
                    }
                }
            }
            // `Make()`, `Make<T>()`: a method of this type (or a base).
            if matches!(f.kind(), "identifier" | "generic_name") {
                return Some((cs_enclosing_type(at, src)?, vec![member_name(f, src)], true));
            }
            cs_chain(f, at, src, cs, depth + 1)
        }
        "element_access_expression" => {
            let (t, mut segs, ex) = cs_chain(e.child_by_field_name("expression")?, at, src, cs, depth + 1)?;
            segs.push("[]".to_string());
            Some((t, segs, ex))
        }
        "parenthesized_expression" | "await_expression" | "postfix_unary_expression" => {
            cs_chain(e.named_child(0)?, at, src, cs, depth + 1)
        }
        "generic_name" => {
            let mut c = e.walk();
            let id = e.children(&mut c).find(|x| x.kind() == "identifier")?;
            Some((text(id, src).to_string(), vec![], false))
        }
        "object_creation_expression" | "cast_expression" => Some((cs_type_name(e.child_by_field_name("type")?, src)?, vec![], true)),
        "as_expression" => Some((cs_type_name(e.child_by_field_name("right")?, src)?, vec![], true)),
        // `x switch { .. => a, .. => b }`: the first arm whose value has a plain type.
        "switch_expression" => {
            let mut first = None;
            let mut c = e.walk();
            for arm in e.named_children(&mut c).filter(|x| x.kind() == "switch_expression_arm") {
                let Some(v) = arm.named_child(arm.named_child_count().saturating_sub(1) as u32) else { continue };
                if let Some(ch) = cs_chain(v, at, src, cs, depth + 1) {
                    if ch.2 && ch.1.is_empty() {
                        return Some(ch);
                    }
                    first.get_or_insert(ch);
                }
            }
            first
        }
        // `c ? a : b` and `a ?? b`: the branch whose type is plain, else the first that has one.
        "conditional_expression" => cs_either(e.child_by_field_name("consequence"), e.child_by_field_name("alternative"), at, src, cs, depth),
        "binary_expression" if {
            let mut c = e.walk();
            let coalesce = e.children(&mut c).any(|x| !x.is_named() && x.kind() == "??");
            coalesce
        } =>
        {
            cs_either(e.child_by_field_name("left"), e.child_by_field_name("right"), at, src, cs, depth)
        }
        // `a?.B`: the binding is the value; it reads `a` through its parent.
        "conditional_access_expression" => cs_chain(e.named_child(1)?, at, src, cs, depth + 1),
        "member_binding_expression" => {
            let ca = e.parent().filter(|p| p.kind() == "conditional_access_expression")?;
            let (t, mut segs, ex) = cs_chain(ca.child_by_field_name("condition")?, at, src, cs, depth + 1)?;
            segs.push(member_name(e.child_by_field_name("name")?, src));
            Some((t, segs, ex))
        }
        _ => None,
    }
}

/// The value of either of two expressions. A branch that is a plain type (`new T()`, a
/// typed local) wins over one that needs members followed (`null` has none).
fn cs_either(a: Option<Node>, b: Option<Node>, at: Node, src: &[u8], cs: &mut CsTypes, depth: u32) -> Option<(String, Vec<String>, bool)> {
    let mut first = None;
    for n in [a, b].into_iter().flatten() {
        if let Some(ch) = cs_chain(n, at, src, cs, depth + 1) {
            if ch.2 && ch.1.is_empty() {
                return Some(ch);
            }
            first.get_or_insert(ch);
        }
    }
    first
}

/// A chain as a type string (`Foo`, when nothing is followed from an exact start) or `~Start|a|b`.
fn chain_string((t, mut segs, exact): (String, Vec<String>, bool), more: &[&str]) -> String {
    segs.extend(more.iter().map(|s| s.to_string()));
    if segs.is_empty() && exact {
        return t;
    }
    format!("~{}{}|{}", if exact { "" } else { "=" }, t, segs.join("|"))
}

/// The inverse of `chain_string` for a `~` string.
fn parse_chain(t: &str) -> Option<(String, Vec<String>, bool)> {
    let b = t.strip_prefix('~')?;
    let (exact, b) = b.strip_prefix('=').map_or((true, b), |b| (false, b));
    let mut it = b.split('|');
    let start = it.next()?.to_string();
    Some((start, it.map(|s| s.to_string()).collect(), exact))
}

/// `~Start|a|b`: the value starts as a `Start` and `a`, `b` are followed from it
/// when the binder knows member types. `~=Start|a`: the same, where `Start` is
/// written in the code (a type or a namespace), so the text stays the fallback.
fn chain_qualifier(e: Node, at: Node, src: &[u8], cs: &mut CsTypes) -> Option<String> {
    let (t, segs, exact) = cs_chain(e, at, src, cs, 0)?;
    if segs.is_empty() {
        return if exact { Some(format!(":{}", ty_base(&t))) } else { None };
    }
    // A written-out start is a type with a static member (`Config.Instance.M()`); longer
    // paths are namespaces, which the dotted text already covers.
    if !exact && segs.len() > 1 && dotted(e, src).is_some() {
        return None;
    }
    Some(format!("~{}{}|{}", if exact { "" } else { "=" }, t, segs.join("|")))
}

/// The qualifier of a C# reference. A receiver whose declared type is known is
/// written `:Type`; `this` and `base` stay as they are; anything else is the
/// dotted text in front of the name (a type, a namespace, or an unknown value).
fn cs_qualifier(n: Node, src: &[u8], cs: &mut CsTypes) -> Option<String> {
    let mut p = n.parent()?;
    // `Name<T>(..)`: the identifier sits inside a generic_name.
    if p.kind() == "generic_name" {
        p = p.parent()?;
    }
    match p.kind() {
        "member_access_expression" => {
            let e = match p.child_by_field_name("expression") {
                Some(e) => e,
                None => {
                    let t = text(p, src);
                    return if t.starts_with("this") {
                        Some("this".into())
                    } else if t.starts_with("base") {
                        Some("base".into())
                    } else {
                        None
                    };
                }
            };
            match e.kind() {
                "this_expression" | "this" => Some("this".into()),
                "base_expression" | "base" => Some("base".into()),
                "identifier" => {
                    let name = text(e, src);
                    match cs.lookup(name, n, src) {
                        Some(t) if t.starts_with('~') => Some(t),
                        Some(t) => Some(format!(":{}", ty_base(&t))),
                        // A lower-case name that is no local is a field of a base type.
                        None if !name.starts_with(|c: char| c.is_ascii_uppercase()) => match cs_enclosing_type(n, src) {
                            Some(t) => Some(format!("~{t}|{name}")),
                            None => Some(name.to_string()),
                        },
                        None => Some(name.to_string()),
                    }
                }
                "member_access_expression" => {
                    // `this._field.M()` is a field of this type.
                    let inner = e.child_by_field_name("expression");
                    let is_this = inner.map_or(text(e, src).starts_with("this."), |i| matches!(i.kind(), "this_expression" | "this"));
                    if is_this {
                        let f = text(e.child_by_field_name("name")?, src);
                        if let Some(t) = cs.lookup(f, n, src) {
                            return Some(if t.starts_with('~') { t } else { format!(":{}", ty_base(&t)) });
                        }
                    }
                    chain_qualifier(e, n, src, cs).or_else(|| dotted(e, src))
                }
                // `Make().M()`, `(x as T).M()`, `new T().M()`, `a?.B.M()`.
                _ => chain_qualifier(e, n, src, cs),
            }
        }
        // `r?.Save()`: the receiver is the condition of the conditional access.
        "member_binding_expression" => {
            let ca = p.parent().filter(|x| x.kind() == "conditional_access_expression")?;
            chain_qualifier(ca.child_by_field_name("condition")?, n, src, cs)
        }
        "qualified_name" => {
            // `A.B.Foo` in a type position: the qualifier is a namespace or outer type.
            let q = p.child_by_field_name("qualifier")?;
            dotted(q, src)
        }
        _ => None,
    }
}

/// `A.B.C` when the node is made only of identifiers and member accesses.
fn dotted(n: Node, src: &[u8]) -> Option<String> {
    match n.kind() {
        "identifier" => Some(text(n, src).to_string()),
        "qualified_name" | "member_access_expression" => {
            let l = dotted(n.child_by_field_name("qualifier").or_else(|| n.child_by_field_name("expression"))?, src)?;
            let r = text(n.child_by_field_name("name")?, src);
            Some(format!("{l}.{r}"))
        }
        _ => None,
    }
}

fn has_static(n: Node, src: &[u8]) -> bool {
    let mut c = n.walk();
    n.children(&mut c).any(|ch| ch.kind() == "storage_class_specifier" && text(ch, src) == "static")
}

fn text<'a>(n: Node, src: &'a [u8]) -> &'a str {
    std::str::from_utf8(&src[n.start_byte()..n.end_byte()]).unwrap_or("")
}

/// The name an import is referred to by in code.
fn default_alias(lang: Lang, path: &str) -> Option<String> {
    match lang {
        Lang::Odin => {
            let last = path.rsplit(|c| c == ':' || c == '/').next()?;
            Some(last.to_string())
        }
        _ => None,
    }
}

/// Names of definitions whose identifier is not a direct child (C functions).
fn fallback_name(lang: Lang, node: Node, src: &[u8]) -> Option<String> {
    if lang != Lang::C {
        return None;
    }
    // function_definition -> declarator chain -> function_declarator -> identifier
    let mut d = node.child_by_field_name("declarator")?;
    for _ in 0..8 {
        match d.kind() {
            "identifier" => return Some(text(d, src).to_string()),
            _ => d = d.child_by_field_name("declarator")?,
        }
    }
    None
}

/// The receiver or package a reference is qualified by, when it is a plain
/// identifier (`fmt.println`, `Helper.Do`, `Type::new`).
fn qualifier(lang: Lang, n: Node, src: &[u8]) -> Option<String> {
    let p = n.parent()?;
    let q = match (lang, p.kind()) {
        (Lang::Odin, "call_expression") => {
            // Only the called name is qualified by `pkg.`, not an argument of the call.
            if p.child_by_field_name("function") != Some(n) {
                return None;
            }
            let pp = p.parent()?;
            if pp.kind() != "member_expression" || pp.named_child(1)? != p {
                return None;
            }
            pp.named_child(0)?
        }
        (Lang::Odin, "struct") => {
            let pp = p.parent()?;
            if pp.kind() != "member_expression" {
                return None;
            }
            pp.named_child(0)?
        }
        (Lang::CSharp, "member_access_expression") => p.child_by_field_name("expression")?,
        (Lang::CSharp, "qualified_name") => p.child_by_field_name("qualifier")?,
        (Lang::Rust, "scoped_identifier") => p.child_by_field_name("path")?,
        (Lang::Rust, "field_expression") => p.child_by_field_name("value")?,
        _ => return None,
    };
    match q.kind() {
        "identifier" | "type_identifier" | "this_expression" | "self" | "this" => Some(text(q, src).to_string()),
        _ => None,
    }
}

fn is_primitive(lang: Lang, s: &str) -> bool {
    match lang {
        Lang::Odin => matches!(
            s,
            "int" | "uint" | "uintptr" | "rawptr" | "cstring" | "string" | "rune" | "bool" | "b8" | "b16" | "b32"
                | "b64" | "byte" | "any" | "typeid" | "f16" | "f32" | "f64" | "i8" | "i16" | "i32" | "i64" | "i128"
                | "u8" | "u16" | "u32" | "u64" | "u128"
        ),
        _ => false,
    }
}

fn is_builtin(lang: Lang, s: &str) -> bool {
    match lang {
        Lang::Odin => matches!(
            s,
            "len" | "cap" | "size_of" | "align_of" | "offset_of" | "type_of" | "typeid_of" | "min" | "max" | "abs"
                | "clamp" | "assert" | "ensure" | "panic" | "unimplemented" | "unreachable" | "make" | "new"
                | "new_clone" | "free" | "delete" | "resize" | "reserve" | "append" | "inject_at" | "assign_at"
                | "pop" | "unordered_remove" | "ordered_remove" | "clear" | "shrink" | "copy" | "raw_data"
                | "swizzle" | "complex" | "real" | "imag" | "conj" | "expand_values" | "container_of"
        ),
        Lang::C => matches!(s, "sizeof" | "defined"),
        _ => false,
    }
}

fn query_src(l: Lang) -> &'static str {
    match l {
        Lang::Odin => ODIN_Q,
        Lang::CSharp => CSHARP_Q,
        Lang::Rust => RUST_Q,
        Lang::C => C_Q,
    }
}

const ODIN_Q: &str = r#"
(procedure_declaration (identifier) @name) @def.function
(overloaded_procedure_declaration (identifier) @name) @def.function
(struct_declaration (identifier) @name) @def.type
(union_declaration (identifier) @name) @def.type
(enum_declaration (identifier) @name) @def.type
(source_file (const_declaration . (identifier) @name) @def.const)
(import_declaration alias: (identifier)? @alias (string (string_content) @import))
(call_expression function: (identifier) @ref.call)
(struct . (identifier) @ref.new)
(call_expression function: (identifier) @_f . argument: (identifier) @ref.new (#any-of? @_f "new" "new_clone"))
(call_expression function: (identifier) @_f argument: (_ (type (identifier) @ref.new)) (#any-of? @_f "make"))
(type (identifier) @ref.type)
(call_expression argument: (identifier) @ref.fn)
(assignment_statement (_) (identifier) @ref.fn)
(struct_field (identifier) . (identifier) @ref.fn)
(return_statement (identifier) @ref.fn)
(var_declaration (type) . (identifier) @ref.fn)
(ternary_expression consequence: (identifier) @ref.fn)
(ternary_expression alternative: (identifier) @ref.fn)
(parameter (identifier) @local)
(assignment_statement . (identifier) @local)
(var_declaration . (identifier) @local)
"#;

const CSHARP_Q: &str = r#"
(namespace_declaration name: (_) @name) @def.ns
(file_scoped_namespace_declaration name: (_) @name) @def.ns
(class_declaration name: (identifier) @name) @def.type
(struct_declaration name: (identifier) @name) @def.type
(interface_declaration name: (identifier) @name) @def.type
(record_declaration name: (identifier) @name) @def.type
(enum_declaration name: (identifier) @name) @def.type
(method_declaration name: (identifier) @name) @def.function
(constructor_declaration name: (identifier) @name) @def.function
(local_function_statement name: (identifier) @name) @def.function
(property_declaration name: (identifier) @name) @def.property
(using_directive) @import
(invocation_expression function: (identifier) @ref.call)
(invocation_expression function: (member_access_expression name: (identifier) @ref.call))
(invocation_expression function: (member_access_expression name: (generic_name (identifier) @ref.call)))
(invocation_expression function: (generic_name (identifier) @ref.call))
(invocation_expression function: (conditional_access_expression (member_binding_expression name: (identifier) @ref.call)))
(invocation_expression function: (conditional_access_expression (member_binding_expression name: (generic_name (identifier) @ref.call))))
(base_list (identifier) @ref.impl)
(base_list (qualified_name name: (identifier) @ref.impl))
(base_list (qualified_name name: (generic_name (identifier) @ref.impl)))
(base_list (generic_name (identifier) @ref.impl))
(object_creation_expression type: (identifier) @ref.new)
(object_creation_expression type: (qualified_name name: (identifier) @ref.new))
(object_creation_expression type: (generic_name (identifier) @ref.new))
(variable_declaration type: (identifier) @ref.type)
(variable_declaration type: (generic_name (identifier) @ref.type))
(variable_declaration type: (qualified_name name: (identifier) @ref.type))
(variable_declaration type: (nullable_type (identifier) @ref.type))
(variable_declaration type: (array_type type: (identifier) @ref.type))
(parameter type: (identifier) @ref.type)
(parameter type: (generic_name (identifier) @ref.type))
(parameter type: (qualified_name name: (identifier) @ref.type))
(parameter type: (nullable_type (identifier) @ref.type))
(property_declaration type: (identifier) @ref.type)
(property_declaration type: (generic_name (identifier) @ref.type))
(property_declaration type: (qualified_name name: (identifier) @ref.type))
(method_declaration returns: (identifier) @ref.type)
(method_declaration returns: (generic_name (identifier) @ref.type))
(method_declaration returns: (qualified_name name: (identifier) @ref.type))
(member_access_expression expression: (identifier) @ref.use)
(member_access_expression expression: (member_access_expression name: (identifier) @ref.nested))
(typeof_expression (identifier) @ref.type)
(cast_expression type: (identifier) @ref.type)
(argument (identifier) @ref.fn)
(assignment_expression right: (identifier) @ref.fn)
"#;

const RUST_Q: &str = r#"
(function_item name: (identifier) @name) @def.function
(struct_item name: (type_identifier) @name) @def.type
(enum_item name: (type_identifier) @name) @def.type
(union_item name: (type_identifier) @name) @def.type
(trait_item name: (type_identifier) @name) @def.type
(type_item name: (type_identifier) @name) @def.type
(const_item name: (identifier) @name) @def.const
(static_item name: (identifier) @name) @def.const
(mod_item name: (identifier) @name) @def.ns
(macro_definition name: (identifier) @name) @def.macro
(impl_item
  trait: [(type_identifier) @ref.impl (scoped_type_identifier name: (type_identifier) @ref.impl) (generic_type type: (type_identifier) @ref.impl)]
  type: [(type_identifier) @name (scoped_type_identifier name: (type_identifier) @name) (generic_type type: (type_identifier) @name)]) @def.impl
(impl_item
  !trait
  type: [(type_identifier) @name (scoped_type_identifier name: (type_identifier) @name) (generic_type type: (type_identifier) @name)]) @def.impl
(use_declaration argument: (_) @import)
(call_expression function: (identifier) @ref.call)
(call_expression function: (scoped_identifier name: (identifier) @ref.call))
(call_expression function: (field_expression field: (field_identifier) @ref.call))
(call_expression function: (generic_function function: (identifier) @ref.call))
(struct_expression name: (type_identifier) @ref.new)
(macro_invocation macro: (identifier) @ref.call)
(arguments (identifier) @ref.fn)
(arguments (scoped_identifier name: (identifier) @ref.fn))
(field_initializer value: (identifier) @ref.fn)
(let_declaration value: (identifier) @ref.fn)
(let_declaration pattern: (identifier) @local)
(parameter pattern: (identifier) @local)
(closure_parameters (identifier) @local)
"#;

const C_Q: &str = r#"
(function_definition) @def.function
(struct_specifier name: (type_identifier) @name body: (_)) @def.type
(union_specifier name: (type_identifier) @name body: (_)) @def.type
(enum_specifier name: (type_identifier) @name body: (_)) @def.type
(type_definition declarator: (type_identifier) @name) @def.type
(preproc_def name: (identifier) @name) @def.macro
(preproc_function_def name: (identifier) @name) @def.macro
(preproc_include path: (_) @import)
(call_expression function: (identifier) @ref.call)
(call_expression function: (field_expression field: (field_identifier) @ref.call))
(sizeof_expression type: (type_descriptor type: (struct_specifier name: (type_identifier) @ref.new)))
(compound_literal_expression type: (type_descriptor type: (struct_specifier name: (type_identifier) @ref.new)))
(argument_list (identifier) @ref.fn)
(init_declarator value: (identifier) @ref.fn)
(assignment_expression right: (identifier) @ref.fn)
(initializer_pair value: (identifier) @ref.fn)
(initializer_list (identifier) @ref.fn)
(parameter_declaration declarator: (identifier) @local)
(parameter_declaration declarator: (pointer_declarator declarator: (identifier) @local))
(init_declarator declarator: (identifier) @local)
(init_declarator declarator: (pointer_declarator declarator: (identifier) @local))
(declaration declarator: (identifier) @local)
(declaration declarator: (pointer_declarator declarator: (identifier) @local))
(struct_specifier name: (type_identifier) @ref.type !body)
(union_specifier name: (type_identifier) @ref.type !body)
"#;

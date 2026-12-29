//! Queries. Names are bound to definitions here, at query time, from the raw
//! names stored per file. Nothing is resolved globally up front, so a
//! partially indexed repository answers correctly for what it has indexed and
//! improves as more files arrive.

use crate::extract::*;
use anyhow::{anyhow, Result};
use rusqlite::{params, Connection};
use serde::Serialize;
use std::collections::HashMap;

#[derive(Clone, Debug, Serialize)]
pub struct DefRow {
    pub id: i64,
    pub name: String,
    pub kind: String,
    #[serde(skip)]
    pub kind_n: u8,
    pub path: String,
    pub line: u32,
    pub end_line: u32,
    pub container: Option<String>,
    #[serde(skip)]
    pub file_id: i64,
    #[serde(skip)]
    pub lang: String,
    #[serde(skip)]
    pub flags: u8,
    /// Platforms this definition is built for (file name, `#+build`, `when`).
    #[serde(skip)]
    pub plat: i64,
    #[serde(skip)]
    pub file_test: bool,
    /// C# namespace.
    #[serde(skip)]
    pub ns: Option<String>,
    /// C# accepted argument counts, `min | max << 8`; -1 unknown.
    #[serde(skip)]
    pub arity: i32,
}

impl DefRow {
    /// Test code: a test file, or a function/module marked as a test.
    pub fn is_test(&self) -> bool {
        self.file_test || self.flags & F_TEST != 0
    }
}

/// What a query is about: whether test code is included, and which platform
/// generic (unrestricted) code is read as.
#[derive(Clone, Copy)]
pub struct Scope {
    pub tests: bool,
    pub target: i64,
}

impl Default for Scope {
    fn default() -> Self {
        Scope { tests: false, target: crate::plat::host() }
    }
}

const DEF_COLS: &str = "d.id, n.name, d.kind, f.path, d.line, d.end_line, pn.name, f.id, f.lang, d.flags, d.plat & f.plat, f.test, nn.name, d.arity";
const DEF_FROM: &str = "defs d JOIN names n ON n.id=d.name_id JOIN files f ON f.id=d.file_id \
     LEFT JOIN defs pd ON pd.id=d.parent LEFT JOIN names pn ON pn.id=pd.name_id LEFT JOIN names nn ON nn.id=d.ns_id";

fn row(r: &rusqlite::Row) -> rusqlite::Result<DefRow> {
    let k: u8 = r.get(2)?;
    Ok(DefRow {
        id: r.get(0)?,
        name: r.get(1)?,
        kind: def_kind_name(k).to_string(),
        kind_n: k,
        path: r.get(3)?,
        line: r.get(4)?,
        end_line: r.get(5)?,
        container: r.get(6)?,
        file_id: r.get(7)?,
        lang: r.get(8)?,
        flags: r.get(9)?,
        plat: r.get(10)?,
        file_test: r.get::<_, i64>(11)? != 0,
        ns: r.get(12)?,
        arity: r.get(13)?,
    })
}

pub fn search(c: &Connection, q: &str, kind: Option<u8>, limit: usize, scope: &Scope) -> Result<Vec<DefRow>> {
    let mut out: Vec<DefRow> = Vec::new();
    let kind_sql = format!(
        "{} {}",
        if kind.is_some() { "AND d.kind=?3" } else { "AND d.kind<>6" },
        if scope.tests { "" } else { "AND d.flags&2=0 AND f.test=0" }
    );
    // Exact, then prefix, then substring: each stage only fills what is left.
    for (i, pat) in [q.to_string(), format!("{q}%"), format!("%{q}%")].iter().enumerate() {
        if out.len() >= limit {
            break;
        }
        let op = if i == 0 { "=" } else { "LIKE" };
        let sql = format!(
            "SELECT {DEF_COLS} FROM {DEF_FROM} WHERE n.name {op} ?1 {kind_sql} ORDER BY length(n.name), f.path LIMIT ?2"
        );
        let mut st = c.prepare(&sql)?;
        let rows: Vec<DefRow> = match kind {
            Some(k) => st.query_map(params![pat, (limit * 2) as i64, k], row)?.filter_map(|r| r.ok()).collect(),
            None => st.query_map(params![pat, (limit * 2) as i64], row)?.filter_map(|r| r.ok()).collect(),
        };
        for r in rows {
            if !out.iter().any(|o| o.id == r.id) && out.len() < limit {
                out.push(r);
            }
        }
    }
    Ok(out)
}

pub fn def_by_id(c: &Connection, id: i64) -> Result<DefRow> {
    Ok(c.query_row(&format!("SELECT {DEF_COLS} FROM {DEF_FROM} WHERE d.id=?"), [id], row)?)
}

/// A name names every definition called that (a function declared in several
/// places is one target); `path:line` names exactly one.
pub fn resolve_targets(c: &Connection, t: &str, scope: &Scope) -> Result<Vec<DefRow>> {
    let is_pos = t.rsplit_once(':').map_or(false, |(_, l)| l.parse::<u32>().is_ok());
    if is_pos {
        return Ok(vec![resolve_target(c, t, scope)?]);
    }
    let sql = format!("SELECT {DEF_COLS} FROM {DEF_FROM} WHERE n.name=?1 AND d.kind<>6 ORDER BY f.path LIMIT 200");
    let all: Vec<DefRow> = c.prepare(&sql)?.query_map([t], row)?.filter_map(|r| r.ok()).collect();
    let mut v: Vec<DefRow> = all.iter().filter(|d| scope.tests || !d.is_test()).take(50).cloned().collect();
    if v.is_empty() {
        // Only tests define it: asking for it by name is asking for those.
        v = all.into_iter().take(50).collect();
    }
    if v.is_empty() {
        return Ok(vec![resolve_target(c, t, scope)?]);
    }
    Ok(v)
}

/// `path:line` (innermost definition containing the line) or a name.
pub fn resolve_target(c: &Connection, t: &str, scope: &Scope) -> Result<DefRow> {
    if let Some((p, l)) = t.rsplit_once(':') {
        if let Ok(line) = l.parse::<u32>() {
            let sql = format!(
                "SELECT {DEF_COLS} FROM {DEF_FROM} WHERE (f.path=?1 OR f.path LIKE '%/'||?1) \
                 AND d.line<=?2 AND d.end_line>=?2 AND d.kind<>6 ORDER BY (d.end_line-d.line) LIMIT 1"
            );
            return c.query_row(&sql, params![p, line], row).map_err(|_| anyhow!("no definition at {t}"));
        }
    }
    let found = search(c, t, None, 1, scope)?;
    if let Some(d) = found.into_iter().next() {
        return Ok(d);
    }
    // Nothing outside tests: fall back to tests rather than fail.
    search(c, t, None, 1, &Scope { tests: true, ..*scope })?.into_iter().next().ok_or_else(|| anyhow!("no symbol matches {t:?}"))
}

#[derive(Serialize)]
pub struct Hit {
    pub path: String,
    pub line: u32,
    pub kind: String,
    /// The symbol it happens in (caller, or the callee for `calls`).
    pub symbol: Option<String>,
    pub container: Option<String>,
    pub symbol_id: Option<i64>,
    pub ambiguous: bool,
    /// Where the reference itself is (for `callees`, `path`/`line` is the target).
    pub site_path: String,
    pub site_line: u32,
    /// For `callees`: the target is only passed as a value there, not called.
    pub passed: bool,
}

struct RefRow {
    file_id: i64,
    path: String,
    lang: String,
    qual: Option<String>,
    kind: u8,
    line: u32,
    col: u32,
    def_id: Option<i64>,
    fplat: i64,
    ftest: bool,
    argc: i32,
}

fn dir_of(p: &str) -> &str {
    p.rsplit_once('/').map_or("", |x| x.0)
}

fn common_prefix(a: &str, b: &str) -> usize {
    a.split('/').zip(b.split('/')).take_while(|(x, y)| x == y).count()
}

#[derive(Clone)]
struct Imp {
    alias: Option<String>,
    path: String,
    kind: u8,
}

/// Where a definition sits: its namespace and the chain of enclosing
/// definitions, innermost first.
#[derive(Clone, Default)]
struct DefInfo {
    ns: Option<String>,
    chain: Vec<(String, u8)>,
}

/// Where a chain of members ends.
enum Chain {
    Type(String),
    /// A type the repository does not define.
    External,
    /// A member the index has no type for.
    Unknown,
}

/// Lookups shared by the references of one query.
#[derive(Default)]
struct BindCache {
    imports: HashMap<i64, Vec<Imp>>,
    infos: HashMap<i64, DefInfo>,
    file_ns: HashMap<i64, Option<String>>,
    bases: HashMap<String, Vec<String>>,
    globals: Option<Vec<String>>,
    type_names: HashMap<String, bool>,
    nested: HashMap<(String, String), Vec<(i64, u32, u32)>>,
    /// (owner, member) -> the types it is declared with
    member_types: HashMap<(String, String), Vec<String>>,
    /// `using A = N.T;` across the repository: A -> T, absent when A means different types.
    aliases: Option<HashMap<String, String>>,
    /// Language-server answers (see `enrich.rs`): whether any exist, and per file (line, col) -> answer.
    lsp_any: Option<bool>,
    lsp_rows: HashMap<i64, HashMap<(u32, u32), LspAnswer>>,
}

/// What a language server said a reference points to.
#[derive(Clone)]
pub struct LspAnswer {
    /// 1: a definition in the repository (`path`, `line`); 2: outside it (a library).
    pub state: u8,
    pub path: Option<String>,
    pub line: u32,
}
type ImportCache = BindCache;

impl BindCache {
    /// The language server's answer for the reference at (`line`, `col`), if it was asked.
    fn lsp_answer(&mut self, c: &Connection, file_id: i64, line: u32, col: u32) -> Option<LspAnswer> {
        let any = *self.lsp_any.get_or_insert_with(|| c.query_row("SELECT 1 FROM lsp LIMIT 1", [], |_| Ok(())).is_ok());
        if !any {
            return None;
        }
        let rows = self.lsp_rows.entry(file_id).or_insert_with(|| {
            let mut m = HashMap::new();
            if let Ok(mut st) = c.prepare_cached("SELECT line, col, state, tpath, tline FROM lsp WHERE file_id=?") {
                if let Ok(it) = st.query_map([file_id], |r| Ok(((r.get::<_, u32>(0)?, r.get::<_, u32>(1)?), LspAnswer { state: r.get(2)?, path: r.get(3)?, line: r.get(4)? }))) {
                    m.extend(it.filter_map(|r| r.ok()));
                }
            }
            m
        });
        rows.get(&(line, col)).cloned()
    }

    fn imports(&mut self, c: &Connection, file_id: i64) -> &Vec<Imp> {
        self.imports.entry(file_id).or_insert_with(|| {
            let mut st = c.prepare_cached("SELECT alias, path, kind FROM imports WHERE file_id=?").unwrap();
            st.query_map([file_id], |r| Ok(Imp { alias: r.get(0)?, path: r.get(1)?, kind: r.get::<_, i64>(2)? as u8 }))
                .unwrap()
                .filter_map(|r| r.ok())
                .collect()
        })
    }

    fn info(&mut self, c: &Connection, def_id: i64) -> DefInfo {
        if let Some(i) = self.infos.get(&def_id) {
            return i.clone();
        }
        let mut info = DefInfo::default();
        let sql = "WITH RECURSIVE up(id,parent,name_id,kind,ns_id,depth) AS ( \
              SELECT id,parent,name_id,kind,ns_id,0 FROM defs WHERE id=?1 \
              UNION ALL SELECT d.id,d.parent,d.name_id,d.kind,d.ns_id,up.depth+1 FROM defs d JOIN up ON d.id=up.parent) \
            SELECT n.name, up.kind, nn.name FROM up JOIN names n ON n.id=up.name_id LEFT JOIN names nn ON nn.id=up.ns_id ORDER BY depth";
        if let Ok(mut st) = c.prepare_cached(sql) {
            let rows = st.query_map([def_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u8>(1)?, r.get::<_, Option<String>>(2)?)));
            if let Ok(rows) = rows {
                for (i, row) in rows.filter_map(|r| r.ok()).enumerate() {
                    if i == 0 {
                        info.ns = row.2.clone();
                    }
                    info.chain.push((row.0, row.1));
                }
            }
        }
        self.infos.insert(def_id, info.clone());
        info
    }

    fn file_ns(&mut self, c: &Connection, file_id: i64) -> Option<String> {
        self.file_ns
            .entry(file_id)
            .or_insert_with(|| {
                c.query_row(
                    "SELECT nn.name FROM defs d JOIN names nn ON nn.id=d.ns_id WHERE d.file_id=? LIMIT 1",
                    [file_id],
                    |r| r.get(0),
                )
                .ok()
            })
            .clone()
    }

    /// Types this type directly extends or implements.
    fn direct_bases(&mut self, c: &Connection, ty: &str) -> Vec<String> {
        self.bases
            .entry(ty.to_string())
            .or_insert_with(|| {
                let sql = "SELECT DISTINCT bn.name FROM refs r JOIN names bn ON bn.id=r.name_id \
                           JOIN defs d ON d.id=r.def_id JOIN names dn ON dn.id=d.name_id \
                           WHERE r.kind=4 AND d.kind=2 AND dn.name=?";
                match c.prepare_cached(sql) {
                    Ok(mut st) => st.query_map([ty], |r| r.get(0)).map(|it| it.filter_map(|r| r.ok()).collect()).unwrap_or_default(),
                    Err(_) => vec![],
                }
            })
            .clone()
    }

    /// The type and everything it inherits from, a few levels up.
    fn with_bases(&mut self, c: &Connection, ty: &str) -> Vec<String> {
        let mut out = vec![ty.to_string()];
        let mut i = 0;
        while i < out.len() && out.len() < 32 {
            for b in self.direct_bases(c, &out[i].clone()) {
                if !out.contains(&b) {
                    out.push(b);
                }
            }
            i += 1;
        }
        out
    }

    /// Does the repository define a type or namespace with this simple name?
    fn defines_type(&mut self, c: &Connection, name: &str) -> bool {
        *self.type_names.entry(name.to_string()).or_insert_with(|| {
            c.query_row(
                "SELECT 1 FROM defs d JOIN names n ON n.id=d.name_id \
                 WHERE (d.kind=2 AND n.name=?1) OR (d.kind=4 AND (n.name=?1 OR n.name LIKE '%.'||?1)) LIMIT 1",
                [name],
                |_| Ok(()),
            )
            .is_ok()
        })
    }

    /// Where the types `inner` declared directly inside a type `outer` are: (file, first line, last line).
    fn nested_ranges(&mut self, c: &Connection, outer: &str, inner: &str) -> Vec<(i64, u32, u32)> {
        self.nested
            .entry((outer.to_string(), inner.to_string()))
            .or_insert_with(|| {
                let sql = "SELECT d.file_id, d.line, d.end_line FROM defs d JOIN names n ON n.id=d.name_id \
                           JOIN defs p ON p.id=d.parent JOIN names pn ON pn.id=p.name_id \
                           WHERE d.kind=2 AND n.name=?1 AND pn.name=?2";
                match c.prepare_cached(sql) {
                    Ok(mut st) => st.query_map([inner, outer], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map(|it| it.filter_map(|r| r.ok()).collect()).unwrap_or_default(),
                    Err(_) => vec![],
                }
            })
            .clone()
    }

    /// The declared types of `owner.name`; empty when the type has no such member.
    fn member_types(&mut self, c: &Connection, owner: &str, name: &str) -> Vec<String> {
        self.member_types
            .entry((owner.to_string(), name.to_string()))
            .or_insert_with(|| {
                let sql = "SELECT DISTINCT t.name FROM members m JOIN names o ON o.id=m.owner_id JOIN names n ON n.id=m.name_id \
                           JOIN names t ON t.id=m.ty_id WHERE o.name=?1 AND n.name=?2";
                match c.prepare_cached(sql) {
                    Ok(mut st) => st.query_map([owner, name], |r| r.get(0)).map(|it| it.filter_map(|r| r.ok()).collect()).unwrap_or_default(),
                    Err(_) => vec![],
                }
            })
            .clone()
    }

    /// The type a name stands for: itself, or what a `using` alias points at.
    fn unalias(&mut self, c: &Connection, name: &str) -> String {
        let map = self.aliases.get_or_insert_with(|| {
            let mut m: HashMap<String, Option<String>> = HashMap::new();
            if let Ok(mut st) = c.prepare_cached("SELECT DISTINCT alias, path FROM imports WHERE kind&2<>0 AND alias IS NOT NULL") {
                if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
                    for (a, p) in rows.filter_map(|r| r.ok()) {
                        let t = p.split('<').next().unwrap_or("").rsplit('.').next().unwrap_or("").to_string();
                        match m.get(&a) {
                            Some(Some(old)) if *old != t => {
                                m.insert(a, None);
                            }
                            Some(_) => {}
                            None => {
                                m.insert(a, Some(t));
                            }
                        }
                    }
                }
            }
            m.into_iter().filter_map(|(a, t)| t.filter(|t| !t.is_empty()).map(|t| (a, t))).collect()
        });
        map.get(name).cloned().unwrap_or_else(|| name.to_string())
    }

    /// `unalias` for a type string that may carry an element type.
    fn unalias_ty(&mut self, c: &Connection, t: &str) -> String {
        let base = crate::extract::ty_base(t);
        let a = self.unalias(c, base);
        if a == base {
            t.to_string()
        } else {
            format!("{a}{}", &t[base.len()..])
        }
    }

    /// Follow a chain of members from a starting type, through base types.
    /// A type string may carry an element type (`List[Foo]`): `[]` and `<>` step
    /// to it, and the usual sequence methods keep or take it.
    fn resolve_chain(&mut self, c: &Connection, start: &str, segs: &[&str]) -> Chain {
        use crate::extract::{ty_base, ty_elem};
        let mut ty = self.unalias_ty(c, start);
        for seg in segs {
            // `#i`: the i-th item of a tuple, or the key (0) / value (1) of a map entry.
            let mapped;
            let seg: &&str = match seg.strip_prefix('#') {
                Some(n) => {
                    mapped = if ty_base(&ty) == "KeyValuePair" {
                        if n == "1" { "Value" } else { "Key" }.to_string()
                    } else {
                        format!("Item{}", n.parse::<usize>().unwrap_or(0) + 1)
                    };
                    &mapped.as_str()
                }
                None => seg,
            };
            let el = ty_elem(&ty).map(|(o, e)| (o, e.to_string()));
            if let Some((open, e)) = &el {
                // Enumerating a map gives key/value pairs.
                let item = if *open == '{' { format!("KeyValuePair{{{e}}}") } else { e.clone() };
                let step = match *seg {
                    "[]" => Some(e.clone()),
                    "Value" if ty_base(&ty) == "KeyValuePair" => Some(e.clone()),
                    "<>" | "First" | "FirstOrDefault" | "Single" | "SingleOrDefault" | "Last" | "LastOrDefault" | "ElementAt"
                    | "ElementAtOrDefault" | "Dequeue" | "Pop" | "Peek" => Some(item),
                    "Where" | "OrderBy" | "OrderByDescending" | "ThenBy" | "ThenByDescending" | "Take" | "Skip" | "ToList"
                    | "ToArray" | "ToHashSet" | "Reverse" | "Distinct" | "AsEnumerable" | "Concat" | "Union" | "Except"
                    | "TakeWhile" | "SkipWhile" | "AsReadOnly" | "ToImmutableArray" | "ToImmutableList" | "FindAll" => {
                        Some(if *open == '[' { ty.clone() } else { format!("IEnumerable[{item}]") })
                    }
                    "Values" if *open == '{' => Some(format!("IEnumerable[{e}]")),
                    _ => None,
                };
                if let Some(t) = step {
                    ty = self.unalias_ty(c, &t);
                    continue;
                }
            }
            let base = ty_base(&ty).to_string();
            // A tuple: `Item1`, or an element's name.
            if matches!(base.as_str(), "ValueTuple" | "Tuple") && !self.defines_type(c, &base) {
                let args = crate::extract::ty_args(&ty);
                let named = |a: &str| -> Option<(String, String)> {
                    let (n, t) = a.split_once(':')?;
                    n.chars().all(|c| c.is_alphanumeric() || c == '_').then(|| (n.to_string(), t.to_string()))
                };
                let by_pos = seg.strip_prefix("Item").and_then(|n| n.parse::<usize>().ok()).filter(|n| *n >= 1).map(|n| n - 1);
                let i = by_pos.or_else(|| args.iter().position(|a| named(a).map_or(false, |(n, _)| n == **seg)));
                match i.and_then(|i| args.get(i)) {
                    Some(a) => {
                        let t = named(a).map_or(a.to_string(), |(_, t)| t);
                        ty = self.unalias_ty(c, &t);
                        continue;
                    }
                    None => return Chain::Unknown,
                }
            }
            // A type outside the repository: whatever follows is library code, unless it
            // carries a repository type we cannot follow through (`dict.Select(..)`).
            if !self.defines_type(c, &base) {
                return if el.is_some() { Chain::Unknown } else { Chain::External };
            }
            if matches!(*seg, "<>") {
                return Chain::Unknown;
            }
            let mut next = None;
            for owner in self.with_bases(c, &base) {
                let t = self.member_types(c, &owner, seg);
                match t.len() {
                    0 => continue,
                    1 => next = Some(t[0].clone()),
                    _ => return Chain::Unknown, // overloads with different types
                }
                break;
            }
            match next {
                // The class's own type parameter: the receiver's i-th type argument.
                Some(t) if t.starts_with('$') => {
                    let i: usize = t[1..].parse().unwrap_or(usize::MAX);
                    match crate::extract::ty_args(&ty).get(i) {
                        Some(a) => ty = self.unalias_ty(c, &a.to_string()),
                        None => return Chain::Unknown,
                    }
                }
                Some(t) => ty = self.unalias_ty(c, &t),
                None => return Chain::Unknown,
            }
        }
        let base = ty_base(&ty).to_string();
        if self.defines_type(c, &base) {
            Chain::Type(base)
        } else {
            Chain::External
        }
    }

    fn globals(&mut self, c: &Connection) -> Vec<String> {
        self.globals
            .get_or_insert_with(|| {
                let sql = "SELECT DISTINCT path FROM imports WHERE kind&4<>0 AND kind&3=0";
                match c.prepare_cached(sql) {
                    Ok(mut st) => st.query_map([], |r| r.get(0)).map(|it| it.filter_map(|r| r.ok()).collect()).unwrap_or_default(),
                    Err(_) => vec![],
                }
            })
            .clone()
    }
}

fn arity_ok(d: &DefRow, argc: i32) -> bool {
    if d.arity < 0 {
        return true;
    }
    let (min, max) = (d.arity & 0xFF, (d.arity >> 8) & 0xFF);
    let ok = |a: i32| a >= min && (max == 255 || a <= max);
    ok(argc) || (d.flags & F_EXT != 0 && ok(argc + 1))
}

/// Several definitions are one entity when they are a type and its constructors.
fn ambiguous(b: &[&DefRow]) -> bool {
    if b.len() <= 1 {
        return false;
    }
    let types: Vec<&str> = b.iter().filter(|d| d.kind_n == D_TYPE).map(|d| d.name.as_str()).collect();
    b.iter().filter(|d| !(d.kind_n == D_FUNC && d.container.as_deref() == Some(d.name.as_str()) && types.contains(&d.name.as_str()))).count() > 1
}

/// Follows `names` as members of the first enclosing type that has the first one.
fn own_member_chain(cache: &mut BindCache, c: &Connection, enclosing: &[String], names: &[&str]) -> Chain {
    for t in enclosing {
        match cache.resolve_chain(c, t, names) {
            Chain::Unknown => {}
            r => return r,
        }
    }
    Chain::Unknown
}

/// C# binding: namespaces and `using`s decide which types are visible,
/// qualifiers and receiver types decide the class, argument counts pick
/// among overloads.
fn bind_csharp<'a>(c: &Connection, cache: &mut BindCache, r: &RefRow, v: Vec<&'a DefRow>) -> Vec<&'a DefRow> {
    use std::collections::HashSet;
    let info = match r.def_id {
        Some(id) => cache.info(c, id),
        None => DefInfo::default(),
    };
    let ref_ns = info.ns.clone().or_else(|| cache.file_ns(c, r.file_id));
    let imps = cache.imports(c, r.file_id).clone();
    let rdir = dir_of(&r.path);

    // Namespaces whose types can be named without qualification.
    let mut vis: HashSet<String> = HashSet::from([String::new()]);
    if let Some(ns) = &ref_ns {
        let mut cur = ns.as_str();
        loop {
            vis.insert(cur.to_string());
            match cur.rsplit_once('.') {
                Some((p, _)) => cur = p,
                None => break,
            }
        }
    }
    for i in &imps {
        if i.kind & (IMP_STATIC | IMP_ALIAS) == 0 {
            vis.insert(i.path.clone());
        }
    }
    vis.extend(cache.globals(c));
    let ns_ok = |d: &DefRow| vis.contains(d.ns.as_deref().unwrap_or(""));
    let ns_matches = |d: &DefRow, q: &str| {
        let dn = d.ns.as_deref().unwrap_or("");
        dn == q || dn.ends_with(&format!(".{q}")) || vis.iter().any(|p| !p.is_empty() && format!("{p}.{q}") == dn)
    };

    // The types the reference is written in, and what they inherit.
    let enclosing: Vec<String> = info.chain.iter().filter(|(_, k)| *k == D_TYPE).map(|(n, _)| n.clone()).collect();
    let mut members_of: Vec<String> = info.chain.iter().map(|(n, _)| n.clone()).collect();
    for t in &enclosing {
        for b in cache.with_bases(c, t) {
            if !members_of.contains(&b) {
                members_of.push(b);
            }
        }
    }
    let in_container = |d: &DefRow, names: &[String]| d.container.as_ref().map_or(false, |x| names.contains(x));
    // Members of the nearest type that has any: an override hides what it overrides.
    let nearest = |v: &[&'a DefRow], names: &[String]| -> Vec<&'a DefRow> {
        for n in names {
            let m: Vec<&'a DefRow> = v.iter().copied().filter(|d| d.container.as_deref() == Some(n.as_str())).collect();
            if !m.is_empty() {
                return m;
            }
        }
        vec![]
    };

    let finalize = |mut res: Vec<&'a DefRow>| -> Vec<&'a DefRow> {
        if r.argc >= 0 && matches!(r.kind, R_CALL | R_NEW) {
            let n: Vec<&DefRow> = res.iter().copied().filter(|d| arity_ok(d, r.argc)).collect();
            if !n.is_empty() {
                res = n;
            }
        }
        res
    };
    let keep = |v: &[&'a DefRow], f: &dyn Fn(&DefRow) -> bool| -> Vec<&'a DefRow> { v.iter().copied().filter(|d| f(d)).collect() };

    // `~Start|a|b`: follow the members from the starting type. A written-out start (`=`)
    // that is no repository type is read as dotted text; a chain that leaves the
    // repository binds to nothing; one that cannot be followed is read by its last member.
    let chain: Option<String> = match r.qual.as_deref() {
        Some(q) if q.starts_with('~') => {
            let (written, body) = q[1..].strip_prefix('=').map_or((false, &q[1..]), |b| (true, b));
            let mut parts = body.split('|');
            let start = parts.next().unwrap_or("");
            let segs: Vec<&str> = parts.collect();
            // Element steps (`[]`, `<>`) are not dotted text.
            let step = |s: &str| matches!(s, "[]" | "<>") || s.starts_with('#') || s.contains('!');
            let dotted = || if segs.iter().any(|s| step(s)) { "?".to_string() } else { body.replace('|', ".") };
            // `Name.Db.M()`: a member of this type or a base is found before a type of that name.
            let own = if written {
                let mut all = vec![start];
                all.extend(&segs);
                own_member_chain(cache, c, &enclosing, &all)
            } else {
                Chain::Unknown
            };
            match own {
                Chain::Type(t) => Some(format!(":{t}")),
                Chain::External => return vec![],
                Chain::Unknown if written && !cache.defines_type(c, start) => Some(dotted()),
                Chain::Unknown => match cache.resolve_chain(c, start, &segs) {
                    Chain::Type(t) => Some(format!(":{t}")),
                    Chain::External => return vec![],
                    Chain::Unknown if written => Some(dotted()),
                    Chain::Unknown => Some(segs.last().filter(|s| !step(s)).map_or("?", |s| s).to_string()),
                },
            }
        }
        // `Repo2.M()`: a capitalised name that is no type may be a property of this type or a base.
        Some(q)
            if !q.starts_with(':')
                && q.starts_with(|ch: char| ch.is_ascii_uppercase())
                && !q.contains('.')
                && !imps.iter().any(|i| i.alias.as_deref() == Some(q)) =>
        {
            match own_member_chain(cache, c, &enclosing, &[q]) {
                Chain::Type(t) => Some(format!(":{t}")),
                Chain::External => return vec![],
                Chain::Unknown => None,
            }
        }
        _ => None,
    };
    match chain.as_deref().or(r.qual.as_deref()) {
        // A receiver of known type: its class or a base, else an extension method.
        Some(q) if q.starts_with(':') => {
            let types = cache.with_bases(c, &q[1..]);
            let mut m = nearest(&v, &types);
            if m.is_empty() {
                m = keep(&v, &|d| d.flags & F_EXT != 0);
            }
            let vis_m = keep(&m, &|d| ns_ok(d));
            finalize(if vis_m.is_empty() { m } else { vis_m })
        }
        Some("this") => {
            let m = nearest(&v, &members_of);
            finalize(if m.is_empty() { keep(&v, &|d| dir_of(&d.path) == rdir) } else { m })
        }
        Some("base") => {
            let bases: Vec<String> = members_of.iter().filter(|n| !enclosing.contains(n)).cloned().collect();
            finalize(nearest(&v, &bases))
        }
        Some(q) => {
            // `Alias.Name`: expand a `using Alias = A.B;`.
            let q = match q.split_once('.').map_or((q, ""), |(a, b)| (a, b)) {
                (first, rest) => match imps.iter().find(|i| i.alias.as_deref() == Some(first)) {
                    Some(i) if rest.is_empty() => i.path.clone(),
                    Some(i) => format!("{}.{rest}", i.path),
                    None => q.to_string(),
                },
            };
            let (rest, last) = q.rsplit_once('.').map_or(("", q.as_str()), |(a, b)| (a, b));
            // `Outer.Inner.Go()`: members of the `Inner` nested in `Outer`, not of any other `Inner`.
            if let Some((_, outer)) = rest.rsplit_once('.').or(if rest.is_empty() { None } else { Some(("", rest)) }) {
                let spans = cache.nested_ranges(c, outer, last);
                if !spans.is_empty() {
                    let nested = keep(&v, &|d| {
                        d.container.as_deref() == Some(last) && spans.iter().any(|(f, a, b)| d.file_id == *f && d.line >= *a && d.line <= *b)
                    });
                    if !nested.is_empty() {
                        return finalize(nested);
                    }
                }
            }
            let by_class = keep(&v, &|d| {
                d.container.as_deref() == Some(last)
                    && if rest.is_empty() { ns_ok(d) || in_container(d, &members_of) } else { ns_matches(d, rest) }
            });
            if !by_class.is_empty() {
                return finalize(by_class);
            }
            if !matches!(r.kind, R_CALL | R_FN) {
                let by_ns = keep(&v, &|d| ns_matches(d, &q));
                if !by_ns.is_empty() {
                    return finalize(by_ns);
                }
            }
            // `Math.Clamp`, `File.Exists`: a capitalised name no type or namespace of the
            // repository has is a library type, and the call leaves the repository.
            let first = last.chars().next().map_or(false, |ch| ch.is_ascii_uppercase());
            if first && !last.contains('<') && !cache.defines_type(c, last) {
                return vec![];
            }
            // A value of unknown type: a method on something.
            let m = keep(&v, &|d| d.container.is_some());
            let vis_m = keep(&m, &|d| ns_ok(d));
            finalize(if vis_m.is_empty() { m } else { vis_m })
        }
        None if matches!(r.kind, R_CALL | R_FN) => {
            // Own class, inherited, enclosing methods (local functions), or `using static`.
            let m = nearest(&v, &members_of);
            if !m.is_empty() {
                return finalize(m);
            }
            let statics: Vec<String> =
                imps.iter().filter(|i| i.kind & IMP_STATIC != 0).map(|i| i.path.rsplit('.').next().unwrap_or("").to_string()).collect();
            let m = keep(&v, &|d| in_container(d, &statics) && ns_ok(d));
            if !m.is_empty() {
                return finalize(m);
            }
            // Top-level statements declare functions with no class.
            finalize(keep(&v, &|d| d.container.is_none() && d.file_id == r.file_id))
        }
        None => {
            // A type name: visible through the namespace chain or a `using`, or nested in a type we are in.
            let m = keep(&v, &|d| ns_ok(d) || in_container(d, &members_of));
            if !m.is_empty() {
                return finalize(m);
            }
            // Namespace inference is imperfect: trust the same directory.
            finalize(keep(&v, &|d| dir_of(&d.path) == rdir))
        }
    }
}

fn kind_ok(ref_kind: u8, d: &DefRow) -> bool {
    match ref_kind {
        R_CALL => is_callable(d.kind_n),
        // A property named as a value is a read, not a method group or function pointer.
        R_FN => d.kind_n == D_FUNC,
        R_NEW => matches!(d.kind_n, D_TYPE | D_FUNC),
        R_TYPE | R_IMPL => d.kind_n == D_TYPE,
        _ => true,
    }
}

/// Binds one reference to the definitions it most plausibly names.
fn bind<'a>(c: &Connection, imps: &mut ImportCache, r: &RefRow, cands: &'a [DefRow], scope: &Scope) -> Vec<&'a DefRow> {
    // A language server was asked about this reference: its answer beats the heuristics
    // below. An answer that names no indexed definition is ignored.
    if let Some(a) = imps.lsp_answer(c, r.file_id, r.line, r.col) {
        if a.state == 2 {
            return vec![];
        }
        if let Some(p) = &a.path {
            let hit = cands
                .iter()
                .filter(|d| d.path == *p && d.line <= a.line && a.line <= d.end_line && kind_ok(r.kind, d))
                .min_by_key(|d| d.end_line - d.line);
            if let Some(d) = hit {
                return vec![d];
            }
        }
    }
    // A C `static` function in a .c file is visible only inside that file.
    let visible = |d: &DefRow| d.flags & F_STATIC == 0 || d.file_id == r.file_id || d.path.ends_with(".h");
    // Production code never calls into a test file.
    let reachable = |d: &DefRow| r.ftest || !d.file_test;
    let mut v: Vec<&DefRow> =
        cands.iter().filter(|d| d.lang == r.lang && kind_ok(r.kind, d) && visible(d) && reachable(d)).collect();
    // Platform variants (`event_linux.odin` / `event_windows.odin`): a file built
    // for one platform reads the variants of that platform; generic code reads
    // the platform asked for. If nothing matches, keep every candidate.
    let want = if r.fplat == crate::plat::ALL { scope.target } else { r.fplat };
    let c_lang = r.lang == "c";
    let narrow = |v: Vec<&'a DefRow>| -> Vec<&'a DefRow> {
        let n: Vec<&DefRow> = v.iter().copied().filter(|d| crate::plat::intersects(d.plat, want)).collect();
        if n.is_empty() {
            return v;
        }
        // C: an `arch/<name>/` or `#ifdef CONFIG_X86` definition overrides the
        // generic fallback (`asm-generic`, `lib/`), so the fallback is not a
        // second candidate.
        if c_lang && n.iter().any(|d| d.plat != crate::plat::ALL) {
            return n.into_iter().filter(|d| d.plat != crate::plat::ALL).collect();
        }
        n
    };
    let rdir = dir_of(&r.path);
    let odin = r.lang == "odin";
    if r.lang == "csharp" {
        let v = narrow(bind_csharp(c, imps, r, v));
        return tiered(v, r, rdir);
    }

    // `HashMap::new()` where `HashMap` comes from `use std::...` and no type of that name is
    // defined here: a library call, not some other `new`.
    if r.lang == "rust" {
        if let Some(q) = r.qual.as_deref() {
            if rust_uses_std(imps.imports(c, r.file_id), q) && !v.iter().any(|d| d.container.as_deref() == Some(q)) {
                return vec![];
            }
        }
    }
    match &r.qual {
        Some(q) if odin => {
            // `pkg.name`: only an import alias can qualify a package member.
            let path = imps.imports(c, r.file_id).iter().find(|i| i.alias.as_deref() == Some(q.as_str())).map(|i| i.path.clone());
            let Some(path) = path else { return vec![] };
            let norm = path.rsplit_once(':').map_or(path.as_str(), |x| x.1).to_string();
            let target_dir = if norm.starts_with('.') { join_rel(rdir, &norm) } else { norm };
            v.retain(|d| {
                let dd = dir_of(&d.path);
                dd == target_dir || dd.ends_with(&format!("/{target_dir}"))
            });
            // Several files of the package may define per-platform variants.
            return narrow(v);
        }
        None if odin => v.retain(|d| dir_of(&d.path) == rdir), // a package is its directory
        Some(q) => {
            let by_container: Vec<&DefRow> = v.iter().copied().filter(|d| d.container.as_deref() == Some(q.as_str())).collect();
            if !by_container.is_empty() {
                return narrow(by_container);
            }
            if r.lang == "c" {
                return vec![]; // field call through a pointer: no static target
            }
            if q == "this" || q == "self" || q == "Self" {
                v.retain(|d| dir_of(&d.path) == rdir);
            } else {
                v.retain(|d| d.container.is_some()); // a method on some value
            }
        }
        None => {}
    }
    tiered(narrow(v), r, rdir)
}

/// Keeps the candidates closest to the reference: same file, then same
/// directory, then the longest shared path.
fn tiered<'a>(mut v: Vec<&'a DefRow>, r: &RefRow, rdir: &str) -> Vec<&'a DefRow> {
    if v.len() <= 1 {
        return v;
    }
    let score = |d: &DefRow| {
        let tier = if d.file_id == r.file_id { 3 } else if dir_of(&d.path) == rdir { 2 } else { 1 };
        (tier, common_prefix(&d.path, &r.path))
    };
    let best = v.iter().map(|d| score(d)).max().unwrap();
    v.retain(|d| score(d) == best);
    v
}

fn join_rel(dir: &str, rel: &str) -> String {
    let mut parts: Vec<&str> = if dir.is_empty() { vec![] } else { dir.split('/').collect() };
    for seg in rel.split('/') {
        match seg {
            "." | "" => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

const MAX_TIES: usize = 6;

fn refs_by_name(c: &Connection, name: &str, kinds: &[u8], limit: usize) -> Result<Vec<RefRow>> {
    let ks = kinds.iter().map(|k| k.to_string()).collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT r.file_id, f.path, f.lang, q.name, r.kind, r.line, r.def_id, f.plat, f.test, r.argc, r.col FROM refs r \
         JOIN names n ON n.id=r.name_id JOIN files f ON f.id=r.file_id LEFT JOIN names q ON q.id=r.qual_id \
         WHERE n.name=?1 AND r.kind IN ({ks}) LIMIT ?2"
    );
    let mut st = c.prepare(&sql)?;
    let rows = st.query_map(params![name, limit as i64], |r| {
        Ok(RefRow { file_id: r.get(0)?, path: r.get(1)?, lang: r.get(2)?, qual: r.get(3)?, kind: r.get(4)?, line: r.get(5)?, col: r.get(10)?, def_id: r.get(6)?, fplat: r.get(7)?, ftest: r.get::<_, i64>(8)? != 0, argc: r.get(9)? })
    })?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

fn candidates(c: &Connection, name: &str) -> Result<Vec<DefRow>> {
    let sql = format!("SELECT {DEF_COLS} FROM {DEF_FROM} WHERE n.name=? AND d.kind<>6 LIMIT 2000");
    let mut st = c.prepare(&sql)?;
    let v = st.query_map([name], row)?.filter_map(|r| r.ok()).collect();
    Ok(v)
}

/// Where `target` is referenced. `kinds` selects calls, instantiations, type uses.
pub fn referrers(c: &Connection, targets: &[DefRow], kinds: &[u8], limit: usize, scope: &Scope) -> Result<Vec<Hit>> {
    let target = &targets[0];
    // Looking at a test (or a helper only tests use) means looking at tests.
    let tests = scope.tests || targets.iter().any(|t| t.is_test());
    let cands = candidates(c, &target.name)?;
    let refs = refs_by_name(c, &target.name, kinds, 200_000)?;
    let mut imps = ImportCache::default();
    let mut out = Vec::new();
    for r in &refs {
        if !tests && r.ftest {
            continue;
        }
        let b = bind(c, &mut imps, r, &cands, scope);
        if b.is_empty() || b.len() > MAX_TIES || !b.iter().any(|d| targets.iter().any(|t| t.id == d.id)) {
            continue;
        }
        let (symbol, container, symbol_id) = match r.def_id {
            Some(id) => match def_by_id(c, id) {
                Ok(d) => {
                    if !tests && d.is_test() {
                        continue;
                    }
                    (Some(d.name), d.container, Some(id))
                }
                Err(_) => (None, None, None),
            },
            None => (None, None, None),
        };
        out.push(Hit { path: r.path.clone(), line: r.line, kind: ref_kind_name(r.kind).into(), symbol, container, symbol_id, ambiguous: ambiguous(&b), site_path: r.path.clone(), site_line: r.line, passed: false });
        if out.len() >= limit {
            break;
        }
    }
    out.sort_by(|a, b| (&a.path, a.line).cmp(&(&b.path, b.line)));
    Ok(out)
}

/// What `target` refers to inside its own body.
pub fn callees(c: &Connection, target: &DefRow, limit: usize, scope: &Scope) -> Result<Vec<Hit>> {
    let tests = scope.tests || target.is_test();
    let mut st = c.prepare(
        "SELECT r.file_id, f.path, f.lang, q.name, r.kind, r.line, n.name, f.plat, f.test, r.argc, r.col FROM refs r \
         JOIN names n ON n.id=r.name_id JOIN files f ON f.id=r.file_id LEFT JOIN names q ON q.id=r.qual_id \
         WHERE r.def_id=? AND r.kind IN (1,2,5) ORDER BY r.line",
    )?;
    let rows: Vec<(RefRow, String)> = st
        .query_map([target.id], |r| {
            Ok((
                RefRow { file_id: r.get(0)?, path: r.get(1)?, lang: r.get(2)?, qual: r.get(3)?, kind: r.get(4)?, line: r.get(5)?, col: r.get(10)?, def_id: Some(target.id), fplat: r.get(7)?, ftest: r.get::<_, i64>(8)? != 0, argc: r.get(9)? },
                r.get(6)?,
            ))
        })?
        .filter_map(|r| r.ok())
        .collect();
    let mut cache: HashMap<String, Vec<DefRow>> = HashMap::new();
    let mut imps = ImportCache::default();
    let mut out = Vec::new();
    for (r, name) in rows {
        if !cache.contains_key(&name) {
            cache.insert(name.clone(), candidates(c, &name)?);
        }
        let b = bind(c, &mut imps, &r, &cache[&name], scope);
        let b: Vec<&DefRow> = b.into_iter().filter(|d| tests || !d.is_test()).collect();
        if b.is_empty() || b.len() > MAX_TIES {
            continue; // library, builtin or too ambiguous to name
        }
        for d in &b {
            out.push(Hit {
                path: d.path.clone(),
                line: d.line,
                kind: d.kind.clone(),
                symbol: Some(d.name.clone()),
                container: d.container.clone(),
                symbol_id: Some(d.id),
                ambiguous: ambiguous(&b),
                site_path: r.path.clone(),
                site_line: r.line,
                passed: r.kind == R_FN,
            });
        }
        if out.len() >= limit {
            break;
        }
    }
    out.dedup_by(|a, b| a.symbol_id == b.symbol_id);
    Ok(out)
}

fn ref_kind_name(k: u8) -> &'static str {
    match k {
        R_CALL => "call",
        R_FN => "passes",
        R_NEW => "new",
        R_TYPE => "type",
        R_IMPL => "implements",
        _ => "ref",
    }
}

pub struct Stats {
    pub files: i64,
    pub defs: i64,
    pub refs: i64,
    pub names: i64,
    pub by_lang: Vec<(String, i64)>,
    pub skipped: i64,
}

pub fn stats(c: &Connection) -> Result<Stats> {
    let n = |sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap_or(0);
    let mut st = c.prepare("SELECT lang, COUNT(*) FROM files GROUP BY lang ORDER BY 2 DESC")?;
    let by_lang = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.filter_map(|r| r.ok()).collect();
    Ok(Stats {
        files: n("SELECT COUNT(*) FROM files"),
        defs: n("SELECT COUNT(*) FROM defs"),
        refs: n("SELECT COUNT(*) FROM refs"),
        names: n("SELECT COUNT(*) FROM names"),
        by_lang,
        skipped: n("SELECT COUNT(*) FROM files WHERE state=1"),
    })
}


// ---- views used by the server ----------------------------------------------

pub struct BoundRef {
    pub name: String,
    pub line: u32,
    pub col: u32,
    pub kind: u8,
    pub targets: Vec<DefRow>,
    pub ambiguous: bool,
    pub from_def: Option<i64>,
    /// A language server answered for this reference.
    pub lsp: bool,
    /// The repository defines something with this name (so an empty binding may be a miss).
    pub named: bool,
    /// Where the language's SDK would define a name the repository could not bind.
    pub sdk: Option<SdkHint>,
}

/// A name that may live in the language's SDK (the standard library), with where to look.
#[derive(Clone, Debug)]
pub struct SdkHint {
    pub lang: &'static str,
    /// Odin: the package directory in the SDK (`core/thread`). Rust: a module or type name
    /// (`thread`, `HashMap`) that a file or an `impl` of the definition must match.
    pub module: String,
}

fn rust_std_path(p: &str) -> bool {
    p.starts_with("std::") || p.starts_with("core::") || p.starts_with("alloc::") || matches!(p, "std" | "core" | "alloc")
}

/// `q` is a name a `use` of the standard library brought in (`use std::thread;`, `use std::collections::{HashMap}`).
fn rust_uses_std(imps: &[Imp], q: &str) -> bool {
    imps.iter().any(|i| rust_std_path(&i.path) && (i.alias.as_deref() == Some(q) || i.path.split(|c: char| !(c.is_alphanumeric() || c == '_')).any(|w| w == q)))
}

/// Odin packages from the `core:`, `base:` and `vendor:` collections.
fn sdk_hint(c: &Connection, imps: &mut ImportCache, r: &RefRow, name: &str) -> Option<SdkHint> {
    match r.lang.as_str() {
        "odin" => {
            let q = r.qual.as_deref()?;
            let imp = imps.imports(c, r.file_id).iter().find(|i| i.alias.as_deref() == Some(q))?;
            let (coll, rest) = imp.path.split_once(':')?;
            matches!(coll, "core" | "base" | "vendor").then(|| SdkHint { lang: "odin", module: format!("{coll}/{}", rest.trim_matches('/')) })
        }
        "rust" => {
            let imps = imps.imports(c, r.file_id);
            if let Some(q) = r.qual.as_deref() {
                // `thread::spawn`, `HashMap::new`: the written qualifier names a module or type
                // that a `use` of the standard library brought in.
                return rust_uses_std(imps, q).then(|| SdkHint { lang: "rust", module: q.to_string() });
            }
            // `use std::thread::spawn;` then `spawn(f)`: the module is the one before the name.
            for i in imps {
                if !rust_std_path(&i.path) {
                    continue;
                }
                if let Some((prefix, items)) = i.path.split_once("::{") {
                    if items.trim_end_matches('}').split(',').any(|x| x.trim() == name) {
                        return prefix.rsplit("::").next().map(|m| SdkHint { lang: "rust", module: m.to_string() });
                    }
                } else if let Some((prefix, last)) = i.path.rsplit_once("::") {
                    if last == name {
                        return prefix.rsplit("::").next().map(|m| SdkHint { lang: "rust", module: m.to_string() });
                    }
                }
            }
            None
        }
        _ => None,
    }
}

/// The SDK definitions a hint may mean, in the SDK repository's own database.
pub fn sdk_defs(c: &Connection, h: &SdkHint, name: &str) -> Result<Vec<DefRow>> {
    let cands = candidates(c, name)?;
    let mut v: Vec<DefRow> = cands
        .into_iter()
        .filter(|d| d.lang == h.lang && !d.file_test && matches!(d.kind_n, D_FUNC | D_TYPE | D_CONST | D_MACRO))
        .filter(|d| match h.lang {
            "odin" => dir_of(&d.path) == h.module,
            _ => {
                d.container.as_deref() == Some(h.module.as_str())
                    || d.path.split('/').any(|seg| seg == h.module || seg.strip_suffix(".rs") == Some(h.module.as_str()))
            }
        })
        .collect();
    // Public items of the standard library first; keep the list short.
    v.sort_by_key(|d| (d.container.as_deref() != Some(h.module.as_str()), d.path.clone(), d.line));
    v.truncate(4);
    Ok(v)
}

/// Every definition in a file, in source order.
pub fn file_defs(c: &Connection, path: &str) -> Result<Vec<DefRow>> {
    let sql = format!("SELECT {DEF_COLS} FROM {DEF_FROM} WHERE f.path=? ORDER BY d.line, d.id");
    let v = c.prepare(&sql)?.query_map([path], row)?.filter_map(|r| r.ok()).collect();
    Ok(v)
}

/// The references in a file (or on one line of it), each bound to its targets.
pub fn bound_refs(c: &Connection, path: &str, line: Option<u32>, scope: &Scope) -> Result<Vec<BoundRef>> {
    let sql = "SELECT r.file_id, f.path, f.lang, q.name, r.kind, r.line, n.name, r.col, r.def_id, f.plat, f.test, r.argc FROM refs r \
               JOIN names n ON n.id=r.name_id JOIN files f ON f.id=r.file_id LEFT JOIN names q ON q.id=r.qual_id \
               WHERE f.path=?1 AND (?2 IS NULL OR r.line=?2) ORDER BY r.line, r.col LIMIT 20000";
    let mut st = c.prepare(sql)?;
    let rows: Vec<(RefRow, String, u32)> = st
        .query_map(params![path, line], |r| {
            Ok((
                RefRow { file_id: r.get(0)?, path: r.get(1)?, lang: r.get(2)?, qual: r.get(3)?, kind: r.get(4)?, line: r.get(5)?, col: r.get(7)?, def_id: r.get(8)?, fplat: r.get(9)?, ftest: r.get::<_, i64>(10)? != 0, argc: r.get(11)? },
                r.get(6)?,
                r.get(7)?,
            ))
        })?
        .filter_map(|r| r.ok())
        .collect();
    let mut cache: HashMap<String, Vec<DefRow>> = HashMap::new();
    let mut imps = ImportCache::default();
    let mut out = Vec::new();
    for (r, name, col) in rows {
        if !cache.contains_key(&name) {
            cache.insert(name.clone(), candidates(c, &name)?);
        }
        let b = bind(c, &mut imps, &r, &cache[&name], scope);
        let ambiguous = ambiguous(&b);
        let targets: Vec<DefRow> = if b.len() > MAX_TIES { vec![] } else { b.into_iter().cloned().collect() };
        let lsp = imps.lsp_answer(c, r.file_id, r.line, col).is_some();
        let named = !cache[&name].is_empty();
        let sdk = if targets.is_empty() { sdk_hint(c, &mut imps, &r, &name) } else { None };
        out.push(BoundRef { name, line: r.line, col, kind: r.kind, targets, ambiguous, from_def: r.def_id, lsp, named, sdk });
    }
    Ok(out)
}

pub struct GEdge {
    pub from: i64,
    pub to: i64,
    pub kind: &'static str,
    pub path: String,
    pub line: u32,
    /// Several definitions matched the reference; the edge may be wrong.
    pub ambiguous: bool,
}

pub struct GraphOut {
    /// (definition, level): negative = callers side, positive = callees side.
    pub nodes: Vec<(DefRow, i32)>,
    pub edges: Vec<GEdge>,
    pub truncated: bool,
}

/// Callers up to `up` levels and callees down to `down` levels around `focus`.
pub fn graph(c: &Connection, focus: &DefRow, up: usize, down: usize, limit: usize, scope: &Scope) -> Result<GraphOut> {
    let mut nodes: Vec<(DefRow, i32)> = vec![(focus.clone(), 0)];
    let mut seen: HashMap<i64, i32> = HashMap::from([(focus.id, 0)]);
    let mut edges: Vec<GEdge> = Vec::new();
    let mut truncated = false;
    let callable = is_callable(focus.kind_n);

    // Callers (or, for a type, the places that use it).
    let kinds: &[u8] = if callable { &[R_CALL, R_FN] } else { &[R_NEW, R_TYPE] };
    let mut frontier = vec![focus.clone()];
    for depth in 1..=up as i32 {
        let mut next = Vec::new();
        for d in &frontier {
            let hits = referrers(c, std::slice::from_ref(d), kinds, limit, scope)?;
            for h in hits {
                let Some(from) = h.symbol_id else { continue };
                edges.push(GEdge {
                    from,
                    to: d.id,
                    kind: if h.kind == "new" { "instantiates" } else if h.kind == "type" { "references" } else if h.kind == "passes" { "passes" } else { "calls" },
                    path: h.site_path.clone(),
                    line: h.site_line,
                    ambiguous: h.ambiguous,
                });
                if !seen.contains_key(&from) {
                    if nodes.len() >= limit {
                        truncated = true;
                        continue;
                    }
                    if let Ok(n) = def_by_id(c, from) {
                        seen.insert(from, -depth);
                        nodes.push((n.clone(), -depth));
                        next.push(n);
                    }
                }
            }
        }
        if !callable {
            break; // usages of a type are one level
        }
        frontier = next;
    }

    // Callees.
    if callable {
        let mut frontier = vec![focus.clone()];
        for depth in 1..=down as i32 {
            let mut next = Vec::new();
            for d in &frontier {
                for h in callees(c, d, limit, scope)? {
                    let Some(to) = h.symbol_id else { continue };
                    edges.push(GEdge { from: d.id, to, kind: if h.passed { "passes" } else { "calls" }, path: d.path.clone(), line: h.site_line, ambiguous: h.ambiguous });
                    if !seen.contains_key(&to) {
                        if nodes.len() >= limit {
                            truncated = true;
                            continue;
                        }
                        if let Ok(n) = def_by_id(c, to) {
                            seen.insert(to, depth);
                            nodes.push((n.clone(), depth));
                            next.push(n);
                        }
                    }
                }
            }
            frontier = next;
        }
    }
    Ok(GraphOut { nodes, edges, truncated })
}

/// The types that implement or extend `targets` (a trait, interface or base
/// class). A Rust `impl` block stands for its type when that type is defined
/// in the index; otherwise the block itself is returned.
pub fn implementations(c: &Connection, targets: &[DefRow], limit: usize, scope: &Scope) -> Result<Vec<DefRow>> {
    let target = &targets[0];
    let tests = scope.tests || targets.iter().any(|t| t.is_test());
    let cands = candidates(c, &target.name)?;
    let refs = refs_by_name(c, &target.name, &[R_IMPL], 100_000)?;
    let mut imps = ImportCache::default();
    let mut out: Vec<DefRow> = Vec::new();
    let mut seen: std::collections::HashSet<i64> = std::collections::HashSet::new();
    for r in &refs {
        if !tests && r.ftest {
            continue;
        }
        let b = bind(c, &mut imps, r, &cands, scope);
        if b.is_empty() || b.len() > MAX_TIES || !b.iter().any(|d| targets.iter().any(|t| t.id == d.id)) {
            continue;
        }
        let Some(did) = r.def_id else { continue };
        let Ok(d) = def_by_id(c, did) else { continue };
        let found: Vec<DefRow> = if d.kind_n == D_IMPL {
            // The block names its type; find where that type is defined.
            let types: Vec<DefRow> =
                candidates(c, &d.name)?.into_iter().filter(|t| t.kind_n == D_TYPE && t.lang == d.lang).collect();
            let rank = |t: &DefRow| {
                if t.file_id == d.file_id { 3 } else if dir_of(&t.path) == dir_of(&d.path) { 2 } else { 1 }
            };
            match types.iter().map(rank).max() {
                Some(best) => types.into_iter().filter(|t| rank(t) == best).take(MAX_TIES).collect(),
                None => vec![d],
            }
        } else {
            vec![d]
        };
        for f in found {
            if !tests && f.is_test() {
                continue;
            }
            if seen.insert(f.id) {
                out.push(f);
            }
        }
        if out.len() >= limit {
            break;
        }
    }
    out.sort_by(|a, b| (&a.path, a.line).cmp(&(&b.path, b.line)));
    Ok(out)
}

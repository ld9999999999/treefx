//! HTTP/JSON API over the engine. Shapes follow the Go `core` package so the
//! Go side is a thin client. Every request opens its own read-only database
//! connection; nothing about the graph is held in memory.

use crate::engine::{Engine, Repo, RepoCfg};
use crate::extract::*;
use crate::pipeline::rss_kb;
use crate::query::{self, DefRow, Scope};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

type Res = Result<Value, (u16, String)>;

fn bad<T: std::fmt::Display>(e: T) -> (u16, String) {
    (400, e.to_string())
}
fn internal<T: std::fmt::Display>(e: T) -> (u16, String) {
    (500, e.to_string())
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                    out.push(v);
                    i += 2;
                } else {
                    out.push(b'%');
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

struct Params(HashMap<String, Value>);

impl Params {
    fn s(&self, k: &str) -> Option<String> {
        match self.0.get(k)? {
            Value::String(s) => Some(s.clone()),
            Value::Null => None,
            v => Some(v.to_string()),
        }
    }
    fn req(&self, k: &str) -> Result<String, (u16, String)> {
        self.s(k).filter(|s| !s.is_empty()).ok_or_else(|| bad(format!("missing parameter {k:?}")))
    }
    fn n(&self, k: &str, def: usize) -> usize {
        self.s(k).and_then(|s| s.parse().ok()).unwrap_or(def)
    }
}

/// `tests=1` includes test code; `os=linux` (or `windows/arm64`) sets the
/// platform generic code is read as, default the host.
fn scope(p: &Params) -> Scope {
    let mut sc = Scope::default();
    sc.tests = matches!(p.s("tests").as_deref(), Some("1" | "true" | "yes"));
    if let Some(t) = p.s("os").and_then(|o| crate::plat::named(&o)) {
        sc.target = t;
    }
    sc
}

fn kind_of_def(d: &DefRow) -> &'static str {
    match d.kind_n {
        D_FUNC | D_MACRO => "function",
        D_PROP => "property",
        D_TYPE => "type",
        D_CONST => "constant",
        D_NS => "namespace",
        D_IMPL => "impl",
        _ => "symbol",
    }
}

fn sym(repo: &Repo, d: &DefRow) -> Value {
    json!({
        "id": format!("{}#{}", repo.cfg.id, d.id),
        "name": d.name,
        "kind": kind_of_def(d),
        "repo": repo.cfg.id,
        "path": d.path,
        "abs_path": repo.cfg.root.join(&d.path).to_string_lossy(),
        "line": d.line,
        "end_line": d.end_line,
        "language": d.lang,
        "container": d.container,
        "namespace": d.ns,
        "platform": crate::plat::describe(d.plat),
        "test": d.is_test(),
    })
}

fn parse_id(eng: &Engine, id: &str) -> Result<(Arc<Repo>, i64), (u16, String)> {
    let (r, n) = id.rsplit_once('#').ok_or_else(|| bad(format!("bad symbol id {id:?}")))?;
    let repo = eng.repo(r).map_err(|e| (404, e.to_string()))?;
    Ok((repo, n.parse().map_err(|_| bad(format!("bad symbol id {id:?}")))?))
}

fn conn(r: &Repo) -> Result<rusqlite::Connection, (u16, String)> {
    if !r.db_path.exists() {
        return Err((503, format!("{} is not indexed yet", r.cfg.id)));
    }
    r.ro().map_err(|e| (503, e.to_string()))
}

fn caveat(r: &Repo) -> Option<String> {
    let p = r.pending.load(std::sync::atomic::Ordering::SeqCst);
    (p > 0).then(|| format!("indexing in progress: {p} files not indexed yet; results may be incomplete"))
}

/// The target plus its same-named, equally visible siblings (per-OS variants).
fn target_set(c: &rusqlite::Connection, d: &DefRow, sc: &Scope) -> Vec<DefRow> {
    let mut v = vec![d.clone()];
    if d.flags & F_STATIC == 0 {
        if let Ok(others) = query::resolve_targets(c, &d.name, &Scope { tests: true, ..*sc }) {
            for o in others {
                if o.id != d.id && o.flags & F_STATIC == 0 && o.kind_n == d.kind_n && o.lang == d.lang && o.is_test() == d.is_test() {
                    v.push(o);
                }
            }
        }
    }
    v
}

fn read_lines(repo: &Repo, path: &str) -> Option<Vec<String>> {
    let b = std::fs::read(repo.cfg.root.join(path)).ok()?;
    Some(String::from_utf8_lossy(&b).lines().map(|l| l.to_string()).collect())
}

fn safe_rel(p: &str) -> Result<(), (u16, String)> {
    if p.starts_with('/') || p.split('/').any(|s| s == "..") {
        return Err(bad("path must be repository-relative"));
    }
    Ok(())
}

fn handle(eng: &Arc<Engine>, method: &str, path: &str, p: &Params) -> Res {
    match (method, path) {
        (_, "/v1/health") => Ok(json!({"ok": true})),
        (_, "/v1/status") => {
            let (rss, hwm) = rss_kb();
            Ok(json!({"rss_mb": rss / 1024, "peak_rss_mb": hwm / 1024, "repos": eng.repos().len()}))
        }
        (_, "/v1/repos") => {
            use std::sync::atomic::Ordering::SeqCst;
            Ok(Value::Array(
                eng.repos()
                    .iter()
                    .map(|r| {
                        json!({"id": r.cfg.id, "root": r.cfg.root, "files": r.files.load(SeqCst), "nodes": r.defs.load(SeqCst),
                               "edges": r.refs.load(SeqCst), "pending": r.pending.load(SeqCst), "state": r.state(),
                               "submodules": r.cfg.submodules, "all_submodules": r.cfg.all_submodules, "sdk": r.cfg.sdk})
                    })
                    .collect(),
            ))
        }
        ("POST", "/v1/track") => {
            let cfg = RepoCfg {
                id: p.s("id").unwrap_or_default(),
                root: PathBuf::from(p.req("root")?),
                submodules: p
                    .0
                    .get("submodules")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str()).map(|s| s.trim_matches('/').to_string()).collect())
                    .unwrap_or_default(),
                all_submodules: p.0.get("all_submodules").and_then(|v| v.as_bool()).unwrap_or(false),
                excludes: p
                    .0
                    .get("excludes")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str()).map(String::from).collect())
                    .unwrap_or_default(),
                // {"csharp": ["csharp-ls", "--solution", "x.sln"], "rust": []}: enrich these languages.
                lsp: p
                    .0
                    .get("lsp")
                    .and_then(|v| v.as_object())
                    .map(|o| {
                        o.iter()
                            .filter(|(l, _)| crate::lsp::default_command(l).is_some())
                            .map(|(l, c)| (l.clone(), c.as_array().map(|a| a.iter().filter_map(|x| x.as_str()).map(String::from).collect()).unwrap_or_default()))
                            .collect()
                    })
                    .unwrap_or_default(),
                sdk: p.s("sdk").filter(|l| matches!(l.as_str(), "odin" | "rust")),
            };
            let r = eng.track(cfg).map_err(bad)?;
            Ok(json!({"id": r.cfg.id, "root": r.cfg.root}))
        }
        ("POST", "/v1/untrack") => {
            let id = p.req("id")?;
            // Accept a path as well as an id.
            let id = if eng.repo(&id).is_ok() {
                id
            } else {
                eng.repos().iter().find(|r| r.cfg.root.to_string_lossy() == id).map(|r| r.cfg.id.clone()).unwrap_or(id)
            };
            eng.untrack(&id).map_err(bad)?;
            Ok(json!({"ok": true}))
        }
        (_, "/v1/open") => {
            let (repo, path) = (p.req("repo")?, p.req("path")?);
            safe_rel(&path)?;
            eng.open(&repo, &path).map_err(|e| (404, e.to_string()))?;
            crate::enrich::after_open(eng, &repo, &path);
            Ok(json!({"ok": true}))
        }
        // Ask the language server about the ambiguous references of a file. Without `wait=1`
        // it runs in the background and the answer arrives as an `enriched` event.
        ("POST", "/v1/enrich") => {
            let (repo, path) = (p.req("repo")?, p.req("path")?);
            safe_rel(&path)?;
            let force = p.s("force").is_some_and(|v| v == "1" || v == "true");
            if p.s("wait").is_some_and(|v| v == "1" || v == "true") {
                let s = crate::enrich::enrich(eng, &repo, &path, true, force).map_err(|e| (400, e.to_string()))?;
                return Ok(serde_json::to_value(s).unwrap_or_default());
            }
            let (e, r, pa) = (eng.clone(), repo.clone(), path.clone());
            std::thread::Builder::new()
                .name("lsp-enrich".into())
                .spawn(move || {
                    if let Err(err) = crate::enrich::enrich(&e, &r, &pa, true, force) {
                        e.events.push("error", &r, Some(&pa), json!({"message": err.to_string()}));
                    }
                })
                .map_err(|e| (500, e.to_string()))?;
            Ok(json!({"started": true}))
        }
        // Documentation for the name at a position, from the language server (needs it enabled):
        // `col` counts UTF-16 units from 0, as JavaScript does.
        (_, "/v1/hover") => {
            let (repo, path) = (p.req("repo")?, p.req("path")?);
            safe_rel(&path)?;
            let text = crate::enrich::hover(eng, &repo, &path, p.n("line", 1) as u32, p.n("col", 0) as u32).map_err(|e| (400, e.to_string()))?;
            Ok(json!({"text": text}))
        }
        // Turn language-server enrichment on or off for a repository, keeping its other settings:
        // {"repo": "id", "languages": {"csharp": [], "rust": ["rust-analyzer"]}} (empty list: the
        // default command; an empty object turns it off).
        ("POST", "/v1/lsp") => {
            let id = p.req("repo")?;
            let r = eng.repo(&id).map_err(|e| (404, e.to_string()))?;
            let mut cfg = r.cfg.clone();
            let langs = p.0.get("languages").and_then(|v| v.as_object()).ok_or_else(|| bad("missing parameter \"languages\""))?;
            cfg.lsp.clear();
            for (l, c) in langs {
                if crate::lsp::default_command(l).is_none() {
                    return Err(bad(format!("unknown language {l:?} (csharp, rust, c, odin)")));
                }
                let cmd = c.as_array().map(|a| a.iter().filter_map(|x| x.as_str()).map(String::from).collect()).unwrap_or_default();
                cfg.lsp.insert(l.clone(), cmd);
            }
            eng.track(cfg).map_err(bad)?;
            Ok(json!({"ok": true}))
        }
        (_, "/v1/lsp") => {
            let repos: Vec<Value> = eng
                .repos()
                .iter()
                .map(|r| {
                    let langs: Vec<&str> = ["csharp", "rust", "c", "odin"].into_iter().filter(|l| crate::enrich::command_for(eng, r, l).is_some()).collect();
                    json!({"repo": r.cfg.id, "languages": langs, "config": r.cfg.lsp})
                })
                .collect();
            Ok(json!({"server": eng.lsp.status(), "repos": repos, "mem_cap_mb": eng.opts.lsp_mem_mb}))
        }
        (_, "/v1/locate") => {
            let abs = p.req("path")?;
            match eng.locate(&abs) {
                Some((repo, path)) => Ok(json!({"repo": repo, "path": path})),
                None => Err((404, format!("{abs} is not inside a tracked repository"))),
            }
        }
        (_, "/v1/events") => {
            let wait = Duration::from_millis(p.n("wait", 0).min(25_000) as u64);
            let (evs, next) = eng.events.since(p.n("since", 0) as u64, wait);
            Ok(json!({"events": evs, "next": next}))
        }
        (_, "/v1/files") => {
            let r = eng.repo(&p.req("repo")?).map_err(|e| (404, e.to_string()))?;
            let c = conn(&r)?;
            let mut st = c.prepare("SELECT path, lang, state FROM files ORDER BY path").map_err(internal)?;
            let rows: Vec<Value> = st
                .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, i64>(2)?)))
                .map_err(internal)?
                .filter_map(|x| x.ok())
                .map(|(path, lang, state)| json!({"repo": r.cfg.id, "path": path, "language": lang, "indexed": state != 2}))
                .collect();
            Ok(Value::Array(rows))
        }
        (_, "/v1/file") => {
            let r = eng.repo(&p.req("repo")?).map_err(|e| (404, e.to_string()))?;
            let path = p.req("path")?;
            safe_rel(&path)?;
            let bytes = std::fs::read(r.cfg.root.join(&path)).map_err(|e| (404, format!("{path}: {e}")))?;
            if bytes.len() > 8 << 20 {
                return Err((413, format!("{path} is too large to display")));
            }
            let content = String::from_utf8_lossy(&bytes).to_string();
            let c = conn(&r)?;
            let defs = query::file_defs(&c, &path).map_err(internal)?;
            let symbols: Vec<Value> = defs.iter().filter(|d| d.kind_n != D_IMPL).map(|d| sym(&r, d)).collect();
            let mut calls: BTreeMap<u32, Vec<Value>> = BTreeMap::new();
            let mut seen: HashSet<(u32, i64)> = HashSet::new();
            for br in query::bound_refs(&c, &path, None, &scope(p)).map_err(internal)? {
                for t in &br.targets {
                    if (is_callable(t.kind_n) || t.kind_n == D_TYPE) && seen.insert((br.line, t.id)) {
                        calls.entry(br.line).or_default().push(sym(&r, t));
                    }
                }
            }
            let state = crate::db::file_state(&c, &path);
            Ok(json!({"repo": r.cfg.id, "path": path, "language": defs.first().map(|d| d.lang.clone()).unwrap_or_default(),
                      "content": content, "symbols": symbols, "calls": calls, "indexed": state.map_or(false, |s| s != 2)}))
        }
        (_, "/v1/line") => {
            let r = eng.repo(&p.req("repo")?).map_err(|e| (404, e.to_string()))?;
            let path = p.req("path")?;
            let line = p.n("line", 0) as u32;
            let c = conn(&r)?;
            let mut chain: Vec<&DefRow> = Vec::new();
            let defs = query::file_defs(&c, &path).map_err(internal)?;
            for d in &defs {
                if d.kind_n != D_IMPL && d.line <= line && d.end_line >= line {
                    chain.push(d);
                }
            }
            chain.sort_by_key(|d| (d.end_line - d.line, std::cmp::Reverse(d.line)));
            let enclosing = chain.iter().find(|d| is_callable(d.kind_n) || d.kind_n == D_TYPE).map(|d| sym(&r, d));
            let mut refs: Vec<Value> = Vec::new();
            let mut seen: HashSet<i64> = HashSet::new();
            for br in query::bound_refs(&c, &path, Some(line), &scope(p)).map_err(internal)? {
                for t in &br.targets {
                    if (is_callable(t.kind_n) || t.kind_n == D_TYPE) && seen.insert(t.id) {
                        let mut s = sym(&r, t);
                        s["col"] = json!(br.col);
                        s["ambiguous"] = json!(br.ambiguous);
                        refs.push(s);
                    }
                }
            }
            // Names the repository cannot bind that the language's SDK defines (`thread.create`):
            // only for jumping to a definition, so they are kept apart from `refs`.
            let mut sdk_refs: Vec<Value> = Vec::new();
            for br in query::bound_refs(&c, &path, Some(line), &scope(p)).map_err(internal)? {
                if let Some(h) = &br.sdk {
                    for (sr, d) in crate::sdk::lookup(eng, h, &br.name) {
                        let mut s = sym(&sr, &d);
                        s["col"] = json!(br.col);
                        sdk_refs.push(s);
                    }
                }
            }
            let indexed = crate::db::file_state(&c, &path).map_or(false, |s| s != 2);
            Ok(json!({"repo": r.cfg.id, "path": path, "line": line, "enclosing": enclosing, "indexed": indexed,
                      "chain": chain.iter().map(|d| sym(&r, d)).collect::<Vec<_>>(), "refs": refs, "sdk_refs": sdk_refs}))
        }
        // Every reference on a line with all the definitions it matched, so the UI can
        // show what an ambiguous call could be.
        (_, "/v1/site") => {
            let r = eng.repo(&p.req("repo")?).map_err(|e| (404, e.to_string()))?;
            let path = p.req("path")?;
            let line = p.n("line", 0) as u32;
            let c = conn(&r)?;
            let mut out: Vec<Value> = Vec::new();
            for br in query::bound_refs(&c, &path, Some(line), &scope(p)).map_err(internal)? {
                if br.targets.is_empty() {
                    continue;
                }
                let kind = match br.kind {
                    R_NEW => "instantiates",
                    R_TYPE => "references",
                    R_FN => "passes",
                    _ => "calls",
                };
                out.push(json!({"name": br.name, "col": br.col, "kind": kind, "ambiguous": br.ambiguous, "lsp": br.lsp,
                                "targets": br.targets.iter().map(|t| sym(&r, t)).collect::<Vec<_>>()}));
            }
            Ok(Value::Array(out))
        }
        (_, "/v1/search") => {
            let q = p.req("q")?;
            let limit = p.n("limit", 30);
            let kind = match p.s("kind").filter(|k| !k.is_empty()) {
                Some(k) => Some(match k.as_str() {
                    "method" | "constructor" | "closure" | "lambda" => D_FUNC,
                    "class" | "struct" | "interface" | "enum" | "trait" | "record" => D_TYPE,
                    other => def_kind_from_name(other).ok_or_else(|| bad(format!("unknown kind {other}")))?,
                }),
                None => None,
            };
            let mut out = Vec::new();
            let repos = match p.s("repo").filter(|s| !s.is_empty()) {
                Some(id) => vec![eng.repo(&id).map_err(|e| (404, e.to_string()))?],
                None => eng.repos_visible(),
            };
            for r in repos {
                let Ok(c) = conn(&r) else { continue };
                for d in query::search(&c, &q, kind, limit, &scope(p)).map_err(internal)? {
                    out.push(sym(&r, &d));
                }
                if out.len() >= limit {
                    break;
                }
            }
            out.truncate(limit);
            Ok(Value::Array(out))
        }
        (_, "/v1/resolve") => {
            let t = p.req("target")?;
            let repos = match p.s("repo").filter(|s| !s.is_empty()) {
                Some(id) => vec![eng.repo(&id).map_err(|e| (404, e.to_string()))?],
                None => eng.repos_visible(),
            };
            let mut out = Vec::new();
            for r in repos {
                let Ok(c) = conn(&r) else { continue };
                if let Ok(v) = query::resolve_targets(&c, &t, &scope(p)) {
                    out.extend(v.iter().map(|d| sym(&r, d)));
                }
                if !out.is_empty() && p.s("repo").is_none() && t.contains(':') {
                    break;
                }
            }
            if out.is_empty() {
                return Err((404, format!("nothing matches {t:?}")));
            }
            Ok(Value::Array(out))
        }
        (_, "/v1/symbol") => {
            let (r, n) = parse_id(eng, &p.req("id")?)?;
            let c = conn(&r)?;
            let d = query::def_by_id(&c, n).map_err(|e| (404, e.to_string()))?;
            Ok(sym(&r, &d))
        }
        (_, "/v1/graph") => {
            let (r, n) = parse_id(eng, &p.req("id")?)?;
            let c = conn(&r)?;
            let d = query::def_by_id(&c, n).map_err(|e| (404, e.to_string()))?;
            let (up, down, limit) = (p.n("up", 1), p.n("down", 1), p.n("limit", 60));
            let g = query::graph(&c, &d, up.min(6), down.min(6), limit, &scope(p)).map_err(internal)?;
            let levels: BTreeMap<String, i32> = g.nodes.iter().map(|(d, l)| (format!("{}#{}", r.cfg.id, d.id), *l)).collect();
            let nodes: Vec<Value> = g.nodes.iter().map(|(d, _)| sym(&r, d)).collect();
            let edges: Vec<Value> = g
                .edges
                .iter()
                .map(|e| {
                    json!({"from": format!("{}#{}", r.cfg.id, e.from), "to": format!("{}#{}", r.cfg.id, e.to),
                           "kind": e.kind, "path": e.path, "line": e.line, "ambiguous": e.ambiguous})
                })
                .collect();
            Ok(json!({"focus": format!("{}#{}", r.cfg.id, d.id), "nodes": nodes, "edges": edges, "levels": levels,
                      "truncated": g.truncated, "caveat": caveat(&r)}))
        }
        (_, "/v1/usages") => {
            let (r, n) = parse_id(eng, &p.req("id")?)?;
            let c = conn(&r)?;
            let d = query::def_by_id(&c, n).map_err(|e| (404, e.to_string()))?;
            let limit = p.n("limit", 200);
            let want = p.s("kind").filter(|k| !k.is_empty());
            let kinds: Vec<u8> = match want.as_deref() {
                Some("instantiates") => vec![R_NEW],
                Some("calls") => vec![R_CALL],
                Some("passes") => vec![R_FN],
                Some("references") => vec![R_TYPE],
                _ => vec![R_CALL, R_NEW, R_TYPE, R_FN],
            };
            let sc = scope(p);
            let targets = target_set(&c, &d, &sc);
            let hits = query::referrers(&c, &targets, &kinds, limit, &sc).map_err(internal)?;
            let mut lines: HashMap<String, Option<Vec<String>>> = HashMap::new();
            let mut refs = Vec::new();
            let mut gnodes = vec![sym(&r, &d)];
            let mut levels: BTreeMap<String, i32> = BTreeMap::new();
            let fid = format!("{}#{}", r.cfg.id, d.id);
            levels.insert(fid.clone(), 0);
            let mut gedges = Vec::new();
            let mut seen_node: HashSet<i64> = HashSet::from([d.id]);
            for h in &hits {
                let kind = match h.kind.as_str() {
                    "new" => "instantiates",
                    "type" => "references",
                    "passes" => "passes",
                    _ => "calls",
                };
                let ctx = lines
                    .entry(h.path.clone())
                    .or_insert_with(|| read_lines(&r, &h.path))
                    .as_ref()
                    .and_then(|ls| ls.get(h.line as usize - 1))
                    .map(|l| l.trim().chars().take(200).collect::<String>());
                let from = match h.symbol_id {
                    Some(id) => query::def_by_id(&c, id).ok(),
                    None => None,
                };
                let fsym = match &from {
                    Some(f) => sym(&r, f),
                    None => json!({"id": format!("{}#file:{}", r.cfg.id, h.path), "name": h.path.rsplit('/').next().unwrap_or(""),
                                   "kind": "file", "repo": r.cfg.id, "path": h.path, "line": 1, "end_line": 1}),
                };
                let from_id = fsym["id"].as_str().unwrap_or("").to_string();
                refs.push(json!({"symbol": fsym, "kind": kind, "path": h.path, "line": h.line, "context": ctx, "ambiguous": h.ambiguous}));
                gedges.push(json!({"from": from_id, "to": fid, "kind": kind, "path": h.path, "line": h.line, "context": ctx, "ambiguous": h.ambiguous}));
                if let Some(f) = &from {
                    if seen_node.insert(f.id) {
                        gnodes.push(sym(&r, f));
                        levels.insert(from_id, -1);
                    }
                }
            }
            Ok(json!({"refs": refs, "graph": {"focus": fid, "nodes": gnodes, "edges": gedges, "levels": levels,
                      "truncated": hits.len() >= limit, "caveat": caveat(&r)}}))
        }
        (_, "/v1/impls") => {
            let (r, n) = parse_id(eng, &p.req("id")?)?;
            let c = conn(&r)?;
            let d = query::def_by_id(&c, n).map_err(|e| (404, e.to_string()))?;
            if d.kind_n != D_TYPE {
                return Ok(json!([]));
            }
            let sc = scope(p);
            let targets = target_set(&c, &d, &sc);
            let v = query::implementations(&c, &targets, p.n("limit", 200), &sc).map_err(internal)?;
            Ok(Value::Array(v.iter().map(|x| sym(&r, x)).collect()))
        }
        _ => Err((404, format!("no such endpoint {path}"))),
    }
}

pub fn bind(addr: &str) -> anyhow::Result<Arc<tiny_http::Server>> {
    let server = tiny_http::Server::http(addr).map_err(|e| anyhow::anyhow!("listen {addr}: {e}"))?;
    Ok(Arc::new(server))
}

pub fn serve(eng: Arc<Engine>, addr: &str, threads: usize) -> anyhow::Result<()> {
    serve_bound(bind(addr)?, eng, addr, threads)
}

pub fn serve_bound(server: Arc<tiny_http::Server>, eng: Arc<Engine>, addr: &str, threads: usize) -> anyhow::Result<()> {
    eprintln!("tfx: listening on http://{addr}");
    let mut hs = Vec::new();
    for _ in 0..threads {
        let (server, eng) = (server.clone(), eng.clone());
        hs.push(std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let method = req.method().as_str().to_string();
                let url = req.url().to_string();
                // Browsers add Origin to cross-site requests; this API is for local clients only.
                let cross = req.headers().iter().any(|h| h.field.equiv("Origin"));
                let (path, query) = url.split_once('?').unwrap_or((&url, ""));
                let mut params: HashMap<String, Value> = HashMap::new();
                for kv in query.split('&').filter(|s| !s.is_empty()) {
                    let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                    params.insert(pct_decode(k), Value::String(pct_decode(v)));
                }
                if method == "POST" {
                    let mut body = String::new();
                    let _ = std::io::Read::read_to_string(&mut std::io::Read::take(req.as_reader(), 1 << 20), &mut body);
                    if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&body) {
                        params.extend(m);
                    }
                }
                let res = if cross {
                    Err((403, "cross-origin requests are not allowed".to_string()))
                } else {
                    let eng2 = eng.clone();
                    let p = Params(params);
                    let path = path.to_string();
                    // A panic in one query must not take the server down.
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle(&eng2, &method, &path, &p)))
                        .unwrap_or_else(|_| Err((500, "internal error".to_string())))
                };
                let (code, body) = match res {
                    Ok(v) => (200, v.to_string()),
                    Err((c, m)) => (c, json!({"error": m}).to_string()),
                };
                let resp = tiny_http::Response::from_string(body)
                    .with_status_code(code)
                    .with_header(tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap());
                let _ = req.respond(resp);
            }
        }));
    }
    for h in hs {
        let _ = h.join();
    }
    Ok(())
}

//! SQLite storage. Everything lives on disk; the process keeps only small
//! caches, so memory does not grow with repository size.

use crate::extract::Facts;
use crate::lang::Lang;
use anyhow::Result;
use rusqlite::{params, Connection, OpenFlags};
use std::collections::HashMap;
use std::path::Path;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT);
CREATE TABLE IF NOT EXISTS files(
  id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, lang TEXT NOT NULL,
  size INTEGER NOT NULL, mtime INTEGER NOT NULL, state INTEGER NOT NULL DEFAULT 0,
  test INTEGER NOT NULL DEFAULT 0, plat INTEGER NOT NULL DEFAULT -1);
CREATE TABLE IF NOT EXISTS names(id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);
CREATE TABLE IF NOT EXISTS defs(
  id INTEGER PRIMARY KEY, file_id INTEGER NOT NULL, name_id INTEGER NOT NULL,
  kind INTEGER NOT NULL, line INTEGER NOT NULL, end_line INTEGER NOT NULL, parent INTEGER,
  flags INTEGER NOT NULL DEFAULT 0, plat INTEGER NOT NULL DEFAULT -1,
  ns_id INTEGER, arity INTEGER NOT NULL DEFAULT -1);
CREATE TABLE IF NOT EXISTS refs(
  file_id INTEGER NOT NULL, name_id INTEGER NOT NULL, qual_id INTEGER,
  kind INTEGER NOT NULL, line INTEGER NOT NULL, col INTEGER NOT NULL DEFAULT 0, def_id INTEGER,
  argc INTEGER NOT NULL DEFAULT -1);
CREATE TABLE IF NOT EXISTS imports(file_id INTEGER NOT NULL, alias TEXT, path TEXT NOT NULL, kind INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS members(file_id INTEGER NOT NULL, owner_id INTEGER NOT NULL, name_id INTEGER NOT NULL, ty_id INTEGER NOT NULL);
-- Answers of a language server for references the heuristics left ambiguous. state 1: a
-- definition at tpath:tline; 2: outside the repository. Dropped with the file's refs.
CREATE TABLE IF NOT EXISTS lsp(
  file_id INTEGER NOT NULL, line INTEGER NOT NULL, col INTEGER NOT NULL, state INTEGER NOT NULL,
  tpath TEXT, tline INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(file_id, line, col)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS members_file ON members(file_id);
CREATE INDEX IF NOT EXISTS members_owner ON members(owner_id, name_id);
CREATE INDEX IF NOT EXISTS defs_name ON defs(name_id);
CREATE INDEX IF NOT EXISTS defs_file ON defs(file_id);
CREATE INDEX IF NOT EXISTS refs_name ON refs(name_id);
CREATE INDEX IF NOT EXISTS refs_file ON refs(file_id);
CREATE INDEX IF NOT EXISTS refs_def ON refs(def_id);
CREATE INDEX IF NOT EXISTS imports_file ON imports(file_id);
"#;

pub fn open_rw(path: &Path) -> Result<Connection> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let c = Connection::open(path)?;
    // Set busy_timeout first so PRAGMA journal_mode=WAL and schema checks wait
    // instead of failing immediately with SQLITE_BUSY.
    c.busy_timeout(std::time::Duration::from_millis(10_000))?;
    let mode: String = c.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap_or_default();
    if !mode.eq_ignore_ascii_case("wal") {
        c.execute_batch("PRAGMA journal_mode=WAL;")?;
    }
    c.execute_batch(
        "PRAGMA synchronous=NORMAL; PRAGMA cache_size=-32768;
         PRAGMA temp_store=FILE; PRAGMA mmap_size=0; PRAGMA wal_autocheckpoint=4000;",
    )?;
    let has_schema: bool =
        c.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='files')", [], |r| r.get(0)).unwrap_or(false);
    if !has_schema {
        c.execute_batch(SCHEMA)?;
    }
    // Databases written by older versions gain the new columns in place; the
    // extract version then makes the next scan index every file again.
    for (table, col, def) in [
        ("files", "test", "INTEGER NOT NULL DEFAULT 0"),
        ("files", "plat", "INTEGER NOT NULL DEFAULT -1"),
        ("defs", "flags", "INTEGER NOT NULL DEFAULT 0"),
        ("defs", "plat", "INTEGER NOT NULL DEFAULT -1"),
        ("defs", "ns_id", "INTEGER"),
        ("defs", "arity", "INTEGER NOT NULL DEFAULT -1"),
        ("refs", "col", "INTEGER NOT NULL DEFAULT 0"),
        ("refs", "argc", "INTEGER NOT NULL DEFAULT -1"),
        ("imports", "kind", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        if c.prepare(&format!("SELECT {col} FROM {table} LIMIT 0")).is_err() {
            c.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {col} {def}"))?;
        }
    }
    Ok(c)
}

pub fn open_ro(path: &Path) -> Result<Connection> {
    let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    c.busy_timeout(std::time::Duration::from_millis(10_000))?;
    c.execute_batch("PRAGMA cache_size=-32768; PRAGMA mmap_size=0; PRAGMA query_only=1;")?;
    Ok(c)
}

fn clear_file(c: &Connection, id: i64) -> Result<()> {
    c.execute("DELETE FROM defs WHERE file_id=?", [id])?;
    c.execute("DELETE FROM refs WHERE file_id=?", [id])?;
    c.execute("DELETE FROM imports WHERE file_id=?", [id])?;
    c.execute("DELETE FROM members WHERE file_id=?", [id])?;
    c.execute("DELETE FROM lsp WHERE file_id=?", [id])?;
    Ok(())
}

/// Batched writer: one transaction per batch, a bounded name cache.
pub struct Writer<'a> {
    c: &'a Connection,
    names: HashMap<String, i64>,
    next_def: i64,
    pub files: u64,
    pub defs: u64,
    pub refs: u64,
    /// Net change in stored rows since the last `take_deltas`.
    d_defs: i64,
    d_refs: i64,
}

const NAME_CACHE_MAX: usize = 200_000;

impl<'a> Writer<'a> {
    pub fn new(c: &'a Connection) -> Result<Self> {
        let next_def: i64 = c.query_row("SELECT COALESCE(MAX(id),0)+1 FROM defs", [], |r| r.get(0))?;
        Ok(Writer { c, names: HashMap::new(), next_def, files: 0, defs: 0, refs: 0, d_defs: 0, d_refs: 0 })
    }

    fn name_id(&mut self, name: &str) -> Result<i64> {
        if let Some(&id) = self.names.get(name) {
            return Ok(id);
        }
        self.c.prepare_cached("INSERT OR IGNORE INTO names(name) VALUES(?)")?.execute([name])?;
        let id: i64 = self.c.prepare_cached("SELECT id FROM names WHERE name=?")?.query_row([name], |r| r.get(0))?;
        if self.names.len() >= NAME_CACHE_MAX {
            self.names.clear();
        }
        self.names.insert(name.to_string(), id);
        Ok(id)
    }

    pub fn begin(&self) -> Result<()> {
        self.c.execute_batch("BEGIN")?;
        Ok(())
    }
    pub fn commit(&self) -> Result<()> {
        self.c.execute_batch("COMMIT")?;
        Ok(())
    }

    pub fn write_file(&mut self, rel: &str, lang: &str, size: u64, mtime: i64, state: i64, f: &Facts) -> Result<()> {
        let l = Lang::from_name(lang);
        let is_test = l.map_or(false, |l| l.is_test_path(rel)) as i64;
        let plat = l.map_or(crate::plat::ALL, |l| crate::plat::from_path(l, rel)) & f.plat;
        let existing: Option<i64> =
            self.c.prepare_cached("SELECT id FROM files WHERE path=?")?.query_row([rel], |r| r.get(0)).ok();
        let fid = match existing {
            Some(id) => {
                let od: i64 = self.c.query_row("SELECT COUNT(*) FROM defs WHERE file_id=?", [id], |r| r.get(0))?;
                let or_: i64 = self.c.query_row("SELECT COUNT(*) FROM refs WHERE file_id=?", [id], |r| r.get(0))?;
                self.d_defs -= od;
                self.d_refs -= or_;
                clear_file(self.c, id)?;
                self.c
                    .prepare_cached("UPDATE files SET lang=?, size=?, mtime=?, state=?, test=?, plat=? WHERE id=?")?
                    .execute(params![lang, size as i64, mtime, state, is_test, plat, id])?;
                id
            }
            None => {
                self.c
                    .prepare_cached("INSERT INTO files(path,lang,size,mtime,state,test,plat) VALUES(?,?,?,?,?,?,?)")?
                    .execute(params![rel, lang, size as i64, mtime, state, is_test, plat])?;
                self.c.last_insert_rowid()
            }
        };
        let base = self.next_def;
        for (i, d) in f.defs.iter().enumerate() {
            let nid = self.name_id(&d.name)?;
            let parent = if d.parent >= 0 { Some(base + d.parent as i64) } else { None };
            let ns_id = match &d.ns {
                Some(n) => Some(self.name_id(n)?),
                None => None,
            };
            self.c
                .prepare_cached("INSERT INTO defs(id,file_id,name_id,kind,line,end_line,parent,flags,plat,ns_id,arity) VALUES(?,?,?,?,?,?,?,?,?,?,?)")?
                .execute(params![base + i as i64, fid, nid, d.kind, d.line, d.end_line, parent, d.flags, d.plat, ns_id, d.arity])?;
        }
        self.next_def += f.defs.len() as i64;
        for r in &f.refs {
            let nid = self.name_id(&r.name)?;
            let qid = match &r.qual {
                Some(q) => Some(self.name_id(q)?),
                None => None,
            };
            let def = if r.def >= 0 { Some(base + r.def as i64) } else { None };
            self.c
                .prepare_cached("INSERT INTO refs(file_id,name_id,qual_id,kind,line,col,def_id,argc) VALUES(?,?,?,?,?,?,?,?)")?
                .execute(params![fid, nid, qid, r.kind, r.line, r.col, def, r.argc])?;
        }
        for i in &f.imports {
            self.c
                .prepare_cached("INSERT INTO imports(file_id,alias,path,kind) VALUES(?,?,?,?)")?
                .execute(params![fid, i.alias, i.path, i.kind])?;
        }
        for m in &f.members {
            let (o, n, t) = (self.name_id(&m.owner)?, self.name_id(&m.name)?, self.name_id(&m.ty)?);
            self.c.prepare_cached("INSERT INTO members(file_id,owner_id,name_id,ty_id) VALUES(?,?,?,?)")?.execute(params![fid, o, n, t])?;
        }
        self.files += 1;
        self.defs += f.defs.len() as u64;
        self.refs += f.refs.len() as u64;
        self.d_defs += f.defs.len() as i64;
        self.d_refs += f.refs.len() as i64;
        Ok(())
    }

    pub fn take_deltas(&mut self) -> (i64, i64) {
        let r = (self.d_defs, self.d_refs);
        self.d_defs = 0;
        self.d_refs = 0;
        r
    }
}

pub const STATE_OK: i64 = 0;
pub const STATE_SKIPPED: i64 = 1;
pub const STATE_PENDING: i64 = 2;

#[derive(Default, Debug, Clone)]
pub struct ScanResult {
    pub added: usize,
    pub changed: usize,
    pub removed: usize,
    pub pending: i64,
}

/// Reconciles the `files` table with a fresh file listing. New and changed
/// files become pending (their old facts stay queryable until replaced);
/// vanished files are removed.
pub fn scan(c: &Connection, files: &[crate::files::FileEntry]) -> Result<ScanResult> {
    let mut known: HashMap<String, (i64, i64, i64, i64)> = HashMap::new();
    {
        let mut st = c.prepare("SELECT path, id, size, mtime, test FROM files")?;
        for r in st.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, (r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?)))
        })? {
            let (p, v) = r?;
            known.insert(p, v);
        }
    }
    let mut res = ScanResult::default();
    c.execute_batch("BEGIN")?;
    // Extraction changed since these files were indexed: index them again.
    // (Their old facts keep answering queries until replaced.)
    if get_meta(c, "extract_version").as_deref() != Some(crate::extract::EXTRACT_VERSION) {
        c.execute("UPDATE files SET state=2", [])?;
        set_meta(c, "extract_version", crate::extract::EXTRACT_VERSION)?;
    }
    for f in files {
        match known.remove(&f.rel) {
            None => {
                let plat = crate::plat::from_path(f.lang, &f.rel);
                c.prepare_cached("INSERT INTO files(path,lang,size,mtime,state,test,plat) VALUES(?,?,?,?,2,?,?)")?
                    .execute(params![f.rel, f.lang.name(), f.size as i64, f.mtime, f.lang.is_test_path(&f.rel) as i64, plat])?;
                res.added += 1;
            }
            Some((id, size, mtime, test)) => {
                // Test-ness follows the path, so it is kept current here.
                let t = f.lang.is_test_path(&f.rel) as i64;
                if t != test {
                    c.execute("UPDATE files SET test=? WHERE id=?", params![t, id])?;
                }
                if size != f.size as i64 || mtime != f.mtime {
                    c.prepare_cached("UPDATE files SET size=?, mtime=?, state=2 WHERE id=?")?
                        .execute(params![f.size as i64, f.mtime, id])?;
                    res.changed += 1;
                }
            }
        }
    }
    for (_, (id, _, _, _)) in known {
        clear_file(c, id)?;
        c.execute("DELETE FROM files WHERE id=?", [id])?;
        res.removed += 1;
    }
    c.execute_batch("COMMIT")?;
    res.pending = count_pending(c)?;
    Ok(res)
}

pub fn count_pending(c: &Connection) -> Result<i64> {
    Ok(c.query_row("SELECT COUNT(*) FROM files WHERE state=2", [], |r| r.get(0))?)
}

#[derive(Debug, Clone)]
pub struct Pending {
    pub id: i64,
    pub path: String,
    pub lang: String,
    pub size: i64,
    pub mtime: i64,
}

fn pending_row(r: &rusqlite::Row) -> rusqlite::Result<Pending> {
    Ok(Pending { id: r.get(0)?, path: r.get(1)?, lang: r.get(2)?, size: r.get(3)?, mtime: r.get(4)? })
}

/// The next pending files after `after_id`, in id (= path) order.
pub fn pending_page(c: &Connection, after_id: i64, limit: usize) -> Result<Vec<Pending>> {
    let mut st = c.prepare_cached("SELECT id,path,lang,size,mtime FROM files WHERE state=2 AND id>? ORDER BY id LIMIT ?")?;
    let v = st.query_map(params![after_id, limit as i64], pending_row)?.filter_map(|r| r.ok()).collect();
    Ok(v)
}

/// Pending files whose path starts with `prefix` (a file path or `dir/`).
pub fn pending_under(c: &Connection, prefix: &str, limit: usize) -> Result<Vec<Pending>> {
    let mut hi = prefix.to_string();
    hi.push('\u{10FFFF}');
    let mut st = c.prepare_cached("SELECT id,path,lang,size,mtime FROM files WHERE state=2 AND path>=?1 AND path<?2 ORDER BY path LIMIT ?3")?;
    let v = st.query_map(params![prefix, hi, limit as i64], pending_row)?.filter_map(|r| r.ok()).collect();
    Ok(v)
}

/// Pending files whose path ends with `suffix` (C `#include` targets).
pub fn pending_suffix(c: &Connection, suffix: &str, limit: usize) -> Result<Vec<Pending>> {
    let mut st = c.prepare_cached("SELECT id,path,lang,size,mtime FROM files WHERE state=2 AND (path=?1 OR path LIKE '%/'||?1) LIMIT ?2")?;
    let v = st.query_map(params![suffix, limit as i64], pending_row)?.filter_map(|r| r.ok()).collect();
    Ok(v)
}

/// Pending files inside any directory whose path ends with `dir`.
pub fn pending_dir(c: &Connection, dir: &str, limit: usize) -> Result<Vec<Pending>> {
    let mut st = c.prepare_cached(
        "SELECT id,path,lang,size,mtime FROM files WHERE state=2 AND (path LIKE ?1||'/%' OR path LIKE '%/'||?1||'/%') ORDER BY path LIMIT ?2",
    )?;
    let v = st.query_map(params![dir, limit as i64], pending_row)?.filter_map(|r| r.ok()).collect();
    Ok(v)
}

pub fn file_stat(c: &Connection, path: &str) -> Option<(i64, i64, i64)> {
    c.query_row("SELECT state, size, mtime FROM files WHERE path=?", [path], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).ok()
}

pub fn file_state(c: &Connection, path: &str) -> Option<i64> {
    c.query_row("SELECT state FROM files WHERE path=?", [path], |r| r.get(0)).ok()
}

/// Marks one file pending (it changed on disk).
pub fn mark_pending(c: &Connection, path: &str, size: i64, mtime: i64) -> Result<bool> {
    let n = c.execute("UPDATE files SET size=?, mtime=?, state=2 WHERE path=?", params![size, mtime, path])?;
    Ok(n > 0)
}

pub fn remove_file(c: &Connection, path: &str) -> Result<bool> {
    let id: Option<i64> = c.query_row("SELECT id FROM files WHERE path=?", [path], |r| r.get(0)).ok();
    match id {
        Some(id) => {
            clear_file(c, id)?;
            c.execute("DELETE FROM files WHERE id=?", [id])?;
            Ok(true)
        }
        None => Ok(false),
    }
}

pub fn file_imports(c: &Connection, path: &str) -> Vec<(Option<String>, String)> {
    let Ok(mut st) = c.prepare_cached("SELECT i.alias, i.path FROM imports i JOIN files f ON f.id=i.file_id WHERE f.path=?") else {
        return vec![];
    };
    st.query_map([path], |r| Ok((r.get(0)?, r.get(1)?))).map(|it| it.filter_map(|r| r.ok()).collect()).unwrap_or_default()
}

pub fn count_all(c: &Connection) -> (i64, i64, i64, i64) {
    let n = |sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap_or(0);
    (n("SELECT COUNT(*) FROM files"), n("SELECT COUNT(*) FROM files WHERE state=2"), n("SELECT COUNT(*) FROM defs"), n("SELECT COUNT(*) FROM refs"))
}

pub fn set_meta(c: &Connection, k: &str, v: &str) -> Result<()> {
    c.execute("INSERT INTO meta(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [k, v])?;
    Ok(())
}

pub fn get_meta(c: &Connection, k: &str) -> Option<String> {
    c.query_row("SELECT value FROM meta WHERE key=?", [k], |r| r.get(0)).ok()
}

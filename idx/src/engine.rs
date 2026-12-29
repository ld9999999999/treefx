//! The long-running side: repositories, the indexing scheduler, the file
//! watcher and the event log the UI follows.

use crate::db;
use crate::files::{self, ListOpts};
use crate::lang::Lang;
use crate::pipeline::{self, Boost, Control, RunOpts};
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RepoCfg {
    pub id: String,
    pub root: PathBuf,
    #[serde(default)]
    pub submodules: Vec<String>,
    #[serde(default)]
    pub all_submodules: bool,
    #[serde(default)]
    pub excludes: Vec<String>,
    /// Languages whose references are enriched by a language server, with the command to
    /// run (empty: the default one). See `enrich.rs`.
    #[serde(default)]
    pub lsp: BTreeMap<String, Vec<String>>,
    /// Set when this repository is the source of a language's SDK (`odin`, `rust`): it is
    /// indexed like any other, but only "go to definition" looks into it (it stays out of
    /// searches, callers and the repository list of the UI).
    #[serde(default)]
    pub sdk: Option<String>,
}

pub struct EngineOpts {
    pub workers: usize,
    pub budget_bytes: usize,
    pub max_file_bytes: u64,
    pub rescan_every: Duration,
    pub cache_dir: PathBuf,
    pub config_path: PathBuf,
    pub watch: bool,
    /// Languages enriched by their default language server in every repository.
    pub lsp_langs: Vec<String>,
    /// A language server above this much memory (MiB, with its children) is stopped; 0: no limit.
    pub lsp_mem_mb: u64,
}

#[derive(Serialize, Clone, Debug)]
pub struct Event {
    pub seq: u64,
    pub kind: String,
    pub repo: String,
    pub path: Option<String>,
    pub data: serde_json::Value,
}

pub struct Events {
    inner: Mutex<(u64, VecDeque<Event>)>,
    cv: Condvar,
}

impl Events {
    fn new() -> Self {
        Events { inner: Mutex::new((0, VecDeque::new())), cv: Condvar::new() }
    }
    pub fn push(&self, kind: &str, repo: &str, path: Option<&str>, data: serde_json::Value) {
        let mut g = self.inner.lock().unwrap();
        g.0 += 1;
        let seq = g.0;
        g.1.push_back(Event { seq, kind: kind.into(), repo: repo.into(), path: path.map(String::from), data });
        while g.1.len() > 1000 {
            g.1.pop_front();
        }
        self.cv.notify_all();
    }
    /// Events after `since`, waiting up to `wait` for the first one. Returns
    /// the cursor to pass next time.
    pub fn since(&self, since: u64, wait: Duration) -> (Vec<Event>, u64) {
        let mut g = self.inner.lock().unwrap();
        if g.0 <= since && !wait.is_zero() {
            g = self.cv.wait_timeout_while(g, wait, |g| g.0 <= since).unwrap().0;
        }
        // A client that fell behind the ring (or started fresh) just gets the head.
        let evs: Vec<Event> = g.1.iter().filter(|e| e.seq > since).cloned().collect();
        (evs, g.0)
    }
}

pub struct Repo {
    pub cfg: RepoCfg,
    pub db_path: PathBuf,
    pub files: AtomicI64,
    pub pending: AtomicI64,
    pub defs: AtomicI64,
    pub refs: AtomicI64,
    state: Mutex<&'static str>,
    boosts: Mutex<VecDeque<Boost>>,
    chain: Mutex<Vec<(String, u32)>>,
    opened: Mutex<HashSet<String>>,
    need_scan: AtomicBool,
}

impl Repo {
    pub fn state(&self) -> &'static str {
        *self.state.lock().unwrap()
    }
    fn set_state(&self, s: &'static str) {
        *self.state.lock().unwrap() = s;
    }
    fn list_opts(&self, max: u64) -> ListOpts {
        ListOpts {
            submodules: self.cfg.submodules.clone(),
            all_submodules: self.cfg.all_submodules,
            excludes: self.cfg.excludes.clone(),
            max_file_bytes: max,
        }
    }
    pub fn ro(&self) -> Result<rusqlite::Connection> {
        db::open_ro(&self.db_path)
    }
}

pub struct Engine {
    repos: RwLock<BTreeMap<String, Arc<Repo>>>,
    pub events: Events,
    pub opts: EngineOpts,
    wake: (Mutex<bool>, Condvar),
    shutdown: AtomicBool,
    watcher: Mutex<Option<notify::RecommendedWatcher>>,
    watched: Mutex<HashSet<PathBuf>>,
    watch_budget: usize,
    pub lsp: crate::enrich::Pool,
}

fn sanitize(p: &Path) -> String {
    p.to_string_lossy().chars().map(|c| if c.is_alphanumeric() { c } else { '_' }).collect()
}

impl Engine {
    pub fn new(opts: EngineOpts) -> Result<Arc<Engine>> {
        let max_watches: usize = std::fs::read_to_string("/proc/sys/fs/inotify/max_user_watches")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(8192);
        let e = Arc::new(Engine {
            repos: RwLock::new(BTreeMap::new()),
            events: Events::new(),
            opts,
            wake: (Mutex::new(false), Condvar::new()),
            shutdown: AtomicBool::new(false),
            watcher: Mutex::new(None),
            watched: Mutex::new(HashSet::new()),
            // Leave most of the system's budget to other programs.
            watch_budget: max_watches / 4,
            lsp: Default::default(),
        });
        if let Ok(s) = std::fs::read_to_string(&e.opts.config_path) {
            match serde_json::from_str::<Vec<RepoCfg>>(&s) {
                Ok(cfgs) => {
                    for c in cfgs {
                        if let Err(err) = e.add_repo(c.clone(), false) {
                            eprintln!("tfx: skipping {} ({}): {err}", c.id, c.root.display());
                        }
                    }
                }
                Err(err) => eprintln!("tfx: {}: {err}", e.opts.config_path.display()),
            }
        }
        Ok(e)
    }

    pub fn repos(&self) -> Vec<Arc<Repo>> {
        self.repos.read().unwrap().values().cloned().collect()
    }

    pub fn repo(&self, id: &str) -> Result<Arc<Repo>> {
        self.repos.read().unwrap().get(id).cloned().ok_or_else(|| anyhow!("unknown repository {id:?}"))
    }

    fn persist(&self) {
        let cfgs: Vec<RepoCfg> = self.repos().iter().map(|r| r.cfg.clone()).collect();
        if let Some(d) = self.opts.config_path.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(&self.opts.config_path, serde_json::to_string_pretty(&cfgs).unwrap_or_default());
    }

    fn add_repo(&self, mut cfg: RepoCfg, persist: bool) -> Result<Arc<Repo>> {
        cfg.root = std::fs::canonicalize(&cfg.root).map_err(|e| anyhow!("{}: {e}", cfg.root.display()))?;
        if cfg.id.is_empty() {
            cfg.id = cfg.root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "repo".into());
        }
        let db_path = self.opts.cache_dir.join(format!("{}.db", sanitize(&cfg.root)));
        if db_path.exists() {
            // Bring a database written by an older version up to date first,
            // so queries never meet missing columns.
            let _ = db::open_rw(&db_path);
        }
        let (files, pending, defs, refs) = if db_path.exists() {
            db::open_ro(&db_path).map(|c| db::count_all(&c)).unwrap_or((0, 0, 0, 0))
        } else {
            (0, 0, 0, 0)
        };
        let repo = Arc::new(Repo {
            cfg,
            db_path,
            files: AtomicI64::new(files),
            pending: AtomicI64::new(pending),
            defs: AtomicI64::new(defs),
            refs: AtomicI64::new(refs),
            state: Mutex::new("queued"),
            boosts: Mutex::new(VecDeque::new()),
            chain: Mutex::new(Vec::new()),
            opened: Mutex::new(HashSet::new()),
            need_scan: AtomicBool::new(true),
        });
        let mut map = self.repos.write().unwrap();
        let mut id = repo.cfg.id.clone();
        if map.contains_key(&id) {
            // A second checkout with the same directory name.
            id = format!("{}-{}", id, map.len() + 1);
        }
        let repo = if id != repo.cfg.id {
            let mut c = repo.cfg.clone();
            c.id = id.clone();
            Arc::new(Repo {
                cfg: c,
                db_path: repo.db_path.clone(),
                files: AtomicI64::new(files),
                pending: AtomicI64::new(pending),
                defs: AtomicI64::new(defs),
                refs: AtomicI64::new(refs),
                state: Mutex::new("queued"),
                boosts: Mutex::new(VecDeque::new()),
                chain: Mutex::new(Vec::new()),
                opened: Mutex::new(HashSet::new()),
                need_scan: AtomicBool::new(true),
            })
        } else {
            repo
        };
        map.insert(id, repo.clone());
        drop(map);
        if persist {
            self.persist();
        }
        self.wake();
        Ok(repo)
    }

    pub fn track(&self, cfg: RepoCfg) -> Result<Arc<Repo>> {
        let root = std::fs::canonicalize(&cfg.root).map_err(|e| anyhow!("{}: {e}", cfg.root.display()))?;
        // Tracking the same root again just updates its settings.
        if let Some(existing) = self.repos().into_iter().find(|r| r.cfg.root == root) {
            self.repos.write().unwrap().remove(&existing.cfg.id);
            let mut c = cfg;
            c.id = existing.cfg.id.clone();
            return self.add_repo(c, true);
        }
        self.add_repo(cfg, true)
    }

    /// Repositories that take part in searches: the SDK sources do not.
    pub fn repos_visible(&self) -> Vec<Arc<Repo>> {
        self.repos().into_iter().filter(|r| r.cfg.sdk.is_none()).collect()
    }

    /// The repository that holds the SDK sources of a language, if one is tracked.
    pub fn sdk_repo(&self, lang: &str) -> Option<Arc<Repo>> {
        self.repos().into_iter().find(|r| r.cfg.sdk.as_deref() == Some(lang))
    }

    pub fn untrack(&self, id: &str) -> Result<()> {
        let r = self.repos.write().unwrap().remove(id).ok_or_else(|| anyhow!("unknown repository {id:?}"))?;
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", r.db_path.display(), ext));
        }
        self.persist();
        self.events.push("untracked", id, None, serde_json::Value::Null);
        Ok(())
    }

    /// Maps an absolute path to (repo id, repo-relative path), preferring the
    /// deepest matching root.
    pub fn locate(&self, abs: &str) -> Option<(String, String)> {
        let mut best: Option<(usize, String, String)> = None;
        for r in self.repos() {
            let root = r.cfg.root.to_string_lossy().to_string();
            if let Some(rest) = abs.strip_prefix(&format!("{root}/")) {
                if best.as_ref().map_or(true, |b| root.len() > b.0) {
                    best = Some((root.len(), r.cfg.id.clone(), rest.to_string()));
                }
            }
        }
        best.map(|b| (b.1, b.2))
    }

    pub fn wake(&self) {
        *self.wake.0.lock().unwrap() = true;
        self.wake.1.notify_all();
    }

    pub fn stop(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.wake();
    }

    /// Index this file, then its directory, then what it imports, ahead of the rest.
    pub fn open(&self, repo: &str, path: &str) -> Result<()> {
        let r = self.repo(repo)?;
        {
            let mut b = r.boosts.lock().unwrap();
            b.push_back(Boost::Prefix(path.to_string()));
            if let Some((dir, _)) = path.rsplit_once('/') {
                b.push_back(Boost::Prefix(format!("{dir}/")));
            }
        }
        r.chain.lock().unwrap().push((path.to_string(), 0));
        r.opened.lock().unwrap().insert(path.to_string());
        self.wake();
        Ok(())
    }

    // ---- scheduler ---------------------------------------------------------

    pub fn start(self: &Arc<Self>) {
        // A language server nobody has used for a while is stopped.
        let e = self.clone();
        std::thread::Builder::new()
            .name("lsp-reaper".into())
            .spawn(move || {
                while !e.shutdown.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_secs(10));
                    e.lsp.reap(Duration::from_secs(120));
                }
                e.lsp.stop();
            })
            .unwrap();
        let e = self.clone();
        std::thread::Builder::new().name("scheduler".into()).spawn(move || e.scheduler()).unwrap();
        if self.opts.watch {
            self.start_watcher();
        }
    }

    fn scheduler(self: Arc<Self>) {
        let mut last_rescan = Instant::now();
        loop {
            if self.shutdown.load(Ordering::SeqCst) {
                return;
            }
            let mut repos = self.repos();
            // Repositories with a boost go first.
            repos.sort_by_key(|r| r.boosts.lock().unwrap().is_empty());
            let mut did = false;
            for r in repos {
                if self.shutdown.load(Ordering::SeqCst) {
                    return;
                }
                if r.need_scan.swap(false, Ordering::SeqCst) {
                    self.scan(&r);
                    did = true;
                }
                self.expand_chain(&r);
                if r.pending.load(Ordering::SeqCst) > 0 {
                    self.run(&r);
                    did = true;
                } else {
                    // Nothing to index, so nothing for a boost to reorder.
                    r.boosts.lock().unwrap().clear();
                    if r.state() != "ready" {
                        r.set_state("ready");
                    }
                }
            }
            if did {
                continue;
            }
            // Idle: sleep until woken, and rescan everything now and then.
            let (lock, cv) = &self.wake;
            let mut flag = lock.lock().unwrap();
            if !*flag {
                flag = cv.wait_timeout(flag, Duration::from_secs(5)).unwrap().0;
            }
            *flag = false;
            drop(flag);
            if last_rescan.elapsed() >= self.opts.rescan_every {
                last_rescan = Instant::now();
                for r in self.repos() {
                    r.need_scan.store(true, Ordering::SeqCst);
                }
            }
        }
    }

    fn scan(&self, r: &Arc<Repo>) {
        r.set_state("scanning");
        self.events.push("scanning", &r.cfg.id, None, serde_json::Value::Null);
        match pipeline::scan(&r.cfg.root, &r.db_path, &r.list_opts(self.opts.max_file_bytes)) {
            Ok((res, listed)) => {
                r.files.store(listed as i64, Ordering::SeqCst);
                r.pending.store(res.pending, Ordering::SeqCst);
                if let Ok(c) = r.ro() {
                    let (_, _, d, rf) = db::count_all(&c);
                    r.defs.store(d, Ordering::SeqCst);
                    r.refs.store(rf, Ordering::SeqCst);
                    self.update_watches(r, &c);
                }
                self.events.push(
                    "scanned",
                    &r.cfg.id,
                    None,
                    serde_json::json!({"files": listed, "added": res.added, "changed": res.changed, "removed": res.removed, "pending": res.pending}),
                );
            }
            Err(e) => {
                eprintln!("tfx: scan {}: {e:#}", r.cfg.id);
                self.events.push("error", &r.cfg.id, None, serde_json::json!({"message": e.to_string()}));
            }
        }
    }

    fn run(&self, r: &Arc<Repo>) {
        r.set_state("indexing");
        let ctl = RepoCtl { engine: self, repo: r };
        let opts = RunOpts {
            workers: self.opts.workers,
            max_file_bytes: self.opts.max_file_bytes,
            budget_bytes: self.opts.budget_bytes,
            quiet: true,
        };
        match pipeline::run_pending(&r.cfg.root, &r.db_path, &opts, &ctl) {
            Ok(st) => {
                // A run that did nothing (told to yield, or a rescan is due)
                // must not turn the scheduler into a busy loop.
                if st.indexed == 0 {
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
            Err(e) => {
                eprintln!("tfx: index {}: {e:#}", r.cfg.id);
                self.events.push("error", &r.cfg.id, None, serde_json::json!({"message": e.to_string()}));
                // Do not spin on a failing repository.
                std::thread::sleep(Duration::from_secs(2));
            }
        }
        if let Ok(c) = r.ro() {
            let (files, pending, _, _) = db::count_all(&c);
            r.files.store(files, Ordering::SeqCst);
            r.pending.store(pending, Ordering::SeqCst);
        }
        if r.pending.load(Ordering::SeqCst) == 0 {
            r.set_state("ready");
            self.events.push("ready", &r.cfg.id, None, serde_json::Value::Null);
        }
    }

    /// Once an opened file is indexed, pull what it imports to the front.
    fn expand_chain(&self, r: &Arc<Repo>) {
        let items: Vec<(String, u32)> = std::mem::take(&mut *r.chain.lock().unwrap());
        if items.is_empty() {
            return;
        }
        let Ok(c) = r.ro() else { return };
        let mut keep = Vec::new();
        for (path, tries) in items {
            match db::file_state(&c, &path) {
                Some(s) if s == db::STATE_PENDING => {
                    if tries < 600 {
                        keep.push((path, tries + 1));
                    }
                }
                Some(_) => {
                    let mut b = r.boosts.lock().unwrap();
                    for bo in import_boosts(&path, &db::file_imports(&c, &path)) {
                        b.push_back(bo);
                    }
                }
                None => {}
            }
        }
        r.chain.lock().unwrap().extend(keep);
    }

    // ---- watching ----------------------------------------------------------

    fn start_watcher(self: &Arc<Self>) {
        let (tx, rx) = crossbeam_channel::unbounded::<PathBuf>();
        let w = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res {
                use notify::EventKind::*;
                if matches!(ev.kind, Create(_) | Modify(_) | Remove(_)) {
                    for p in ev.paths {
                        let _ = tx.send(p);
                    }
                }
            }
        });
        match w {
            Ok(w) => *self.watcher.lock().unwrap() = Some(w),
            Err(e) => {
                eprintln!("tfx: file watching disabled: {e}");
                return;
            }
        }
        let e = self.clone();
        std::thread::Builder::new()
            .name("watcher".into())
            .spawn(move || {
                let mut batch: HashSet<PathBuf> = HashSet::new();
                loop {
                    if e.shutdown.load(Ordering::SeqCst) {
                        return;
                    }
                    match rx.recv_timeout(Duration::from_millis(400)) {
                        Ok(p) => {
                            batch.insert(p);
                            if batch.len() < 5000 {
                                continue;
                            }
                        }
                        Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                        Err(_) => return,
                    }
                    if !batch.is_empty() {
                        e.apply_changes(std::mem::take(&mut batch));
                    }
                }
            })
            .unwrap();
    }

    fn update_watches(&self, r: &Arc<Repo>, c: &rusqlite::Connection) {
        use notify::Watcher;
        if !self.opts.watch {
            return;
        }
        let mut guard = self.watcher.lock().unwrap();
        let Some(w) = guard.as_mut() else { return };
        let mut watched = self.watched.lock().unwrap();
        let Ok(mut st) = c.prepare("SELECT path FROM files") else { return };
        let mut dirs: HashSet<String> = HashSet::new();
        for p in st.query_map([], |row| row.get::<_, String>(0)).into_iter().flatten().flatten() {
            dirs.insert(p.rsplit_once('/').map_or(String::new(), |x| x.0.to_string()));
        }
        let mut skipped = 0;
        for d in dirs {
            let abs = if d.is_empty() { r.cfg.root.clone() } else { r.cfg.root.join(&d) };
            if watched.contains(&abs) {
                continue;
            }
            if watched.len() >= self.watch_budget {
                skipped += 1;
                continue;
            }
            if w.watch(&abs, notify::RecursiveMode::NonRecursive).is_ok() {
                watched.insert(abs);
            }
        }
        if skipped > 0 {
            eprintln!("tfx: {}: {skipped} directories not watched (inotify budget); relying on periodic rescan", r.cfg.id);
        }
    }

    fn apply_changes(&self, paths: HashSet<PathBuf>) {
        let repos = self.repos();
        let mut touched: HashMap<String, usize> = HashMap::new();
        for p in paths {
            let Some(r) = repos.iter().filter(|r| p.starts_with(&r.cfg.root)).max_by_key(|r| r.cfg.root.as_os_str().len()) else {
                continue;
            };
            let Ok(rel) = p.strip_prefix(&r.cfg.root) else { continue };
            let rel = rel.to_string_lossy().replace('\\', "/");
            if rel.starts_with(".git/") || rel.contains("/.git/") {
                continue;
            }
            if rel.ends_with(".gitignore") || rel.ends_with(".gitmodules") {
                r.need_scan.store(true, Ordering::SeqCst);
                continue;
            }
            let Ok(conn) = db::open_rw(&r.db_path) else { continue };
            match std::fs::symlink_metadata(&p) {
                Ok(md) if md.is_file() => {
                    if Lang::from_path(&rel).is_none() {
                        continue;
                    }
                    let mtime = md
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    match db::file_stat(&conn, &rel) {
                        Some((_, size, mt)) if size == md.len() as i64 && mt == mtime => continue,
                        Some(_) => {
                            let _ = db::mark_pending(&conn, &rel, md.len() as i64, mtime);
                            r.pending.fetch_add(1, Ordering::SeqCst);
                        }
                        // Unknown: it may be new (or ignored); a rescan decides.
                        None => r.need_scan.store(true, Ordering::SeqCst),
                    }
                    self.events.push("changed", &r.cfg.id, Some(&rel), serde_json::Value::Null);
                    *touched.entry(r.cfg.id.clone()).or_default() += 1;
                }
                Ok(md) if md.is_dir() => r.need_scan.store(true, Ordering::SeqCst),
                Ok(_) => {}
                Err(_) => {
                    if db::remove_file(&conn, &rel).unwrap_or(false) {
                        self.events.push("removed", &r.cfg.id, Some(&rel), serde_json::Value::Null);
                        *touched.entry(r.cfg.id.clone()).or_default() += 1;
                    }
                }
            }
        }
        if !touched.is_empty() || repos.iter().any(|r| r.need_scan.load(Ordering::SeqCst)) {
            self.wake();
        }
    }
}

struct RepoCtl<'a> {
    engine: &'a Engine,
    repo: &'a Arc<Repo>,
}

impl Control for RepoCtl<'_> {
    fn next_boost(&self) -> Option<Boost> {
        self.repo.boosts.lock().unwrap().pop_front()
    }
    fn should_stop(&self) -> bool {
        if self.engine.shutdown.load(Ordering::SeqCst) || self.repo.need_scan.load(Ordering::SeqCst) {
            return true;
        }
        // Yield to a repository the user just opened something in.
        self.repo.boosts.lock().unwrap().is_empty()
            && self.engine.repos().iter().any(|r| {
                !Arc::ptr_eq(r, self.repo) && r.pending.load(Ordering::SeqCst) > 0 && !r.boosts.lock().unwrap().is_empty()
            })
    }
    fn on_progress(&self, done: u64, total: u64, d_defs: i64, d_refs: i64) {
        self.repo.defs.fetch_add(d_defs, Ordering::SeqCst);
        self.repo.refs.fetch_add(d_refs, Ordering::SeqCst);
        let pending = (total as i64 - done as i64).max(0);
        self.repo.pending.store(pending, Ordering::SeqCst);
        self.engine.events.push(
            "progress",
            &self.repo.cfg.id,
            None,
            serde_json::json!({"pending": pending, "defs": self.repo.defs.load(Ordering::SeqCst), "refs": self.repo.refs.load(Ordering::SeqCst)}),
        );
    }
    fn on_indexed(&self, path: &str) {
        if self.repo.opened.lock().unwrap().contains(path) {
            self.engine.events.push("indexed", &self.repo.cfg.id, Some(path), serde_json::Value::Null);
        }
    }
}

/// Which files to index next, given the imports of a file the user opened.
fn import_boosts(file: &str, imports: &[(Option<String>, String)]) -> Vec<Boost> {
    let dir = file.rsplit_once('/').map_or("", |x| x.0);
    let mut out = Vec::new();
    for (_, path) in imports {
        if file.ends_with(".odin") {
            let norm = path.rsplit_once(':').map_or(path.as_str(), |x| x.1);
            if matches!(path.split(':').next(), Some("core" | "base" | "vendor" | "system")) && path.contains(':') {
                continue;
            }
            if norm.starts_with('.') {
                out.push(Boost::Prefix(format!("{}/", join_rel(dir, norm))));
            } else {
                out.push(Boost::Dir(norm.to_string()));
            }
        } else if file.ends_with(".c") || file.ends_with(".h") {
            out.push(Boost::Suffix(path.clone()));
        }
    }
    out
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

#[allow(dead_code)]
pub fn list_for_cli(root: &Path, opts: &ListOpts) -> Result<usize> {
    Ok(files::list(root, opts)?.len())
}

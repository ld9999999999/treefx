//! The indexing pipeline: a bounded pool of parsing workers feeding one
//! database writer. Memory is capped by a byte budget on files in flight, so
//! it depends on the settings, not on how large the repository is.
//!
//! Work comes from the `files` table (rows with state = pending), so a run can
//! be interrupted and resumed, and files can be boosted ahead of the rest.

use crate::db::{self, Pending, STATE_OK, STATE_SKIPPED};
use crate::extract::{Extractor, Facts};
use crate::files::{self, ListOpts};
use crate::lang::Lang;
use anyhow::Result;
use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

pub struct RunOpts {
    pub workers: usize,
    pub max_file_bytes: u64,
    pub budget_bytes: usize,
    pub quiet: bool,
}

/// Something to index before the rest.
#[derive(Debug, Clone)]
pub enum Boost {
    /// A file path, or a directory written with a trailing slash.
    Prefix(String),
    /// A file whose path ends with this (an `#include` target).
    Suffix(String),
    /// Every file in a directory whose path ends with this (an Odin import).
    Dir(String),
}

/// Hooks for a long-running host (the server). The CLI uses `NoControl`.
pub trait Control: Sync {
    fn next_boost(&self) -> Option<Boost> {
        None
    }
    fn should_stop(&self) -> bool {
        false
    }
    fn on_progress(&self, _done: u64, _total: u64, _d_defs: i64, _d_refs: i64) {}
    fn on_indexed(&self, _path: &str) {}
}

pub struct NoControl;
impl Control for NoControl {}

#[derive(Default, Debug)]
pub struct RunStats {
    pub indexed: u64,
    pub skipped: u64,
    pub errors: u64,
    pub defs: u64,
    pub refs: u64,
    pub secs: f64,
}

struct Budget {
    used: Mutex<usize>,
    cv: Condvar,
    cap: usize,
}

impl Budget {
    fn acquire(&self, n: usize) {
        let mut u = self.used.lock().unwrap();
        // A single file larger than the cap must still be able to run alone.
        while *u > 0 && *u + n > self.cap {
            u = self.cv.wait(u).unwrap();
        }
        *u += n;
    }
    fn release(&self, n: usize) {
        let mut u = self.used.lock().unwrap();
        *u = u.saturating_sub(n);
        self.cv.notify_all();
    }
}

struct Msg {
    item: Pending,
    facts: Option<Facts>,
    permit: usize,
}

fn looks_minified(src: &[u8]) -> bool {
    if src.len() < 20_000 {
        return false;
    }
    let lines = src.iter().filter(|&&b| b == b'\n').count() + 1;
    src.len() / lines > 300
}

pub fn rss_kb() -> (u64, u64) {
    let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let get = |k: &str| {
        s.lines()
            .find(|l| l.starts_with(k))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    };
    (get("VmRSS:"), get("VmHWM:"))
}

/// Lists the repository and reconciles the database with it.
pub fn scan(root: &Path, db_path: &Path, list: &ListOpts) -> Result<(db::ScanResult, usize)> {
    let files = files::list(root, list)?;
    let conn = db::open_rw(db_path)?;
    let r = db::scan(&conn, &files)?;
    db::set_meta(&conn, "root", &root.to_string_lossy())?;
    Ok((r, files.len()))
}

/// Hands out pending files: boosted ones first, then in id order. `seen`
/// holds every id handed out in this pass, so a file is never run twice even
/// though the writer's commit lags behind.
struct Feeder {
    conn: rusqlite::Connection,
    cursor: i64,
    queue: VecDeque<Pending>,
}

const PAGE: usize = 1000;

impl Feeder {
    fn next(&mut self, ctl: &dyn Control, seen: &Mutex<HashSet<i64>>) -> Option<Pending> {
        // Boosts first. Earlier boosts rank ahead of later ones, so collect all
        // of them and push to the front in reverse.
        let mut batches: Vec<Vec<Pending>> = Vec::new();
        while let Some(b) = ctl.next_boost() {
            let rows = match &b {
                Boost::Prefix(p) => db::pending_under(&self.conn, p, 400),
                Boost::Suffix(s) => db::pending_suffix(&self.conn, s, 50),
                Boost::Dir(d) => db::pending_dir(&self.conn, d, 400),
            };
            if let Ok(rows) = rows {
                batches.push(rows);
            }
        }
        if !batches.is_empty() {
            let inf = seen.lock().unwrap();
            for batch in batches.into_iter().rev() {
                for r in batch.into_iter().rev() {
                    if !inf.contains(&r.id) {
                        self.queue.push_front(r);
                    }
                }
            }
        }
        loop {
            while let Some(p) = self.queue.pop_front() {
                let mut inf = seen.lock().unwrap();
                if inf.insert(p.id) {
                    return Some(p);
                }
            }
            match db::pending_page(&self.conn, self.cursor, PAGE) {
                Ok(page) if !page.is_empty() => {
                    self.cursor = page.last().unwrap().id;
                    self.queue.extend(page);
                }
                _ => return None,
            }
        }
    }
}

/// Indexes every pending file of a repository, or until `ctl` says stop.
pub fn run_pending(root: &Path, db_path: &Path, opts: &RunOpts, ctl: &dyn Control) -> Result<RunStats> {
    let t0 = Instant::now();
    let mut all = RunStats::default();
    // Files edited during a pass become pending again; take another pass.
    for _ in 0..4 {
        let st = run_pass(root, db_path, opts, ctl)?;
        let done = st.indexed == 0;
        all.indexed += st.indexed;
        all.skipped += st.skipped;
        all.errors += st.errors;
        all.defs += st.defs;
        all.refs += st.refs;
        if done || ctl.should_stop() {
            break;
        }
    }
    all.secs = t0.elapsed().as_secs_f64();
    Ok(all)
}

fn run_pass(root: &Path, db_path: &Path, opts: &RunOpts, ctl: &dyn Control) -> Result<RunStats> {
    let t0 = Instant::now();
    let mut st = RunStats::default();
    let conn = db::open_rw(db_path)?;
    let total = db::count_pending(&conn)? as u64;
    if total == 0 {
        return Ok(st);
    }
    let feeder = Mutex::new(Feeder { conn: db::open_ro(db_path)?, cursor: 0, queue: VecDeque::new() });
    let inflight = Mutex::new(HashSet::<i64>::new());
    let budget = Budget { used: Mutex::new(0), cv: Condvar::new(), cap: opts.budget_bytes };
    let (tx, rx) = crossbeam_channel::bounded::<Msg>(64);
    let errors = AtomicU64::new(0);
    let skipped = AtomicU64::new(0);

    std::thread::scope(|scope| -> Result<()> {
        for _ in 0..opts.workers.max(1) {
            let tx = tx.clone();
            let (feeder, inflight, budget, errors, skipped) = (&feeder, &inflight, &budget, &errors, &skipped);
            scope.spawn(move || {
                let mut ex = Extractor::new();
                loop {
                    if ctl.should_stop() {
                        break;
                    }
                    let Some(item) = feeder.lock().unwrap().next(ctl, inflight) else { break };
                    let permit = item.size as usize + 64 * 1024;
                    budget.acquire(permit);
                    let lang = Lang::from_name(&item.lang);
                    let src = std::fs::read(root.join(&item.path));
                    let facts = match (&src, lang) {
                        (Ok(src), Some(lang)) => {
                            if looks_minified(src) || src.len() as u64 > opts.max_file_bytes {
                                skipped.fetch_add(1, Ordering::Relaxed);
                                None
                            } else {
                                ex.extract(lang, src)
                            }
                        }
                        _ => {
                            errors.fetch_add(1, Ordering::Relaxed);
                            None
                        }
                    };
                    drop(src);
                    let extra = facts.as_ref().map_or(0, |f| f.approx_bytes());
                    // Source is gone; keep only what the writer still holds.
                    budget.release(permit);
                    budget.acquire(extra);
                    if tx.send(Msg { item, facts, permit: extra }).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);

        let mut w = db::Writer::new(&conn)?;
        w.begin()?;
        let (mut n, mut last_commit, mut last_log) = (0u64, Instant::now(), Instant::now());
        for m in rx.iter() {
            let (state, f) = match &m.facts {
                Some(f) => (STATE_OK, f),
                None => (STATE_SKIPPED, &Facts::default()),
            };
            w.write_file(&m.item.path, &m.item.lang, m.item.size as u64, m.item.mtime, state, f)?;
            budget.release(m.permit);
            ctl.on_indexed(&m.item.path);
            n += 1;
            if n % 500 == 0 || last_commit.elapsed() > Duration::from_millis(1500) {
                w.commit()?;
                w.begin()?;
                last_commit = Instant::now();
            }
            if last_log.elapsed() > Duration::from_millis(700) {
                last_log = Instant::now();
                let (dd, dr) = w.take_deltas();
                ctl.on_progress(n, total, dd, dr);
                if !opts.quiet {
                    let (rss, hwm) = rss_kb();
                    eprintln!(
                        "  {n}/{total} files  {:.0}/s  rss {} MB (peak {} MB)",
                        n as f64 / t0.elapsed().as_secs_f64(),
                        rss / 1024,
                        hwm / 1024
                    );
                }
            }
        }
        w.commit()?;
        let (dd, dr) = w.take_deltas();
        if n > 0 {
            ctl.on_progress(n, total, dd, dr);
        }
        st.indexed = w.files;
        st.defs = w.defs;
        st.refs = w.refs;
        Ok(())
    })?;
    st.errors = errors.load(Ordering::Relaxed);
    st.skipped = skipped.load(Ordering::Relaxed);
    st.secs = t0.elapsed().as_secs_f64();
    Ok(st)
}

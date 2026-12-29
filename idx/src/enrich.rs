//! Language-server enrichment: for the references of one file that the heuristics
//! could not settle (ambiguous, or bound to nothing although the name is defined), ask a language server where each name is defined and keep the
//! answer in the `lsp` table, where `bind` finds it.
//!
//! Language servers are heavy (a C# server loads the whole solution), so this is
//! opt-in per language and bounded:
//! * one server runs at a time, and it is stopped after it has been idle for a while;
//! * a server whose memory (with its children) passes the cap is killed;
//! * only unsettled references of files someone looked at are asked about.

use crate::engine::{Engine, Repo};
use crate::lsp::{self, Answer};
use crate::query::{self, Scope};
use anyhow::{Result, anyhow, bail};
use rusqlite::params;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Most references asked about per file and run.
const MAX_ASKS: usize = 300;
/// A file is not enriched again within this time unless forced.
const RECENT: Duration = Duration::from_secs(60);
/// Time a server may take to start (a C# server loads the solution).
const START_TIMEOUT: Duration = Duration::from_secs(90);
/// Time a started server may take to load the project before it is asked anything.
const LOAD_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Default)]
pub struct Pool {
    slot: Mutex<Option<Running>>,
    recent: Mutex<HashMap<(String, String), Instant>>,
}

struct Running {
    repo: String,
    lang: String,
    /// The folder the server was started in (its workspace).
    root: std::path::PathBuf,
    client: lsp::Client,
    used: Instant,
}

#[derive(Serialize, Default, Clone, Debug)]
pub struct Stats {
    /// References asked about.
    pub asked: usize,
    /// Answered with a definition in the repository.
    pub resolved: usize,
    /// Answered with a definition outside it (a library).
    pub external: usize,
    /// The server had no answer.
    pub unknown: usize,
    /// Unsettled references left out because of the per-file cap.
    pub skipped: usize,
    pub ms: u64,
    pub error: Option<String>,
}

/// The folder a language server should treat as its workspace for a file. Usually the
/// repository root; but when the root holds no project of that language (a Cargo.toml, a
/// solution or project file) and the file lives in a project further down, that folder:
/// rust-analyzer and csharp-ls find nothing when started above their project.
fn workspace_root(repo_root: &std::path::Path, lang: &str, rel: &str) -> std::path::PathBuf {
    let marks: &[&str] = match lang {
        "rust" => &["Cargo.toml"],
        "csharp" => &[".sln", ".slnx", ".csproj"],
        _ => return repo_root.to_path_buf(),
    };
    let has = |dir: &std::path::Path| {
        std::fs::read_dir(dir).map_or(false, |rd| {
            rd.flatten().any(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                marks.iter().any(|m| if m.starts_with('.') { n.ends_with(m) } else { n == *m })
            })
        })
    };
    if has(repo_root) {
        return repo_root.to_path_buf();
    }
    // Nearest folder above the file that has one; for Rust, a workspace manifest higher up wins.
    let mut dir = repo_root.join(rel);
    let mut found: Option<std::path::PathBuf> = None;
    while dir.pop() && dir.starts_with(repo_root) && dir != repo_root {
        if has(&dir) {
            if lang == "rust" {
                let ws = std::fs::read_to_string(dir.join("Cargo.toml")).map_or(false, |t| t.contains("[workspace]"));
                if ws || found.is_none() {
                    found = Some(dir.clone());
                }
                if ws {
                    break;
                }
            } else {
                found = Some(dir.clone());
                break;
            }
        }
    }
    found.unwrap_or_else(|| repo_root.to_path_buf())
}

/// The server command for a language in a repository, when enrichment is on for it.
pub fn command_for(eng: &Engine, r: &Repo, lang: &str) -> Option<Vec<String>> {
    if let Some(c) = r.cfg.lsp.get(lang) {
        return if c.is_empty() { lsp::default_command(lang) } else { Some(c.clone()) };
    }
    eng.opts.lsp_langs.iter().any(|l| l == lang).then(|| lsp::default_command(lang)).flatten()
}

impl Pool {
    /// Stop the server if nothing used it for `idle`.
    pub fn reap(&self, idle: Duration) {
        if let Ok(mut g) = self.slot.try_lock() {
            if g.as_ref().map_or(false, |s| s.used.elapsed() > idle) {
                *g = None;
            }
        }
    }

    pub fn stop(&self) {
        *self.slot.lock().unwrap() = None;
    }

    pub fn status(&self) -> Value {
        match self.slot.try_lock() {
            Ok(g) => match g.as_ref() {
                Some(s) => json!({"running": true, "repo": s.repo, "lang": s.lang, "command": s.client.cmd, "root": s.root,
                                  "rss_mb": s.client.rss_kb() / 1024, "idle_s": s.used.elapsed().as_secs()}),
                None => json!({"running": false}),
            },
            Err(_) => json!({"running": true, "busy": true}),
        }
    }

    fn recently(&self, repo: &str, path: &str) -> bool {
        let mut m = self.recent.lock().unwrap();
        m.retain(|_, t| t.elapsed() < RECENT);
        m.contains_key(&(repo.to_string(), path.to_string()))
    }
}

/// After a file is opened: enrich it in the background when its language is enabled.
pub fn after_open(eng: &Arc<Engine>, repo: &str, path: &str) {
    let Ok(r) = eng.repo(repo) else { return };
    let Some(lang) = crate::lang::Lang::from_path(path).map(|l| l.name()) else { return };
    if command_for(eng, &r, lang).is_none() || eng.lsp.recently(repo, path) {
        return;
    }
    let (eng, repo, path) = (eng.clone(), repo.to_string(), path.to_string());
    let _ = std::thread::Builder::new().name("lsp-enrich".into()).spawn(move || {
        // The file is indexed first (opening it moved it to the front of the queue).
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            let ready = eng.repo(&repo).ok().and_then(|r| r.ro().ok()).map_or(false, |c| {
                c.query_row("SELECT 1 FROM files WHERE path=?1 AND state=0", [&path], |_| Ok(())).is_ok()
            });
            if ready || Instant::now() > end {
                if !ready {
                    return;
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        // Another file is being enriched: this one is not worth waiting for.
        let _ = enrich(&eng, &repo, &path, false, false);
    });
}

/// The documentation the language server has for the name at (`line` 1-based, `col16` 0-based
/// in UTF-16 units, as a browser counts): signature and doc comment. `None`: it knows nothing.
pub fn hover(eng: &Engine, repo: &str, path: &str, line: u32, col16: u32) -> Result<Option<String>> {
    let r = eng.repo(repo)?;
    let lang = crate::lang::Lang::from_path(path).map(|l| l.name().to_string()).ok_or_else(|| anyhow!("{path} is not a source file"))?;
    let cmd = command_for(eng, &r, &lang)
        .ok_or_else(|| anyhow!("no language server is enabled for {lang} in {repo} (run `treefx lsp on {lang}`, or start tfx with --lsp {lang})"))?;
    let abs = r.cfg.root.join(path);
    let text = std::fs::read_to_string(&abs).map_err(|e| anyhow!("cannot read {path}: {e}"))?;
    let mut guard = eng.lsp.slot.lock().unwrap();
    let wroot = workspace_root(&r.cfg.root, &lang, path);
    let same = guard.as_mut().map_or(false, |s| s.repo == repo && s.lang == lang && s.root == wroot && s.client.cmd == cmd && s.client.alive());
    if !same {
        *guard = None;
        let client = lsp::Client::start(&cmd, &wroot, START_TIMEOUT, eng.opts.lsp_mem_mb * 1024)?;
        *guard = Some(Running { repo: repo.to_string(), lang: lang.clone(), root: wroot.clone(), client, used: Instant::now() });
    }
    let run = guard.as_mut().unwrap();
    run.client.did_open(&abs, &lang, &text)?;
    let ask = |c: &mut lsp::Client| c.hover(&abs, line.saturating_sub(1), col16, Duration::from_secs(20), Duration::from_secs(60));
    let mut res = ask(&mut run.client);
    // A server that has only just started may know nothing yet while it loads the project.
    if !same && matches!(res, Ok(None)) && run.client.wait_ready(LOAD_TIMEOUT).is_ok() {
        res = ask(&mut run.client);
    }
    let _ = run.client.did_close(&abs);
    run.used = Instant::now();
    if res.is_err() && !run.client.alive() {
        *guard = None;
    }
    res
}

/// Ask the language server about the ambiguous references of `path`.
/// `wait` waits for a busy server instead of giving up; `force` ignores the recency check.
pub fn enrich(eng: &Engine, repo: &str, path: &str, wait: bool, force: bool) -> Result<Stats> {
    let t0 = Instant::now();
    if !force && eng.lsp.recently(repo, path) {
        return Ok(Stats::default());
    }
    let r = eng.repo(repo)?;
    let c = r.ro()?;
    let (file_id, lang, size, mtime): (i64, String, i64, i64) = c
        .query_row("SELECT id, lang, size, mtime FROM files WHERE path=?1 AND state=0", [path], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?, x.get(3)?)))
        .map_err(|_| anyhow!("{path} is not indexed (yet)"))?;
    let cmd = command_for(eng, &r, &lang)
        .ok_or_else(|| anyhow!("no language server is enabled for {lang} in {repo} (run `treefx lsp on {lang}`, or start tfx with --lsp {lang})"))?;

    let refs = query::bound_refs(&c, path, None, &Scope::default())?;
    // References the heuristics could not settle: ambiguous ones first, then those that bound
    // to nothing although the repository defines that name (a missed edge or a library call).
    let mut todo: Vec<&query::BoundRef> = refs.iter().filter(|b| !b.lsp && (b.ambiguous || (b.targets.is_empty() && b.named))).collect();
    todo.sort_by_key(|b| !b.ambiguous);
    let mut stats = Stats::default();
    if todo.len() > MAX_ASKS {
        stats.skipped = todo.len() - MAX_ASKS;
        todo.truncate(MAX_ASKS);
    }
    if todo.is_empty() {
        eng.lsp.recent.lock().unwrap().insert((repo.to_string(), path.to_string()), Instant::now());
        return Ok(stats);
    }

    let abs = r.cfg.root.join(path);
    let text = std::fs::read_to_string(&abs).map_err(|e| anyhow!("cannot read {path}: {e}"))?;
    if text.len() as i64 != size {
        bail!("{path} changed since it was indexed; try again once it is re-indexed");
    }
    let lines: Vec<&str> = text.split('\n').collect();

    let mut guard = if wait {
        eng.lsp.slot.lock().unwrap()
    } else {
        match eng.lsp.slot.try_lock() {
            Ok(g) => g,
            Err(_) => bail!("the language server is busy with another file"),
        }
    };
    let wroot = workspace_root(&r.cfg.root, &lang, path);
    let same = guard.as_mut().map_or(false, |s| s.repo == repo && s.lang == lang && s.root == wroot && s.client.cmd == cmd && s.client.alive());
    let fresh = !same;
    if !same {
        *guard = None; // stops the old one before the new one starts
        let client = lsp::Client::start(&cmd, &wroot, START_TIMEOUT, eng.opts.lsp_mem_mb * 1024)?;
        *guard = Some(Running { repo: repo.to_string(), lang: lang.clone(), root: wroot.clone(), client, used: Instant::now() });
    }
    let run = guard.as_mut().unwrap();

    let mem_cap = eng.opts.lsp_mem_mb * 1024;
    let mut rows: Vec<(u32, u32, u8, Option<String>, u32)> = Vec::new();
    let mut failure: Option<String> = None;
    let mut killed = false;
    run.client.did_open(&abs, &lang, &text)?;
    // A server that has only just started may answer "nothing" while it loads the project
    // (rust-analyzer does). If the first question comes back empty, wait for it to finish.
    if fresh {
        if let Some(b) = todo.first() {
            let line_text = lines.get(b.line as usize - 1).copied().unwrap_or("");
            let ch = lsp::utf16_col(line_text, b.col as usize);
            let first = run.client.definition(&abs, b.line - 1, ch, Duration::from_secs(20), Duration::from_secs(60));
            if matches!(first, Ok(Answer::Unknown)) {
                if let Err(e) = run.client.wait_ready(LOAD_TIMEOUT) {
                    failure = Some(e.to_string());
                    killed = true;
                }
            }
        }
    }
    let deadline = Instant::now() + Duration::from_secs(150);
    let mut answered_once = false;
    for (i, b) in todo.iter().enumerate() {
        if killed {
            break;
        }
        if Instant::now() > deadline {
            failure = Some("stopped after 150 s".into());
            break;
        }
        if i % 20 == 0 && mem_cap > 0 && run.client.rss_kb() > mem_cap {
            failure = Some(format!("the language server passed the {} MB memory cap and was stopped", eng.opts.lsp_mem_mb));
            killed = true;
            break;
        }
        let line_text = lines.get(b.line as usize - 1).copied().unwrap_or("");
        let ch = lsp::utf16_col(line_text, b.col as usize);
        // The first answer may wait for the server to finish loading; later ones should be quick.
        let patience = if answered_once { Duration::from_secs(3) } else { Duration::from_secs(60) };
        stats.asked += 1;
        match run.client.definition(&abs, b.line - 1, ch, Duration::from_secs(20), patience) {
            Ok(a) => {
                answered_once = true;
                match a {
                    Answer::Repo { path: p, line } => {
                        stats.resolved += 1;
                        rows.push((b.line, b.col, 1, Some(p), line));
                    }
                    Answer::External => {
                        stats.external += 1;
                        rows.push((b.line, b.col, 2, None, 0));
                    }
                    Answer::Unknown => stats.unknown += 1,
                }
            }
            Err(e) => {
                failure = Some(e.to_string());
                killed = !run.client.alive() || e.to_string().contains("memory cap");
                break;
            }
        }
    }
    let _ = run.client.did_close(&abs);
    run.used = Instant::now();
    if killed {
        *guard = None;
    }
    drop(guard);

    if !rows.is_empty() {
        let mut w = crate::db::open_rw(&r.db_path)?;
        let tx = w.transaction()?;
        // The answers belong to the content they were asked about.
        let same: bool = tx
            .query_row("SELECT size=?2 AND mtime=?3 AND state=0 FROM files WHERE id=?1", params![file_id, size, mtime], |x| x.get(0))
            .unwrap_or(false);
        if same {
            for (line, col, state, p, tline) in &rows {
                tx.execute(
                    "INSERT OR REPLACE INTO lsp(file_id,line,col,state,tpath,tline) VALUES(?,?,?,?,?,?)",
                    params![file_id, line, col, state, p, tline],
                )?;
            }
            tx.commit()?;
        } else {
            failure = Some("the file changed while the language server was working; answers dropped".into());
            stats.resolved = 0;
            stats.external = 0;
        }
    }
    if failure.is_none() && stats.asked > 0 && stats.resolved + stats.external == 0 {
        failure = Some(format!(
            "the language server answered none of the {} references; it may not have a project loaded (it was started in {})",
            stats.asked, wroot.display()
        ));
    }
    stats.error = failure;
    stats.ms = t0.elapsed().as_millis() as u64;
    eng.lsp.recent.lock().unwrap().insert((repo.to_string(), path.to_string()), Instant::now());
    if stats.resolved + stats.external > 0 {
        eng.events.push("enriched", repo, Some(path), json!({"resolved": stats.resolved, "external": stats.external}));
    }
    Ok(stats)
}

#[cfg(test)]
mod root_tests {
    use super::workspace_root;
    use std::fs;

    #[test]
    fn server_starts_in_the_project_folder_when_the_repo_root_has_none() {
        let t = std::env::temp_dir().join(format!("tfx-wsroot-{}", std::process::id()));
        let _ = fs::remove_dir_all(&t);
        fs::create_dir_all(t.join("community/app/src/deep")).unwrap();
        fs::create_dir_all(t.join("other")).unwrap();
        fs::write(t.join("community/app/Cargo.toml"), "[package]\nname=\"app\"\n").unwrap();
        // A file inside the crate: its folder, not the repository root.
        assert_eq!(workspace_root(&t, "rust", "community/app/src/deep/a.rs"), t.join("community/app"));
        // No project above the file: the root, as before.
        assert_eq!(workspace_root(&t, "rust", "other/x.rs"), t);
        // A workspace manifest higher up wins over the member's.
        fs::write(t.join("community/Cargo.toml"), "[workspace]\nmembers=[\"app\"]\n").unwrap();
        assert_eq!(workspace_root(&t, "rust", "community/app/src/deep/a.rs"), t.join("community"));
        // The root holding a project keeps being the workspace.
        fs::write(t.join("Cargo.toml"), "[workspace]\n").unwrap();
        assert_eq!(workspace_root(&t, "rust", "community/app/src/deep/a.rs"), t);
        // C# looks for solution and project files; other languages use the root.
        fs::remove_file(t.join("Cargo.toml")).unwrap();
        fs::write(t.join("community/app/App.csproj"), "<Project/>").unwrap();
        assert_eq!(workspace_root(&t, "csharp", "community/app/src/deep/B.cs"), t.join("community/app"));
        assert_eq!(workspace_root(&t, "c", "community/app/src/deep/b.c"), t);
        let _ = fs::remove_dir_all(&t);
    }
}

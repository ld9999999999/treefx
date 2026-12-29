mod db;
mod engine;
mod enrich;
mod sdk;
mod extract;
mod files;
mod lang;
mod lsp;
mod pipeline;
mod plat;
mod query;
mod serve;
#[cfg(test)]
mod tests;

use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(name = "tfx", about = "Lightweight, memory-bounded code index")]
struct Cli {
    /// Repository the command applies to (default: current directory).
    #[arg(long, global = true)]
    repo: Option<PathBuf>,
    /// Index database (default: under ~/.cache/tfx, one per repository).
    #[arg(long, global = true)]
    db: Option<PathBuf>,
    #[arg(long, global = true)]
    json: bool,
    /// Include test code (test files and test functions) in results.
    #[arg(long, global = true)]
    tests: bool,
    /// Platform that generic Odin code is read as, e.g. `windows` or `linux/arm64` (default: this machine).
    #[arg(long, global = true)]
    os: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Index (or update) a repository.
    Index {
        /// Include this submodule (path relative to the repo root). Repeatable.
        #[arg(long = "submodule")]
        submodules: Vec<String>,
        #[arg(long)]
        all_submodules: bool,
        /// gitignore-style pattern to leave out. Repeatable.
        #[arg(long = "exclude")]
        excludes: Vec<String>,
        /// Index files under this path first. Repeatable.
        #[arg(long = "first")]
        first: Vec<String>,
        #[arg(long)]
        workers: Option<usize>,
        /// Skip files larger than this many KiB.
        #[arg(long, default_value_t = 2048)]
        max_file_kb: u64,
        /// Memory budget for files in flight, in MiB.
        #[arg(long, default_value_t = 256)]
        budget_mb: usize,
        #[arg(long)]
        quiet: bool,
    },
    /// Find definitions by name.
    Search {
        query: String,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long, default_value_t = 30)]
        limit: usize,
    },
    /// Who calls a function (or instantiates a type). TARGET: name or FILE:LINE.
    Callers { target: String, #[arg(long, default_value_t = 200)] limit: usize },
    /// What a function calls.
    Calls { target: String, #[arg(long, default_value_t = 200)] limit: usize },
    /// Every reference to a symbol.
    Usages { target: String, #[arg(long, default_value_t = 200)] limit: usize },
    /// Where a type is instantiated.
    Allocs { target: String, #[arg(long, default_value_t = 200)] limit: usize },
    /// Types implementing a trait / interface, or extending a base class.
    Impls { target: String, #[arg(long, default_value_t = 200)] limit: usize },
    /// Index statistics.
    Stats,
    /// Run the index server (HTTP API, background indexing, file watching).
    Serve {
        #[arg(long, default_value = "127.0.0.1:7421")]
        addr: String,
        /// Indexing worker threads (kept low so the machine stays usable).
        #[arg(long, default_value_t = 3)]
        workers: usize,
        #[arg(long, default_value_t = 256)]
        budget_mb: usize,
        #[arg(long, default_value_t = 2048)]
        max_file_kb: u64,
        /// Directory holding the databases and repos.json.
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Seconds between full rescans (also the fallback when watching is incomplete).
        #[arg(long, default_value_t = 120)]
        rescan_secs: u64,
        #[arg(long)]
        no_watch: bool,
        /// Repository to track at startup. Repeatable; also persisted.
        #[arg(long = "track")]
        track: Vec<PathBuf>,
        /// Languages (csharp, rust, c, odin) whose ambiguous references are resolved by their
        /// language server when a file is opened (also read from $TFX_LSP). Off by default: language
        /// servers are heavy.
        #[arg(long, value_delimiter = ',')]
        lsp: Vec<String>,
        /// Stop a language server that grows past this much memory (MiB, with its children).
        #[arg(long, default_value_t = 3072)]
        lsp_mem_mb: u64,
    },
    /// Debug: print the extracted facts of one file.
    Facts { file: PathBuf },
    /// Debug: print the syntax tree of one file.
    Dump { file: PathBuf },
}

fn default_cache() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("tfx")
}

fn db_path(cli: &Cli, root: &Path) -> PathBuf {
    if let Some(d) = &cli.db {
        return d.clone();
    }
    let cache = default_cache().parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let name: String = root.to_string_lossy().chars().map(|c| if c.is_alphanumeric() { c } else { '_' }).collect();
    cache.join("tfx").join(format!("{name}.db"))
}

fn main() -> Result<()> {
    // Behave like a normal Unix tool when piped into `head`.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let cli = Cli::parse();
    if let Cmd::Serve { addr, workers, budget_mb, max_file_kb, data_dir, rescan_secs, no_watch, track, lsp, lsp_mem_mb } = &cli.cmd {
        let lsp: Vec<String> = if lsp.is_empty() {
            std::env::var("TFX_LSP").unwrap_or_default().split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
        } else {
            lsp.clone()
        };
        for l in &lsp {
            if lsp::default_command(l).is_none() {
                return Err(anyhow!("--lsp: unknown language {l:?} (csharp, rust, c, odin)"));
            }
        }
        let listener = serve::bind(addr)?;
        let dir = data_dir.clone().unwrap_or_else(default_cache);
        let eng = engine::Engine::new(engine::EngineOpts {
            workers: *workers,
            budget_bytes: budget_mb * 1024 * 1024,
            max_file_bytes: max_file_kb * 1024,
            rescan_every: std::time::Duration::from_secs(*rescan_secs),
            config_path: dir.join("repos.json"),
            cache_dir: dir,
            watch: !*no_watch,
            lsp_langs: lsp,
            lsp_mem_mb: *lsp_mem_mb,
        })?;
        for t in track {
            eng.track(engine::RepoCfg { id: String::new(), root: t.clone(), submodules: vec![], all_submodules: false, excludes: vec![], lsp: Default::default(), sdk: None })?;
        }
        eng.start();
        return serve::serve_bound(listener, eng, addr, 8);
    }
    let mut scope = query::Scope::default();
    scope.tests = cli.tests;
    if let Some(o) = &cli.os {
        scope.target = plat::named(o).ok_or_else(|| anyhow!("unknown platform {o:?}"))?;
    }
    let root = std::fs::canonicalize(cli.repo.clone().unwrap_or_else(|| PathBuf::from(".")))?;
    let dbp = db_path(&cli, &root);
    match &cli.cmd {
        Cmd::Index { submodules, all_submodules, excludes, first, workers, max_file_kb, budget_mb, quiet } => {
            let list = files::ListOpts {
                submodules: submodules.iter().map(|s| s.trim_matches('/').to_string()).collect(),
                all_submodules: *all_submodules,
                excludes: excludes.clone(),
                max_file_bytes: max_file_kb * 1024,
            };
            let workers = workers.unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get().min(8)));
            let opts = pipeline::RunOpts {
                workers,
                max_file_bytes: max_file_kb * 1024,
                budget_bytes: budget_mb * 1024 * 1024,
                quiet: *quiet,
            };
            let t0 = std::time::Instant::now();
            let (sc, listed) = pipeline::scan(&root, &dbp, &list)?;
            let first_boost = first.clone();
            struct Boosts(std::sync::Mutex<Vec<String>>);
            impl pipeline::Control for Boosts {
                fn next_boost(&self) -> Option<pipeline::Boost> {
                    self.0.lock().unwrap().pop().map(pipeline::Boost::Prefix)
                }
            }
            let ctl = Boosts(std::sync::Mutex::new(first_boost.into_iter().rev().collect()));
            let st = pipeline::run_pending(&root, &dbp, &opts, &ctl)?;
            let (_, hwm) = pipeline::rss_kb();
            let dbsize = std::fs::metadata(&dbp).map(|m| m.len()).unwrap_or(0);
            eprintln!(
                "indexed {} of {} files ({} unchanged, {} removed, {} skipped, {} errors) in {:.1}s | {} defs, {} refs | db {} MB | peak rss {} MB",
                st.indexed, listed, listed - sc.added - sc.changed, sc.removed, st.skipped, st.errors, t0.elapsed().as_secs_f64(),
                st.defs, st.refs, dbsize / 1_048_576, hwm / 1024
            );
        }
        Cmd::Serve { .. } => unreachable!(),
        Cmd::Stats => {
            let c = db::open_ro(&dbp)?;
            let s = query::stats(&c)?;
            println!("files {} (skipped {}), defs {}, refs {}, distinct names {}", s.files, s.skipped, s.defs, s.refs, s.names);
            for (l, n) in s.by_lang {
                println!("  {l}: {n}");
            }
            println!("db {} MB at {}", std::fs::metadata(&dbp)?.len() / 1_048_576, dbp.display());
        }
        Cmd::Search { query: q, kind, limit } => {
            let c = db::open_ro(&dbp)?;
            let k = match kind {
                Some(k) => Some(extract::def_kind_from_name(k).ok_or_else(|| anyhow!("unknown kind {k}"))?),
                None => None,
            };
            let rows = query::search(&c, q, k, *limit, &scope)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                for r in rows {
                    println!("{}:{}: {} {}", r.path, r.line, r.kind, qual(&r.container, &r.name));
                }
            }
        }
        Cmd::Callers { target, limit } | Cmd::Usages { target, limit } | Cmd::Allocs { target, limit } => {
            let c = db::open_ro(&dbp)?;
            let ts = query::resolve_targets(&c, target, &scope)?;
            let t = ts[0].clone();
            let is_type = t.kind_n == extract::D_TYPE;
            let kinds: Vec<u8> = match &cli.cmd {
                Cmd::Callers { .. } if !is_type => vec![extract::R_CALL, extract::R_FN],
                Cmd::Callers { .. } | Cmd::Allocs { .. } => vec![extract::R_NEW],
                _ => vec![extract::R_CALL, extract::R_NEW, extract::R_TYPE, extract::R_FN],
            };
            let hits = query::referrers(&c, &ts, &kinds, *limit, &scope)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&serde_json::json!({"target": t, "hits": hits}))?);
            } else {
                let more = if ts.len() > 1 { format!(" +{} more definitions", ts.len() - 1) } else { String::new() };
                println!("{} of {} ({}:{}{}) — {}", verb(&cli.cmd), qual(&t.container, &t.name), t.path, t.line, more, hits.len());
                for h in hits {
                    let who = h.symbol.as_deref().map(|s| format!(" in {}", qual(&h.container, s))).unwrap_or_default();
                    println!("{}:{}: {}{}{}", h.path, h.line, h.kind, who, if h.ambiguous { "  (ambiguous)" } else { "" });
                }
            }
        }
        Cmd::Impls { target, limit } => {
            let c = db::open_ro(&dbp)?;
            let ts = query::resolve_targets(&c, target, &scope)?;
            let v = query::implementations(&c, &ts, *limit, &scope)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&serde_json::json!({"target": ts[0], "impls": v}))?);
            } else {
                println!("implementations of {} ({}:{}) — {}", qual(&ts[0].container, &ts[0].name), ts[0].path, ts[0].line, v.len());
                for d in v {
                    println!("{}:{}: {} {}", d.path, d.line, d.kind, qual(&d.container, &d.name));
                }
            }
        }
        Cmd::Calls { target, limit } => {
            let c = db::open_ro(&dbp)?;
            let t = query::resolve_target(&c, target, &scope)?;
            let hits = query::callees(&c, &t, *limit, &scope)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&serde_json::json!({"target": t, "hits": hits}))?);
            } else {
                println!("calls of {} ({}:{}) — {}", qual(&t.container, &t.name), t.path, t.line, hits.len());
                for h in hits {
                    println!("{}:{}: {} {}{}", h.path, h.line, h.kind, qual(&h.container, h.symbol.as_deref().unwrap_or("?")), if h.ambiguous { "  (ambiguous)" } else { "" });
                }
            }
        }
        Cmd::Dump { file } => {
            let l = lang::Lang::from_path(&file.to_string_lossy()).ok_or_else(|| anyhow!("unknown language"))?;
            let src = std::fs::read(file)?;
            let mut p = tree_sitter::Parser::new();
            p.set_language(&l.grammar())?;
            let t = p.parse(&src, None).ok_or_else(|| anyhow!("parse failed"))?;
            fn go(n: tree_sitter::Node, src: &[u8], d: usize, field: Option<&str>) {
                if !n.is_named() {
                    return;
                }
                let f = field.map(|f| format!("{f}: ")).unwrap_or_default();
                let leaf = if n.named_child_count() == 0 { format!(" {:?}", n.utf8_text(src).unwrap_or("")) } else { String::new() };
                println!("{}{}{} [{}]{}", "  ".repeat(d), f, n.kind(), n.start_position().row + 1, leaf);
                let mut c = n.walk();
                for (i, ch) in n.children(&mut c).enumerate() {
                    go(ch, src, d + 1, n.field_name_for_child(i as u32));
                }
            }
            go(t.root_node(), &src, 0, None);
        }
        Cmd::Facts { file } => {
            let l = lang::Lang::from_path(&file.to_string_lossy()).ok_or_else(|| anyhow!("unknown language"))?;
            let src = std::fs::read(file)?;
            let f = extract::Extractor::new().extract(l, &src).ok_or_else(|| anyhow!("parse failed"))?;
            for (i, d) in f.defs.iter().enumerate() {
                println!("def#{i} {} {} L{}-{} parent={} ns={:?} arity={} flags={} plat={:?}", extract::def_kind_name(d.kind), d.name, d.line, d.end_line, d.parent, d.ns, d.arity, d.flags, plat::describe(d.plat));
            }
            for r in &f.refs {
                println!("ref {} {}{} L{} in={} argc={}", r.kind, r.qual.as_deref().map(|q| format!("{q}.")).unwrap_or_default(), r.name, r.line, r.def, r.argc);
            }
            for m in &f.members {
                println!("member {}.{}: {}", m.owner, m.name, m.ty);
            }
            for i in &f.imports {
                println!("import {:?} {} kind={}", i.alias, i.path, i.kind);
            }
        }
    }
    Ok(())
}

fn qual(container: &Option<String>, name: &str) -> String {
    match container {
        Some(c) => format!("{c}.{name}"),
        None => name.to_string(),
    }
}

fn verb(c: &Cmd) -> &'static str {
    match c {
        Cmd::Callers { .. } => "callers",
        Cmd::Usages { .. } => "usages",
        _ => "allocs",
    }
}

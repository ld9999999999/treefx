//! Deciding which files belong to a repository.
//!
//! In a git repository the file list comes from git itself (`ls-files`), so
//! build output, vendored clones and anything else that is not tracked or
//! un-ignored never enters the index. Submodules are skipped unless selected.
//! Outside git it falls back to a gitignore-aware directory walk.

use crate::lang::Lang;
use anyhow::{Context, Result};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone)]
pub struct FileEntry {
    /// Path relative to the repository root, '/'-separated.
    pub rel: String,
    pub size: u64,
    pub mtime: i64,
    pub lang: Lang,
}

#[derive(Debug, Clone, Default)]
pub struct ListOpts {
    /// Submodule paths (relative to the root) whose files are included.
    pub submodules: Vec<String>,
    pub all_submodules: bool,
    /// gitignore-style patterns for files to leave out.
    pub excludes: Vec<String>,
    pub max_file_bytes: u64,
}

pub fn list(root: &Path, opts: &ListOpts) -> Result<Vec<FileEntry>> {
    let mut ex = GitignoreBuilder::new(root);
    for p in &opts.excludes {
        ex.add_line(None, p)?;
    }
    let ex = ex.build()?;
    let mut out = Vec::new();
    list_dir(root, "", opts, &ex, &mut out)?;
    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    out.dedup_by(|a, b| a.rel == b.rel);
    Ok(out)
}

fn is_git(dir: &Path) -> bool {
    dir.join(".git").exists()
}

fn list_dir(dir: &Path, prefix: &str, opts: &ListOpts, ex: &Gitignore, out: &mut Vec<FileEntry>) -> Result<()> {
    if is_git(dir) {
        list_git(dir, prefix, opts, ex, out)
    } else {
        list_walk(dir, prefix, opts, ex, out)
    }
}

fn selected_submodule(rel: &str, opts: &ListOpts) -> bool {
    opts.all_submodules
        || opts
            .submodules
            .iter()
            .any(|s| rel == s || rel.starts_with(&format!("{s}/")) || s.starts_with(&format!("{rel}/")))
}

fn push(root: &Path, dir: &Path, prefix: &str, p: &str, opts: &ListOpts, ex: &Gitignore, out: &mut Vec<FileEntry>) {
    let Some(lang) = Lang::from_path(p) else { return };
    let rel = format!("{prefix}{p}");
    if ex.matched_path_or_any_parents(&rel, false).is_ignore() {
        return;
    }
    let Ok(md) = std::fs::symlink_metadata(dir.join(p)) else { return };
    if !md.is_file() || (opts.max_file_bytes > 0 && md.len() > opts.max_file_bytes) {
        return;
    }
    let mtime = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let _ = root;
    out.push(FileEntry { rel, size: md.len(), mtime, lang });
}

fn list_git(dir: &Path, prefix: &str, opts: &ListOpts, ex: &Gitignore, out: &mut Vec<FileEntry>) -> Result<()> {
    let o = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["ls-files", "-z", "--cached", "--others", "--exclude-standard"])
        .output()
        .with_context(|| format!("running git in {}", dir.display()))?;
    if !o.status.success() {
        anyhow::bail!("git ls-files failed in {}: {}", dir.display(), String::from_utf8_lossy(&o.stderr));
    }
    for raw in o.stdout.split(|&b| b == 0) {
        if raw.is_empty() {
            continue;
        }
        let Ok(p) = std::str::from_utf8(raw) else { continue };
        let full = dir.join(p);
        // A submodule shows up as a single directory entry.
        if full.is_dir() {
            let rel = format!("{prefix}{p}");
            if selected_submodule(rel.trim_end_matches('/'), opts) && is_git(&full) {
                list_dir(&full, &format!("{rel}/"), opts, ex, out)?;
            }
            continue;
        }
        push(dir, dir, prefix, p, opts, ex, out);
    }
    Ok(())
}

fn list_walk(dir: &Path, prefix: &str, opts: &ListOpts, ex: &Gitignore, out: &mut Vec<FileEntry>) -> Result<()> {
    let mut wb = ignore::WalkBuilder::new(dir);
    wb.hidden(false).git_ignore(true).git_global(false).git_exclude(true);
    for ent in wb.build().flatten() {
        if !ent.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let p: PathBuf = ent.path().strip_prefix(dir).unwrap_or(ent.path()).to_path_buf();
        let Some(p) = p.to_str() else { continue };
        if p.starts_with(".git/") {
            continue;
        }
        push(dir, dir, prefix, &p.replace('\\', "/"), opts, ex, out);
    }
    Ok(())
}

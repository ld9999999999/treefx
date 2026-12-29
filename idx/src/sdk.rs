//! The SDK sources of a language (the Odin checkout's `core:`, `base:` and `vendor:`, the Rust
//! standard library of rustup) are tracked as repositories of their own. They are looked into
//! only when jumping to a definition, for names the project itself could not bind.

use crate::engine::{Engine, Repo};
use crate::query::{self, DefRow, SdkHint};
use std::sync::Arc;

/// Definitions in the SDK repository of the hint's language, if one is tracked.
pub fn lookup(eng: &Engine, h: &SdkHint, name: &str) -> Vec<(Arc<Repo>, DefRow)> {
    let Some(repo) = eng.sdk_repo(h.lang) else { return vec![] };
    let Ok(c) = repo.ro() else { return vec![] };
    query::sdk_defs(&c, h, name).unwrap_or_default().into_iter().map(|d| (repo.clone(), d)).collect()
}

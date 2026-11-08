//! Version trees and the store contents they reference.
//!
//! A tree (`<work>/trees/<version>/`) holds the version's overlay files as hard links (or copies) of
//! store contents, plus `mounts.json`. `mounts.json` is written last and lists the content hashes the
//! tree uses, so it is both the completion marker and the tree's reference list. Clean-up rules:
//!
//! 1. A tree without a valid `mounts.json` is incomplete (interrupted, or made by an older client): it is
//!    removed; its files are in the store, so it is rebuilt on demand.
//! 2. Count: only the `keep` most recently installed trees stay (the current one always).
//! 3. Size: store contents no remaining tree references are evicted, least recently used first. If the
//!    store is still over the limit, the oldest remaining tree (never the current one) is removed and
//!    eviction runs again. Trees go away whole, never file by file; a store file is deleted only when no
//!    tree references it, so no tree ever points at content the client no longer tracks.
//!
//! Removal renames the tree to `trees/.del-*` first: if that fails (e.g. a running game holds a file open
//! on Windows), the tree stays complete and keeps its references. Leftover `.del-*` folders are retried.
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::store::Store;
use crate::repo::format::{Manifest, MOUNTS_FILE};

/// `trees/<version>/mounts.json`: what a launcher needs to mount, and what the tree references.
#[derive(Serialize, Deserialize)]
pub struct Mounts {
    pub version: u32,
    /// the overlay directory (this tree)
    pub overlay: PathBuf,
    pub retail_root: PathBuf,
    /// retail archives the engine mounts after the overlay, in mount order
    pub retail_archives: Vec<PathBuf>,
    /// content hashes of the overlay files (the store contents this tree uses)
    pub contents: Vec<String>,
}

/// An installed, complete tree.
pub struct Tree {
    pub version: u32,
    pub dir: PathBuf,
    /// when it was (last) installed: mtime of its mounts.json
    pub installed: SystemTime,
    pub contents: HashSet<String>,
}

fn trees_dir(work: &Path) -> PathBuf {
    work.join("trees")
}

/// Build the tree of `m`: links (or copies) from the store, then mounts.json last.
pub fn build(m: &Manifest, store: &Store, work: &Path, retail_root: &Path) -> Result<PathBuf> {
    let tree = trees_dir(work).join(m.version.to_string());
    if tree.exists() {
        remove(work, &tree)?;
    }
    std::fs::create_dir_all(&tree)?;
    for e in &m.entries {
        let dst = tree.join(&e.path); // validated: relative, no '..'
        std::fs::create_dir_all(dst.parent().unwrap_or(&tree))?;
        let src = store.path(&e.hash);
        if std::fs::hard_link(&src, &dst).is_err() {
            std::fs::copy(&src, &dst)?;
        }
    }
    let mut contents: Vec<String> = m.entries.iter().map(|e| e.hash.clone()).collect();
    contents.sort();
    contents.dedup();
    let mounts = Mounts { version: m.version, overlay: tree.clone(), retail_root: retail_root.into(), retail_archives: m.mounted_retail.iter().map(|a| retail_root.join("gamedata").join(a)).collect(), contents };
    crate::util::write_atomic(&tree.join(MOUNTS_FILE), &serde_json::to_vec_pretty(&mounts)?)?;
    Ok(tree)
}

/// Complete trees, and the directories of incomplete ones.
fn scan(work: &Path) -> Result<(Vec<Tree>, Vec<PathBuf>)> {
    let (mut complete, mut incomplete) = (vec![], vec![]);
    let d = trees_dir(work);
    if !d.exists() {
        return Ok((complete, incomplete));
    }
    for e in std::fs::read_dir(&d)? {
        let dir = e?.path();
        let name = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if name.starts_with(".del-") {
            incomplete.push(dir); // a removal that failed earlier
            continue;
        }
        let Ok(version) = name.parse::<u32>() else { continue };
        let mp = dir.join(MOUNTS_FILE);
        let parsed = std::fs::read(&mp).ok().and_then(|b| serde_json::from_slice::<Mounts>(&b).ok()).filter(|m| m.version == version);
        match (parsed, mp.metadata().and_then(|m| m.modified())) {
            (Some(m), Ok(installed)) => complete.push(Tree { version, dir, installed, contents: m.contents.into_iter().collect() }),
            _ => incomplete.push(dir),
        }
    }
    Ok((complete, incomplete))
}

/// Remove a tree whole: rename it out of the way, then delete. Ok(false) if it could not be renamed (left
/// complete); a failed delete after the rename is retried by the next clean-up.
fn remove(work: &Path, dir: &Path) -> Result<bool> {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let name = dir.file_name().unwrap_or_default().to_string_lossy();
    let gone = if name.starts_with(".del-") {
        dir.to_path_buf()
    } else {
        let g = trees_dir(work).join(format!(".del-{name}-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        if let Err(e) = std::fs::rename(dir, &g) {
            eprintln!("warning: could not remove tree {}: {e}", dir.display());
            return Ok(false);
        }
        g
    };
    if let Err(e) = std::fs::remove_dir_all(&gone) {
        eprintln!("warning: could not delete {} (retried next time): {e}", gone.display());
    }
    Ok(true)
}

#[derive(Debug, Default)]
pub struct CleanupReport {
    /// versions whose trees were removed (incomplete, over the count, or for space)
    pub trees_removed: Vec<u32>,
    pub evicted_files: usize,
    pub evicted_bytes: u64,
    /// store size afterwards (above the limit only if the current version alone needs more)
    pub store_bytes: u64,
}

/// Apply the clean-up rules after installing `current`. `keep_trees` 0 = no count limit; `limit` 0 = no
/// size limit.
pub fn cleanup(work: &Path, store: &Store, current: u32, keep_trees: usize, limit: u64) -> Result<CleanupReport> {
    let mut r = CleanupReport::default();
    let (mut trees, incomplete) = scan(work)?;
    for dir in incomplete {
        let v = dir.file_name().and_then(|n| n.to_str()).and_then(|n| n.parse::<u32>().ok());
        if v != Some(current) && remove(work, &dir)? {
            r.trees_removed.extend(v);
        }
    }
    // current first, then most recently installed
    trees.sort_by(|a, b| (b.version == current).cmp(&(a.version == current)).then(b.installed.cmp(&a.installed)));
    if keep_trees > 0 {
        while trees.len() > keep_trees.max(1) {
            let t = trees.pop().expect("non-empty");
            if !remove(work, &t.dir)? {
                trees.push(t); // could not remove: it stays, and so do its references
                break;
            }
            r.trees_removed.push(t.version);
        }
    }
    loop {
        let refs: HashSet<&str> = trees.iter().flat_map(|t| t.contents.iter().map(String::as_str)).collect();
        let (n, b, left) = store.evict(&refs, if limit == 0 { u64::MAX } else { limit })?;
        r.evicted_files += n;
        r.evicted_bytes += b;
        r.store_bytes = left;
        if limit == 0 || left <= limit || trees.len() <= 1 || trees.last().is_some_and(|t| t.version == current) {
            break;
        }
        let t = trees.pop().expect("more than one");
        if !remove(work, &t.dir)? {
            break; // in use: stay over the limit rather than break a tree
        }
        r.trees_removed.push(t.version);
    }
    r.trees_removed.sort();
    Ok(r)
}

/// Contents the given tree references (for tests and tools).
pub fn contents_of(work: &Path, version: u32) -> Result<HashSet<String>> {
    let p = trees_dir(work).join(version.to_string()).join(MOUNTS_FILE);
    let m: Mounts = serde_json::from_slice(&std::fs::read(&p).with_context(|| p.display().to_string())?)?;
    Ok(m.contents.into_iter().collect())
}

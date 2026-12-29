//! Version trees and the store contents they reference.
//!
//! A tree (`<work>/trees/<channel>/<version>/`) holds the version's overlay files as hard links (or
//! copies) of store contents, plus `mounts.json`. `mounts.json` is written last and lists the content
//! hashes the tree uses, so it is both the completion marker and the tree's reference list. Installing a
//! version again keeps its tree if every file in it is still the one in the store. Clean-up rules:
//!
//! 1. A tree without a valid `mounts.json` is incomplete (interrupted, or made by an older client): it is
//!    removed; its files are in the store, so it is rebuilt on demand. Trees of the layout before
//!    channels (`trees/<version>/`) count as incomplete.
//! 2. Count: per channel only the `keep` most recently installed trees stay (the current one always).
//! 3. Size: store contents no remaining tree references are evicted, least recently used first. If the
//!    store is still over the limit, the oldest remaining tree of any channel (never the current one) is
//!    removed and eviction runs again. Trees go away whole, never file by file; a store file is deleted
//!    only when no tree references it, so no tree ever points at content the client no longer tracks.
//!
//! Removal renames the tree to a `.del-*` sibling first: if that fails (e.g. a running game holds a file
//! open on Windows), the tree stays complete and keeps its references. Leftover `.del-*` folders are
//! retried.
use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::store::Store;
use crate::repo::format::{valid_channel, Manifest, MOUNTS_FILE};

/// `trees/<channel>/<version>/mounts.json`: what a launcher needs to mount, and what the tree references.
#[derive(Serialize, Deserialize)]
pub struct Mounts {
    pub channel: String,
    pub version: u32,
    /// the overlay directory (this tree)
    pub overlay: PathBuf,
    pub retail_root: PathBuf,
    /// retail archives the engine mounts after the overlay, in mount order
    pub retail_archives: Vec<PathBuf>,
    /// content hashes of the overlay files (the store contents this tree uses)
    pub contents: Vec<String>,
    /// hash over the paths and contents of the overlay files; empty in trees of older clients
    #[serde(default)]
    pub layout: String,
}

/// An installed, complete tree.
pub struct Tree {
    pub channel: String,
    pub version: u32,
    pub dir: PathBuf,
    /// when it was (last) installed: mtime of its mounts.json
    pub installed: SystemTime,
    pub contents: HashSet<String>,
}

impl Tree {
    fn label(&self) -> String {
        format!("{}/{}", self.channel, self.version)
    }
}

fn trees_dir(work: &Path) -> PathBuf {
    work.join("trees")
}

/// Directory of a version's tree.
pub fn tree_dir(work: &Path, channel: &str, version: u32) -> PathBuf {
    trees_dir(work).join(channel).join(version.to_string())
}

/// Whether `tree` still holds exactly the entries of `m`, each of them the file in the store: a link shares its
/// size and time with the store, which has just updated the time. Copies, and files somebody replaced, don't.
fn is_intact(tree: &Path, m: &Manifest, layout: &str, store: &Store) -> bool {
    let Ok(b) = std::fs::read(tree.join(MOUNTS_FILE)) else { return false };
    if !serde_json::from_slice::<Mounts>(&b).is_ok_and(|t| t.layout == layout) {
        return false;
    }
    let files = walkdir::WalkDir::new(tree).into_iter().filter(|e| !e.as_ref().is_ok_and(|e| e.file_type().is_dir())).count();
    files == m.entries.len() + 1
        && m.entries.par_iter().all(|e| {
            let state = |p: PathBuf| p.metadata().and_then(|d| Ok((d.len(), d.modified()?)));
            matches!((state(tree.join(&e.path)), state(store.path(&e.hash))), (Ok(a), Ok(b)) if a == b)
        })
}

/// The tree of `m` in `channel`: links (or copies) from the store, then mounts.json last. `archives`: the
/// retail archives of this player to mount. With `keep` a tree that is still intact stays, as linking
/// thousands of files takes much longer than looking at them; pass false when the store got new files.
pub fn build(m: &Manifest, archives: Vec<PathBuf>, channel: &str, store: &Store, work: &Path, retail_root: &Path, keep: bool) -> Result<(PathBuf, bool)> {
    let tree = tree_dir(work, channel, m.version);
    let mut paths: Vec<String> = m.entries.iter().map(|e| format!("{}\n{}\n", e.path, e.hash)).collect();
    paths.sort();
    let layout = crate::util::content_hash(paths.concat().as_bytes());
    let mut contents: Vec<String> = m.entries.iter().map(|e| e.hash.clone()).collect();
    contents.sort();
    contents.dedup();
    let kept = keep && is_intact(&tree, m, &layout, store);
    let mounts = Mounts {
        channel: channel.into(),
        version: m.version,
        overlay: tree.clone(),
        retail_root: retail_root.into(),
        retail_archives: archives,
        contents,
        layout,
    };
    if !kept {
        link(m, &tree, store)?;
    }
    // also for a kept tree: its time says which versions were used last, and the archives can have changed
    crate::util::write_atomic(&tree.join(MOUNTS_FILE), &serde_json::to_vec_pretty(&mounts)?)?;
    Ok((tree, kept))
}

fn link(m: &Manifest, tree: &Path, store: &Store) -> Result<()> {
    if tree.exists() {
        remove(tree)?;
    }
    std::fs::create_dir_all(tree)?;
    for e in &m.entries {
        let dst = tree.join(&e.path); // validated: relative, no '..'
        std::fs::create_dir_all(dst.parent().unwrap_or(tree))?;
        let src = store.path(&e.hash);
        if let Err(err) = std::fs::hard_link(&src, &dst) {
            // Never copy onto an existing file: it would be a hard link into the store, and copying would
            // overwrite another content there. The tree is new and the paths are unique (also ignoring
            // case), so an existing file means the filesystem maps two names to one.
            if dst.symlink_metadata().is_ok() {
                bail!("{}: already exists in the new tree ({err}); the filesystem treats two entry paths as one", dst.display());
            }
            std::fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}

/// Complete trees, and incomplete ones as (directory, label if it was a version tree).
fn scan(work: &Path) -> Result<(Vec<Tree>, Vec<(PathBuf, Option<String>)>)> {
    let (mut complete, mut incomplete) = (vec![], vec![]);
    let d = trees_dir(work);
    if !d.exists() {
        return Ok((complete, incomplete));
    }
    for e in std::fs::read_dir(&d)? {
        let dir = e?.path();
        let name = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if name.starts_with(".del-") {
            incomplete.push((dir, None)); // a removal that failed earlier
        } else if name.parse::<u32>().is_ok() {
            incomplete.push((dir, Some(name))); // layout before channels
        } else if valid_channel(&name) && dir.is_dir() {
            for e in std::fs::read_dir(&dir)? {
                let vdir = e?.path();
                let vname = vdir.file_name().unwrap_or_default().to_string_lossy().into_owned();
                if vname.starts_with(".del-") {
                    incomplete.push((vdir, None));
                    continue;
                }
                let Ok(version) = vname.parse::<u32>() else { continue };
                let mp = vdir.join(MOUNTS_FILE);
                let parsed = std::fs::read(&mp).ok().and_then(|b| serde_json::from_slice::<Mounts>(&b).ok()).filter(|m| m.version == version && m.channel == name);
                match (parsed, mp.metadata().and_then(|m| m.modified())) {
                    (Some(m), Ok(installed)) => complete.push(Tree { channel: name.clone(), version, dir: vdir, installed, contents: m.contents.into_iter().collect() }),
                    _ => incomplete.push((vdir, Some(format!("{name}/{version}")))),
                }
            }
        }
    }
    Ok((complete, incomplete))
}

/// Remove a tree whole: rename it out of the way (a `.del-*` sibling), then delete. Ok(false) if it
/// could not be renamed (left complete); a failed delete after the rename is retried by the next clean-up.
fn remove(dir: &Path) -> Result<bool> {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let name = dir.file_name().unwrap_or_default().to_string_lossy();
    let gone = if name.starts_with(".del-") {
        dir.to_path_buf()
    } else {
        let g = dir.with_file_name(format!(".del-{name}-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        if let Err(e) = std::fs::rename(dir, &g) {
            log::warn!("could not remove tree {}: {e}", dir.display());
            return Ok(false);
        }
        g
    };
    if let Err(e) = std::fs::remove_dir_all(&gone) {
        log::warn!("could not delete {} (retried next time): {e}", gone.display());
    }
    Ok(true)
}

#[derive(Debug, Default)]
pub struct CleanupReport {
    /// trees that were removed (`channel/version`; incomplete, over the count, or for space)
    pub trees_removed: Vec<String>,
    pub evicted_files: usize,
    pub evicted_bytes: u64,
    /// store size afterwards (above the limit only if the current version alone needs more)
    pub store_bytes: u64,
}

/// Apply the clean-up rules after installing `current` of `channel`. `keep_trees` (per channel) 0 = no
/// count limit; `limit` 0 = no size limit.
pub fn cleanup(work: &Path, store: &Store, channel: &str, current: u32, keep_trees: usize, limit: u64) -> Result<CleanupReport> {
    let mut r = CleanupReport::default();
    let cur_label = format!("{channel}/{current}");
    let (mut trees, incomplete) = scan(work)?;
    for (dir, label) in incomplete {
        if label.as_deref() != Some(cur_label.as_str()) && remove(&dir)? {
            r.trees_removed.extend(label);
        }
    }
    let is_current = |t: &Tree| t.channel == channel && t.version == current;
    // current first, then most recently installed
    trees.sort_by(|a, b| is_current(b).cmp(&is_current(a)).then(b.installed.cmp(&a.installed)));
    if keep_trees > 0 {
        let mut seen: HashMap<String, usize> = HashMap::new();
        let mut kept = Vec::with_capacity(trees.len());
        for t in trees {
            let n = seen.entry(t.channel.clone()).or_default();
            *n += 1;
            if *n <= keep_trees.max(1) || is_current(&t) || !remove(&t.dir)? {
                kept.push(t); // within the count, current, or could not be removed (it keeps its references)
            } else {
                r.trees_removed.push(t.label());
            }
        }
        trees = kept;
    }
    loop {
        let refs: HashSet<&str> = trees.iter().flat_map(|t| t.contents.iter().map(String::as_str)).collect();
        let (n, b, left) = store.evict(&refs, if limit == 0 { u64::MAX } else { limit })?;
        r.evicted_files += n;
        r.evicted_bytes += b;
        r.store_bytes = left;
        if limit == 0 || left <= limit || trees.len() <= 1 || trees.last().is_some_and(is_current) {
            break;
        }
        let t = trees.pop().expect("more than one");
        if !remove(&t.dir)? {
            break; // in use: stay over the limit rather than break a tree
        }
        r.trees_removed.push(t.label());
    }
    r.trees_removed.sort();
    Ok(r)
}

/// Contents the given tree references (for tests and tools).
pub fn contents_of(work: &Path, channel: &str, version: u32) -> Result<HashSet<String>> {
    let p = tree_dir(work, channel, version).join(MOUNTS_FILE);
    let m: Mounts = serde_json::from_slice(&std::fs::read(&p).with_context(|| p.display().to_string())?)?;
    Ok(m.contents.into_iter().collect())
}

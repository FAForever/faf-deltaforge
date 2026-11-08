//! Client side: build the file tree of one FAF version from a repository and the player's own retail
//! install. Never modifies the retail install; everything goes to the work directory ([`store`]).
//!
//! [`install`]: verify the signed index and the manifest, then for every overlay entry take it from the
//! store or build it with the cheapest recipe ([`resolver`]), store it, hard-link the version's tree,
//! write `mounts.json`, and evict old store contents above the cache limit.
use anyhow::{bail, Context, Result};
use ed25519_dalek::VerifyingKey;
use rayon::prelude::*;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use crate::legacy::retail::{scan_entries, write_inventory, RetailIndex, RETAIL_EXE};
use crate::repo::format::{Manifest, Node, MOUNTS_FILE};
use crate::repo::{sign, Repo};
use crate::util::{hash_hex, mb, write_atomic};

pub mod manifest;
pub mod resolver;
pub mod store;

use resolver::{Resolver, Stats};
use store::{Store, WorkLock};

pub struct InstallOptions<'a> {
    pub retail_root: &'a Path,
    pub work: &'a Path,
    pub version: u32,
    /// content store limit in MB, 0 = unlimited
    pub cache_mb: u64,
    /// rescan the retail install even if an index exists
    pub rescan: bool,
    /// trusted root public key; None = `--insecure` (no signature checks)
    pub root_key: Option<&'a VerifyingKey>,
}

#[derive(Debug)]
pub struct InstallReport {
    pub entries: usize,
    pub from_store: usize,
    pub copied: usize,
    pub downloaded: usize,
    pub download_bytes: u64,
    pub hops: usize,
    pub tree: PathBuf,
    pub evicted: (usize, u64),
    /// index sequence that was verified (None with --insecure)
    pub sequence: Option<u64>,
    /// how the manifest was obtained and how many bytes that took
    pub manifest_via: manifest::Via,
    pub manifest_bytes: u64,
}

pub fn install(repo: &Repo, o: &InstallOptions) -> Result<InstallReport> {
    let t0 = std::time::Instant::now();
    let _lock = WorkLock::acquire(o.work)?;
    let retail = load_retail_index(o.retail_root, o.work, o.rescan)?;
    let (fetched, sequence) = fetch_manifest(repo, o)?;
    let m = fetched.manifest;
    let store = Store::open(o.work)?;

    // same content at several paths is built once
    let mut seen: HashSet<&str> = HashSet::new();
    let unique: Vec<&Node> = m.entries.iter().filter(|e| seen.insert(&e.hash)).collect();
    let stats = Stats::default();
    let from_store = AtomicUsize::new(0);
    let resolver = Resolver { repo, retail: &retail, retail_root: o.retail_root, store: &store, nodes: m.entries.iter().chain(&m.aux).map(|e| (e.hash.as_str(), e)).collect(), stats: &stats };
    unique.par_iter().try_for_each(|e| -> Result<()> {
        if store.check_and_touch(&e.hash, e.size)? {
            from_store.fetch_add(1, Relaxed);
            return Ok(());
        }
        // only the final result is stored; intermediate chain contents stay in memory
        let out = resolver.produce(&e.hash, &e.path)?;
        store.put(&e.hash, &out)
    })?;

    let tree = build_tree(&m, &store, o)?;
    let keep: HashSet<&str> = m.entries.iter().map(|e| hash_hex(&e.hash)).collect();
    let evicted = if o.cache_mb > 0 { store.evict(&keep, o.cache_mb.saturating_mul(1 << 20))? } else { (0, 0) };
    let r = InstallReport {
        entries: m.entries.len(),
        from_store: from_store.into_inner(),
        copied: stats.copied.into_inner(),
        downloaded: stats.downloaded.into_inner(),
        download_bytes: stats.download_bytes.into_inner(),
        hops: stats.hops.into_inner(),
        tree,
        evicted,
        sequence,
        manifest_via: fetched.via,
        manifest_bytes: fetched.bytes,
    };
    println!(
        "installed {} in {:.1}s: manifest {:?} ({:.2} MB); {} entries ({} from store, {} copied from retail, {} downloaded = {:.2} MB, {} intermediate hops); tree {}; store evicted {} files ({:.1} MB)",
        o.version,
        t0.elapsed().as_secs_f64(),
        r.manifest_via,
        mb(r.manifest_bytes),
        r.entries,
        r.from_store,
        r.copied,
        r.downloaded,
        mb(r.download_bytes),
        r.hops,
        r.tree.display(),
        r.evicted.0,
        mb(r.evicted.1)
    );
    Ok(r)
}

/// The manifest of the requested version, verified against the signed index (unless insecure).
fn fetch_manifest(repo: &Repo, o: &InstallOptions) -> Result<(manifest::Fetched, Option<u64>)> {
    match o.root_key {
        Some(pk) => {
            let idx = sign::verify_index(repo, pk, o.work)?;
            eprintln!("signature ok: repo '{}', index sequence {}", idx.repo_id, idx.sequence);
            Ok((manifest::fetch_signed(repo, &idx, o.work, o.version)?, Some(idx.sequence)))
        }
        None => {
            eprintln!("WARNING: --insecure, the repository is not verified");
            Ok((manifest::fetch_insecure(repo, o.version)?, None))
        }
    }
}

/// `trees/<version>/`: hard links into the store (copies where links fail) and `mounts.json`.
fn build_tree(m: &Manifest, store: &Store, o: &InstallOptions) -> Result<PathBuf> {
    let tree = o.work.join("trees").join(o.version.to_string());
    if tree.exists() {
        std::fs::remove_dir_all(&tree)?;
    }
    for e in &m.entries {
        let dst = tree.join(&e.path); // validated: relative, no '..'
        std::fs::create_dir_all(dst.parent().unwrap_or(&tree))?;
        let src = store.path(&e.hash);
        if std::fs::hard_link(&src, &dst).is_err() {
            std::fs::copy(&src, &dst)?;
        }
    }
    std::fs::create_dir_all(&tree)?;
    let mounts = serde_json::json!({
        "overlay": tree,
        "retail_root": o.retail_root,
        "retail_archives": m.mounted_retail.iter().map(|a| o.retail_root.join("gamedata").join(a)).collect::<Vec<_>>(),
    });
    std::fs::write(tree.join(MOUNTS_FILE), serde_json::to_vec_pretty(&mounts)?)?;
    Ok(tree)
}

/// Inventory of the retail install, cached in the work dir. A work dir reused with another install
/// (or `rescan`) is rescanned.
pub fn load_retail_index(root: &Path, work: &Path, rescan: bool) -> Result<RetailIndex> {
    std::fs::create_dir_all(work)?;
    let idx = work.join("retail_index.jsonl");
    let root_file = work.join("retail_index.root");
    let root_s = std::fs::canonicalize(root).with_context(|| format!("retail root {}", root.display()))?.to_string_lossy().into_owned();
    let same_root = std::fs::read_to_string(&root_file).is_ok_and(|r| r == root_s);
    if rescan || !idx.exists() || !same_root {
        eprintln!("indexing retail install {} ...", root.display());
        let entries = scan_entries(root)?;
        if !entries.iter().any(|e| e.entry.is_none() && e.file.eq_ignore_ascii_case(RETAIL_EXE)) {
            bail!("{} does not look like a Forged Alliance install (no {RETAIL_EXE})", root.display());
        }
        write_inventory(&entries, &idx)?;
        write_atomic(&root_file, root_s.as_bytes())?;
    }
    RetailIndex::load(&idx)
}

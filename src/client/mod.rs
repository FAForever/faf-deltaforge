//! Client side: build the file tree of one FAF version of a channel from a repository and the player's
//! own retail install. Never modifies the retail install; everything goes to the work directory
//! ([`store`]).
//!
//! [`install`]: verify the signed index and the manifest, then for every overlay entry take it from the
//! store or build it with the cheapest recipe ([`resolver`]), store it, hard-link the version's tree,
//! write `mounts.json`, and evict old store contents above the cache limit.
use anyhow::{Context, Result};
use ed25519_dalek::VerifyingKey;
use rayon::prelude::*;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use crate::repo::format::{check_channel, index_key, Node, MAX_CONTENT};
use crate::repo::{sign, Repo};
use crate::util::mb;

pub mod manifest;
pub mod resolver;
pub mod retail_state;
pub mod store;
pub mod trees;

use resolver::{Resolver, Stats};
use store::{Store, WorkLock};

pub struct InstallOptions<'a> {
    pub retail_root: &'a Path,
    pub work: &'a Path,
    /// channel to install from (`stable`, `develop`, ...)
    pub channel: &'a str,
    /// version to install; None = the channel's newest listed version
    pub version: Option<u32>,
    /// content store limit in bytes, 0 = unlimited. Contents no kept tree references are evicted first;
    /// if that is not enough, the oldest trees (never the current one) are removed
    pub cache_limit: u64,
    /// scan the whole retail install again and accept it as it is, even if an index exists
    pub rescan: bool,
    /// keep the trees of this many most recently installed versions per channel (the current one
    /// always), 0 = no count limit; a removed tree's files stay in the store unless evicted, so it is
    /// rebuilt cheaply
    pub keep_trees: usize,
    /// trusted root public key; None = `--insecure` (no signature checks)
    pub root_key: Option<&'a VerifyingKey>,
}

#[derive(Debug)]
pub struct InstallReport {
    pub channel: String,
    /// the installed version (resolved from the index if none was asked for)
    pub version: u32,
    pub entries: usize,
    /// files of languages the player does not have that cannot be built without their retail archive
    pub skipped: Vec<String>,
    pub from_store: usize,
    pub copied: usize,
    pub downloaded: usize,
    pub download_bytes: u64,
    pub hops: usize,
    pub tree: PathBuf,
    pub evicted: (usize, u64),
    /// trees that were removed (`channel/version`; incomplete, over the count, or for space)
    pub trees_pruned: Vec<String>,
    /// store size after the clean-up
    pub store_bytes: u64,
    /// index sequence that was verified (None with --insecure)
    pub sequence: Option<u64>,
    /// how the manifest was obtained and how many bytes that took
    pub manifest_via: manifest::Via,
    pub manifest_bytes: u64,
    /// wall time of the install
    pub seconds: f64,
}

impl std::fmt::Display for InstallReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "installed {}/{} in {:.1}s: manifest {:?} ({:.2} MB); {} entries ({} from store, {} copied from retail, {} downloaded = {:.2} MB, {} intermediate hops); tree {} ({} old trees pruned); store evicted {} files ({:.1} MB), now {:.1} MB",
            self.channel,
            self.version,
            self.seconds,
            self.manifest_via,
            mb(self.manifest_bytes),
            self.entries,
            self.from_store,
            self.copied,
            self.downloaded,
            mb(self.download_bytes),
            self.hops,
            self.tree.display(),
            self.trees_pruned.len(),
            self.evicted.0,
            mb(self.evicted.1),
            mb(self.store_bytes)
        )?;
        if !self.skipped.is_empty() {
            write!(f, "; skipped, the game is not installed in this language: {}", self.skipped.join(", "))?;
        }
        Ok(())
    }
}

pub fn install(repo: &Repo, o: &InstallOptions) -> Result<InstallReport> {
    let t0 = std::time::Instant::now();
    check_channel(o.channel)?;
    let _lock = WorkLock::acquire(o.work)?;
    let retail_state = retail_state::load(o.retail_root, o.work, o.rescan)?;
    let (fetched, sequence, version) = fetch_manifest(repo, o)?;
    let mut m = fetched.manifest;
    // the game reads these archives itself: a perfect tree is no use if they are not intact
    let mounted = retail_state.mounted(&m.mounted_retail);
    retail_state.check_mounted(&mounted)?;
    let retail = retail_state.index;
    let store = Store::open(o.work)?;

    let stats = Stats::default();
    let from_store = AtomicUsize::new(0);
    let resolver = Resolver { repo, retail: &retail, retail_root: o.retail_root, store: &store, nodes: m.entries.iter().chain(&m.aux).map(|e| (e.hash.as_str(), e)).collect(), stats: &stats };
    let skipped: Vec<String> = m.entries.iter().filter(|e| retail.may_lack(&e.path) && !resolver.can_build(&e.hash)).map(|e| e.path.clone()).collect();
    // same content at several paths is built once
    let mut seen: HashSet<&str> = HashSet::new();
    let unique: Vec<&Node> = m.entries.iter().filter(|e| !skipped.contains(&e.path) && seen.insert(&e.hash)).collect();
    unique.par_iter().try_for_each(|e| -> Result<()> {
        if store.check_and_touch(&e.hash, e.size)? {
            from_store.fetch_add(1, Relaxed);
            return Ok(());
        }
        // only the final result is stored; intermediate chain contents stay in memory
        let out = resolver.produce(&e.hash, &e.path)?;
        store.put(&e.hash, &out)
    })?;

    m.entries.retain(|e| !skipped.contains(&e.path));
    // as spelled on disk: the names in the manifest are lowercase
    let archives = mounted.iter().filter_map(|a| retail.archive_files.get(a)).map(|f| o.retail_root.join(f)).collect();
    let tree = trees::build(&m, archives, o.channel, &store, o.work, o.retail_root)?;
    let c = trees::cleanup(o.work, &store, o.channel, version, o.keep_trees, o.cache_limit)?;
    let r = InstallReport {
        channel: o.channel.to_string(),
        version,
        entries: m.entries.len(),
        skipped,
        from_store: from_store.into_inner(),
        copied: stats.copied.into_inner(),
        downloaded: stats.downloaded.into_inner(),
        download_bytes: stats.download_bytes.into_inner(),
        hops: stats.hops.into_inner(),
        tree,
        evicted: (c.evicted_files, c.evicted_bytes),
        trees_pruned: c.trees_removed,
        store_bytes: c.store_bytes,
        sequence,
        manifest_via: fetched.via,
        manifest_bytes: fetched.bytes,
        seconds: t0.elapsed().as_secs_f64(),
    };
    Ok(r)
}

/// The manifest of the requested (or newest) version, verified against the signed channel index
/// (unless insecure). Returns it with the verified sequence and the version.
fn fetch_manifest(repo: &Repo, o: &InstallOptions) -> Result<(manifest::Fetched, Option<u64>, u32)> {
    let newest = |vs: &mut dyn Iterator<Item = u32>| vs.max().ok_or_else(|| anyhow::anyhow!("channel '{}' lists no versions", o.channel));
    match o.root_key {
        Some(pk) => {
            let idx = sign::verify_index(repo, pk, o.work, o.channel)?;
            log::info!("signature ok: repo '{}', channel '{}', index sequence {}", idx.repo_id, idx.channel, idx.sequence);
            let v = match o.version {
                Some(v) => v,
                None => newest(&mut idx.versions.keys().filter_map(|k| k.parse().ok()))?,
            };
            Ok((manifest::fetch_signed(repo, &idx, o.work, o.channel, v)?, Some(idx.sequence), v))
        }
        None => {
            log::warn!("--insecure: the repository is not verified");
            let v = match o.version {
                Some(v) => v,
                None => {
                    let list: Vec<u32> = serde_json::from_slice(&repo.get(&index_key(o.channel), MAX_CONTENT)?).context("unsigned channel index")?;
                    newest(&mut list.into_iter())?
                }
            };
            Ok((manifest::fetch_insecure(repo, o.channel, v)?, None, v))
        }
    }
}

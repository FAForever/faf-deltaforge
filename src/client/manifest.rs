//! Getting the manifest of a version, as cheaply as possible and verified against the signed index.
//!
//! The client keeps the manifests it has verified (`<work>/manifests/<v>.json`). For an update it walks
//! the index's delta chain back from the target to the newest manifest it holds and applies the deltas
//! (each step checked against the signed hash); otherwise it fetches the packed manifest, and as a last
//! resort the plain one. Every fetch is capped at the size the signed index states.
use anyhow::{anyhow, bail, Context, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::codec::zstd_decode;
use crate::repo::format::{Manifest, MAX_CONTENT};
use crate::repo::sign::{sha_hex, IndexEntry, IndexPayload};
use crate::repo::Repo;
use crate::util::{content_hash, hash_hex, write_atomic};

/// Verified manifests kept for future deltas.
const KEEP: usize = 8;

/// How the manifest was obtained (for the install report).
#[derive(Debug, Clone, PartialEq)]
pub enum Via {
    /// already held (reinstall)
    Cached,
    /// `steps` deltas applied to the held manifest of `from`
    Delta { from: u32, steps: usize },
    Packed,
    Plain,
}

pub struct Fetched {
    pub manifest: Manifest,
    pub via: Via,
    pub bytes: u64,
}

fn cache_dir(work: &Path) -> PathBuf {
    work.join("manifests")
}

/// The held manifest of `v` if it still matches the index entry.
fn held(work: &Path, v: &str, e: &IndexEntry) -> Option<Vec<u8>> {
    let b = std::fs::read(cache_dir(work).join(format!("{v}.json"))).ok()?;
    (b.len() as u64 == e.size && sha_hex(&b) == e.sha256).then_some(b)
}

fn get_blob(repo: &Repo, blob: &str, size: u64) -> Result<Vec<u8>> {
    let b = repo.get(&format!("blobs/{}", hash_hex(blob)), size).with_context(|| format!("blob {blob}"))?;
    if content_hash(&b) != blob {
        bail!("blob {blob} corrupt");
    }
    Ok(b)
}

fn check(b: &[u8], v: &str, e: &IndexEntry) -> Result<()> {
    if b.len() as u64 != e.size || sha_hex(b) != e.sha256 {
        bail!("manifest {v}.json does not match the signed index (tampered or stale)");
    }
    Ok(())
}

/// Signed path: cheapest of held / delta chain / packed / plain, verified at every step.
pub fn fetch_signed(repo: &Repo, idx: &IndexPayload, work: &Path, version: u32) -> Result<Fetched> {
    let v = version.to_string();
    let target = idx.versions.get(&v).ok_or_else(|| anyhow!("version {v} is not listed in the signed index"))?;
    if target.size > MAX_CONTENT {
        bail!("manifest {v} is {} bytes, over the limit", target.size);
    }
    let (bytes, via, cost) = if let Some(b) = held(work, &v, target) {
        (b, Via::Cached, 0)
    } else {
        let full_cost = target.packed.as_ref().map_or(target.size, |p| p.size);
        match delta_chain(idx, work, &v, full_cost) {
            Some((from, base, chain, cost)) => {
                let mut cur = base;
                for step in chain.iter().rev() {
                    let e = &idx.versions[step];
                    let d = e.delta.as_ref().expect("chain steps have deltas");
                    cur = zstd_decode(&get_blob(repo, &d.blob, d.size)?, Some(&cur), e.size as usize).with_context(|| format!("manifest delta {} -> {step}", d.from))?;
                    check(&cur, step, e)?;
                }
                (cur, Via::Delta { from, steps: chain.len() }, cost)
            }
            None => match &target.packed {
                Some(p) => (zstd_decode(&get_blob(repo, &p.blob, p.size)?, None, target.size as usize)?, Via::Packed, p.size),
                None => (repo.get(&format!("manifests/{v}.json"), target.size).with_context(|| format!("version {v} is not published in {}", repo.describe()))?, Via::Plain, target.size),
            },
        }
    };
    check(&bytes, &v, target)?;
    remember(work, &v, &bytes)?;
    Ok(Fetched { manifest: parse(&bytes, version)?, via, bytes: cost })
}

/// Delta steps from the newest held manifest older than `v` up to `v`, if their total is below `limit`:
/// (held version, its bytes, steps newest first, total bytes).
fn delta_chain(idx: &IndexPayload, work: &Path, v: &str, limit: u64) -> Option<(u32, Vec<u8>, Vec<String>, u64)> {
    let (mut cur, mut chain, mut cost) = (v.to_string(), vec![], 0u64);
    for _ in 0..idx.versions.len() {
        let d = idx.versions.get(&cur)?.delta.as_ref()?;
        chain.push(cur.clone());
        cost += d.size;
        if cost >= limit {
            return None;
        }
        if let Some(b) = idx.versions.get(&d.from).and_then(|e| held(work, &d.from, e)) {
            return Some((d.from.parse().ok()?, b, chain, cost));
        }
        cur = d.from.clone();
    }
    None
}

/// Unsigned path (`--insecure`): the plain manifest, capped at the content limit.
pub fn fetch_insecure(repo: &Repo, version: u32) -> Result<Fetched> {
    let b = repo.get(&format!("manifests/{version}.json"), MAX_CONTENT).with_context(|| format!("version {version} is not published in {}", repo.describe()))?;
    let bytes = b.len() as u64;
    Ok(Fetched { manifest: parse(&b, version)?, via: Via::Plain, bytes })
}

fn parse(b: &[u8], version: u32) -> Result<Manifest> {
    let m: Manifest = serde_json::from_slice(b).with_context(|| format!("manifest {version}.json"))?;
    if m.version != version {
        bail!("manifest says version {} but {version} was requested", m.version);
    }
    m.validate().with_context(|| format!("manifest {version}.json rejected"))?;
    Ok(m)
}

/// Keep a verified manifest for later deltas; only the newest [`KEEP`] versions are kept.
fn remember(work: &Path, v: &str, b: &[u8]) -> Result<()> {
    let d = cache_dir(work);
    std::fs::create_dir_all(&d)?;
    write_atomic(&d.join(format!("{v}.json")), b)?;
    let mut held: BTreeMap<u32, PathBuf> = BTreeMap::new();
    for f in std::fs::read_dir(&d)? {
        let p = f?.path();
        if let Some(n) = p.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".json")).and_then(|n| n.parse().ok()) {
            held.insert(n, p);
        }
    }
    let n = held.len();
    for (_, p) in held.into_iter().take(n.saturating_sub(KEEP)) {
        std::fs::remove_file(p)?;
    }
    Ok(())
}

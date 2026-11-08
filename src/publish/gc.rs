//! Server-side garbage collection: remove objects no channel references any more (builds dropped by
//! retention, superseded packed/delta manifests, blobs of earlier publish settings, aborted uploads).
//!
//! 1. **Mark.** Read every `channels/<c>/index.json` and every manifest it lists (checked against the
//!    signed hash). Live: `keys.json`, `gc-state.json`, the indexes, the manifests, their packed and delta
//!    blobs, and every recipe blob of every entry and aux node. Blobs are shared, so all channels are
//!    marked together. Any unreadable or mismatching index or manifest aborts before anything is deleted.
//! 2. **Sweep with a grace period.** Objects under `blobs/` and `channels/` that are not live are
//!    unreferenced. `gc-state.json` records when each was first seen unreferenced; one that is live again
//!    drops out. With `delete`, objects unreferenced for at least the grace period are deleted. The grace
//!    period protects clients that fetched an index just before a build was dropped, and blobs a running
//!    publish has uploaded before its index. Other keys (outside the repository's namespaces) are never
//!    touched.
//! 3. **Check.** Live objects that do not exist, or whose size differs from what the index or a manifest
//!    states, make the repository incomplete; `gc` then refuses to delete.
//!
//! `publish`, `push` and `gc` on one repository must not run at the same time.
use anyhow::{anyhow, bail, Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

use crate::codec::zstd_decode;
use crate::repo::format::{index_key, manifest_key, valid_channel, Manifest, GC_STATE, MAX_CONTENT};
use crate::repo::sign::{now, sha_hex, Envelope, IndexEntry, IndexPayload, MAX_META};
use crate::repo::Repo;
use crate::util::{content_hash, hash_hex, mb};

#[derive(Clone, Debug)]
pub struct GcConfig {
    /// delete objects unreferenced for at least `grace_secs` (otherwise only report)
    pub delete: bool,
    pub grace_secs: u64,
}

impl Default for GcConfig {
    fn default() -> Self {
        GcConfig { delete: false, grace_secs: 24 * 3600 }
    }
}

#[derive(Debug, Default)]
pub struct GcReport {
    pub channels: Vec<String>,
    /// objects in the repository and their total size
    pub objects: usize,
    pub bytes: u64,
    /// objects the channels reference
    pub live: usize,
    /// objects under blobs/ and channels/ that nothing references
    pub unreferenced: usize,
    pub unreferenced_bytes: u64,
    /// unreferenced objects still inside the grace period (or all due ones, without `delete`)
    pub waiting: usize,
    pub deleted: usize,
    pub deleted_bytes: u64,
    /// objects outside blobs/ and channels/ that nothing references (never touched)
    pub foreign: Vec<String>,
    /// referenced objects that do not exist
    pub missing: Vec<String>,
    /// referenced objects whose size differs from what the index or a manifest states
    pub wrong_size: Vec<String>,
    /// whether this run deleted (otherwise a dry run)
    pub deleting: bool,
    /// unreferenced objects past the grace period
    pub due: usize,
}

impl std::fmt::Display for GcReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let waiting = if self.deleting { "within the grace period".to_string() } else { format!("not deleted (dry run; {} past the grace period)", self.due) };
        write!(
            f,
            "gc: {} live, {} unreferenced ({:.1} MB): {} deleted ({:.1} MB), {} {waiting}; {} foreign objects left alone; {} missing, {} with a wrong size",
            self.live,
            self.unreferenced,
            mb(self.unreferenced_bytes),
            self.deleted,
            mb(self.deleted_bytes),
            self.waiting,
            self.foreign.len(),
            self.missing.len(),
            self.wrong_size.len()
        )?;
        for m in self.missing.iter().chain(&self.wrong_size).take(10) {
            write!(f, "\n  incomplete: {m}")?;
        }
        Ok(())
    }
}

impl GcReport {
    /// Every referenced object exists with the stated size.
    pub fn complete(&self) -> bool {
        self.missing.is_empty() && self.wrong_size.is_empty()
    }
}

/// `gc-state.json`
#[derive(Serialize, Deserialize, Default)]
struct State {
    format: u32,
    /// object key -> unix time it was first seen unreferenced
    unreferenced_since: BTreeMap<String, u64>,
}

/// Live object -> the size the index or a manifest states for it (None: not stated).
type Live = HashMap<String, Option<u64>>;

pub fn gc(repo: &Repo, cfg: &GcConfig) -> Result<GcReport> {
    let t = now();
    let listing: HashMap<String, u64> = repo.list("")?.into_iter().collect();
    let mut r = GcReport { objects: listing.len(), bytes: listing.values().sum(), ..GcReport::default() };
    r.channels = listing.keys().filter_map(|k| k.strip_prefix("channels/")?.strip_suffix("/index.json").filter(|c| valid_channel(c)).map(String::from)).collect();
    r.channels.sort();
    log::info!("gc {}: {} objects ({:.1} MB), channels: {}", repo.describe(), r.objects, mb(r.bytes), if r.channels.is_empty() { "none".into() } else { r.channels.join(", ") });

    // 1. mark (fails closed)
    let mut live: Live = HashMap::new();
    for c in &r.channels {
        mark_channel(repo, c, &mut live).with_context(|| format!("gc: cannot mark channel '{c}'; nothing was deleted"))?;
    }
    for k in ["keys.json", GC_STATE] {
        if listing.contains_key(k) {
            live.insert(k.into(), None);
        }
    }
    r.live = live.len();
    for (k, want) in &live {
        match (listing.get(k), want) {
            (None, _) => r.missing.push(k.clone()),
            (Some(have), Some(w)) if have != w => r.wrong_size.push(format!("{k}: {have} bytes, expected {w}")),
            _ => {}
        }
    }
    r.missing.sort();
    r.wrong_size.sort();

    // 2. sweep
    let mut unref: Vec<(&String, u64)> = vec![];
    for (k, &size) in &listing {
        if live.contains_key(k) {
            continue;
        }
        if k.starts_with("blobs/") || k.starts_with("channels/") {
            unref.push((k, size));
        } else {
            r.foreign.push(k.clone());
        }
    }
    r.foreign.sort();
    r.unreferenced = unref.len();
    r.unreferenced_bytes = unref.iter().map(|u| u.1).sum();
    let old = load_state(repo)?;
    let mut state = State { format: 1, unreferenced_since: BTreeMap::new() };
    let mut due: Vec<(&String, u64)> = vec![];
    for (k, size) in unref {
        let since = old.unreferenced_since.get(k).copied().unwrap_or(t);
        if t.saturating_sub(since) >= cfg.grace_secs {
            due.push((k, size));
        }
        state.unreferenced_since.insert(k.clone(), since);
    }
    r.waiting = r.unreferenced;
    if cfg.delete {
        if !r.complete() {
            bail!("gc: repository incomplete ({} missing, {} with a wrong size, e.g. {}); fix it (publish / push again) before deleting anything", r.missing.len(), r.wrong_size.len(), r.missing.first().or(r.wrong_size.first()).map(String::as_str).unwrap_or(""));
        }
        due.par_iter().try_for_each(|(k, _)| repo.delete(k))?;
        for (k, size) in &due {
            state.unreferenced_since.remove(*k);
            r.deleted += 1;
            r.deleted_bytes += size;
        }
        r.waiting -= r.deleted;
        repo.put(GC_STATE, &serde_json::to_vec_pretty(&state)?)?;
    }
    r.deleting = cfg.delete;
    r.due = due.len();
    Ok(r)
}

fn load_state(repo: &Repo) -> Result<State> {
    match repo.get(GC_STATE, MAX_META) {
        Ok(b) => Ok(serde_json::from_slice(&b).unwrap_or_else(|e| {
            // starting over only delays deletions, it never deletes earlier
            log::warn!("{GC_STATE} unreadable ({e}); grace periods start again");
            State::default()
        })),
        Err(e) if e.is::<crate::repo::transport::NotFound>() => Ok(State::default()),
        Err(e) => Err(e),
    }
}

/// Mark one channel: its index, manifests, packed/delta blobs, recipe blobs.
fn mark_channel(repo: &Repo, c: &str, live: &mut Live) -> Result<()> {
    let ik = index_key(c);
    let b = repo.get(&ik, MAX_META)?;
    let versions: Vec<(String, Option<IndexEntry>)> = match serde_json::from_slice::<Envelope>(&b) {
        Ok(env) => {
            let p: IndexPayload = serde_json::from_str(&env.payload).with_context(|| format!("{ik}: unreadable payload"))?;
            if p.channel != c {
                bail!("{ik} says channel '{}'", p.channel);
            }
            p.versions.into_iter().map(|(v, e)| (v, Some(e))).collect()
        }
        // unsigned (development) index: a plain version list
        Err(_) => serde_json::from_slice::<Vec<u32>>(&b).with_context(|| format!("{ik}: neither a signed index nor a version list"))?.into_iter().map(|v| (v.to_string(), None)).collect(),
    };
    live.insert(ik, None);
    let marked: Vec<Vec<(String, Option<u64>)>> = versions.par_iter().map(|(v, e)| mark_version(repo, c, v, e.as_ref()).with_context(|| format!("{c} version {v}"))).collect::<Result<_>>()?;
    for (k, size) in marked.into_iter().flatten() {
        live.insert(k, size);
    }
    Ok(())
}

fn blob_key(h: &str) -> String {
    format!("blobs/{}", hash_hex(h))
}

/// Live objects of one listed version. Reads the packed manifest if there is one (4x smaller), else the
/// plain one; either must match the signed hash.
fn mark_version(repo: &Repo, c: &str, v: &str, e: Option<&IndexEntry>) -> Result<Vec<(String, Option<u64>)>> {
    let mk = manifest_key(c, v);
    let mut out = vec![(mk.clone(), e.map(|e| e.size))];
    let plain = || repo.get(&mk, e.map_or(MAX_CONTENT, |e| e.size));
    let bytes = match e {
        Some(e) => {
            out.extend(e.packed.iter().map(|p| (blob_key(&p.blob), Some(p.size))));
            out.extend(e.delta.iter().map(|d| (blob_key(&d.blob), Some(d.size))));
            let from_packed = e.packed.as_ref().and_then(|p| {
                let z = repo.get(&blob_key(&p.blob), p.size).ok().filter(|z| content_hash(z) == p.blob)?;
                zstd_decode(&z, None, e.size as usize).ok()
            });
            let b = match from_packed {
                Some(b) => b,
                None => plain()?,
            };
            if b.len() as u64 != e.size || sha_hex(&b) != e.sha256 {
                bail!("{mk} does not match the index");
            }
            b
        }
        None => plain()?,
    };
    let m: Manifest = serde_json::from_slice(&bytes).with_context(|| format!("{mk}: unreadable"))?;
    for n in m.entries.iter().chain(&m.aux) {
        for rc in &n.recipes {
            if let Some(b) = &rc.blob {
                if !crate::util::is_content_hash(b) {
                    return Err(anyhow!("{mk}: bad blob hash {b:?}"));
                }
                out.push((blob_key(b), Some(rc.blob_size)));
            }
        }
    }
    Ok(out)
}

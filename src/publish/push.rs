//! Upload a local repository directory to another repository (s3:// or a directory).
use anyhow::{bail, Result};
use rayon::prelude::*;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

use crate::repo::Repo;
use crate::util::{is_content_hash, mb};

#[derive(Debug, Default)]
pub struct PushReport {
    pub uploaded: usize,
    pub skipped: usize,
    pub bytes: u64,
}

/// Blobs first (skipping those already there), then manifests, keys.json, and index.json last, so a
/// reader never sees an index whose manifests or blobs are missing.
pub fn push(from: &Path, to: &Repo) -> Result<PushReport> {
    if !from.join("index.json").exists() {
        bail!("{}: no index.json, nothing published yet", from.display());
    }
    let files = |d: &str, keep: &dyn Fn(&str) -> bool| -> Result<Vec<(String, PathBuf)>> {
        let mut v = vec![];
        for e in std::fs::read_dir(from.join(d))? {
            let p = e?.path();
            let name = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
            // temporary files of an interrupted publish start with '.'
            if p.is_file() && !name.starts_with('.') && keep(&name) {
                v.push((format!("{d}/{name}"), p));
            }
        }
        Ok(v)
    };
    let blobs = files("blobs", &|n| is_content_hash(&format!("sha256:{n}")))?;
    let (up, skip, bytes) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicU64::new(0));
    eprintln!("pushing {} blobs to {} ...", blobs.len(), to.describe());
    blobs.par_iter().try_for_each(|(key, p)| -> Result<()> {
        if to.exists(key)? {
            skip.fetch_add(1, Relaxed);
            return Ok(());
        }
        let data = std::fs::read(p)?;
        to.put(key, &data)?;
        bytes.fetch_add(data.len() as u64, Relaxed);
        up.fetch_add(1, Relaxed);
        Ok(())
    })?;
    for (key, p) in files("manifests", &|n| n.ends_with(".json"))? {
        to.put(&key, &std::fs::read(&p)?)?;
    }
    if from.join("keys.json").exists() {
        to.put("keys.json", &std::fs::read(from.join("keys.json"))?)?;
    }
    to.put("index.json", &std::fs::read(from.join("index.json"))?)?;
    let r = PushReport { uploaded: up.into_inner(), skipped: skip.into_inner(), bytes: bytes.into_inner() };
    println!("pushed {} blobs ({:.1} MB), {} already present", r.uploaded, mb(r.bytes), r.skipped);
    Ok(r)
}

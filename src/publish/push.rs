//! Upload a local repository directory to another repository (s3:// or a directory).
use anyhow::{bail, Result};
use rayon::prelude::*;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

use crate::repo::format::{channel_dir, index_key, valid_channel};
use crate::repo::Repo;
use crate::util::{is_content_hash, mb};

#[derive(Debug, Default)]
pub struct PushReport {
    pub channels: Vec<String>,
    pub uploaded: usize,
    pub skipped: usize,
    pub bytes: u64,
}

impl std::fmt::Display for PushReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "pushed {} blobs ({:.1} MB), {} already present; channels: {}", self.uploaded, mb(self.bytes), self.skipped, self.channels.join(", "))
    }
}

/// Blobs first (skipping those already there), then every channel's manifests, keys.json, and the channel
/// indexes last, so a reader never sees an index whose manifests or blobs are missing. Never deletes:
/// what retention dropped stays until [`super::gc`] removes it.
pub fn push(from: &Path, to: &Repo) -> Result<PushReport> {
    let channels = channels(from)?;
    if channels.is_empty() {
        bail!("{}: no channel index (channels/<c>/index.json), nothing published yet", from.display());
    }
    let files = |d: &str, keep: &dyn Fn(&str) -> bool| -> Result<Vec<(String, PathBuf)>> {
        let mut v = vec![];
        if !from.join(d).exists() {
            return Ok(v);
        }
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
    log::info!("pushing {} blobs to {} ...", blobs.len(), to.describe());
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
    for c in &channels {
        for (key, p) in files(&format!("{}/manifests", channel_dir(c)), &|n| n.ends_with(".json"))? {
            to.put(&key, &std::fs::read(&p)?)?;
        }
    }
    if from.join("keys.json").exists() {
        to.put("keys.json", &std::fs::read(from.join("keys.json"))?)?;
    }
    for c in &channels {
        to.put(&index_key(c), &std::fs::read(from.join(index_key(c)))?)?;
    }
    Ok(PushReport { channels, uploaded: up.into_inner(), skipped: skip.into_inner(), bytes: bytes.into_inner() })
}

/// Channels of a local repository directory that have an index.
pub fn channels(repo: &Path) -> Result<Vec<String>> {
    let d = repo.join("channels");
    let mut out = vec![];
    if d.exists() {
        for e in std::fs::read_dir(d)? {
            let name = e?.file_name().to_string_lossy().into_owned();
            if valid_channel(&name) && repo.join(index_key(&name)).exists() {
                out.push(name);
            }
        }
    }
    out.sort();
    Ok(out)
}

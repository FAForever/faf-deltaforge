//! Stage 6 of publish: the channel's index. It lists every manifest of the channel (earlier runs included) and,
//! when signed, cheaper ways to fetch each: the manifest as a zstd frame (`packed`, ~4x smaller) and as
//! a zstd patch against the previous version's manifest (`delta`, ~300x smaller for adjacent
//! versions). Both are ordinary blobs, so `push` uploads them and any static host serves them.
use anyhow::{Context, Result};
use ed25519_dalek::SigningKey;
use rayon::prelude::*;
use std::collections::BTreeMap;
use std::path::Path;

use super::{Blobs, SignConfig};
use crate::codec::zstd_encode;
use crate::repo::format::{index_key, manifest_key};
use crate::repo::sign::{self, BlobRef, DeltaRef, IndexEntry};
use crate::util::{hash_hex, write_atomic};

/// zstd level for manifests (they are small and fetched by every client)
const LEVEL: i32 = 19;

/// Write the channel's index.json; returns how many versions it lists.
pub(super) fn write_index(repo: &Path, channel: &str, blobs: &Blobs, signer: Option<&SigningKey>, sc: &SignConfig) -> Result<usize> {
    let mut listed = sign::manifest_entries(repo, channel)?;
    let n = listed.len();
    match signer {
        Some(sk) => {
            pack_manifests(repo, channel, blobs, &mut listed)?;
            let p = sign::make_index(repo, channel, sk, &sc.repo_id, sc.valid_days, listed)?;
            log::info!("signed {}: repo '{}', sequence {}, {} versions, valid {} days", index_key(channel), p.repo_id, p.sequence, p.versions.len(), sc.valid_days);
        }
        None => {
            // development only: clients with --insecure read manifests/<v>.json directly
            let mut vs: Vec<u32> = listed.keys().filter_map(|k| k.parse().ok()).collect();
            vs.sort();
            write_atomic(&repo.join(index_key(channel)), &serde_json::to_vec(&vs)?)?;
            log::warn!("{} is UNSIGNED (no --sign-key); clients need --insecure", index_key(channel));
        }
    }
    Ok(n)
}

/// Give every version a packed manifest and a delta from its predecessor (numeric order). Blobs of the
/// previous index are reused when the manifests involved did not change.
fn pack_manifests(repo: &Path, channel: &str, blobs: &Blobs, listed: &mut BTreeMap<String, IndexEntry>) -> Result<()> {
    let old = sign::read_index(repo, channel).map(|p| p.versions).unwrap_or_default();
    let mut vs: Vec<u32> = listed.keys().filter_map(|k| k.parse().ok()).collect();
    vs.sort();
    let unchanged = |v: &str| old.get(v).is_some_and(|o| o.sha256 == listed[v].sha256);
    let have_blob = |h: &str| repo.join("blobs").join(hash_hex(h)).exists();
    let read = |v: &str| std::fs::read(repo.join(manifest_key(channel, v))).with_context(|| format!("manifest {channel}/{v}"));
    let packed: Vec<(String, BlobRef, Option<DeltaRef>)> = vs
        .par_iter()
        .enumerate()
        .map(|(i, v)| -> Result<_> {
            let v = v.to_string();
            let prev = i.checked_sub(1).map(|j| vs[j].to_string());
            let reuse_packed = old.get(&v).filter(|_| unchanged(&v)).and_then(|o| o.packed.clone()).filter(|b| have_blob(&b.blob));
            let packed = match reuse_packed {
                Some(b) => b,
                None => {
                    let z = zstd_encode(&read(&v)?, None, LEVEL)?;
                    BlobRef { blob: blobs.put(&z)?, size: z.len() as u64 }
                }
            };
            let delta = match prev {
                None => None,
                Some(p) => {
                    let reuse = old.get(&v).filter(|_| unchanged(&v) && unchanged(&p)).and_then(|o| o.delta.clone()).filter(|d| d.from == p && have_blob(&d.blob));
                    Some(match reuse {
                        Some(d) => d,
                        None => {
                            let z = zstd_encode(&read(&v)?, Some(&read(&p)?), LEVEL)?;
                            DeltaRef { from: p, blob: blobs.put(&z)?, size: z.len() as u64 }
                        }
                    })
                }
            };
            Ok((v, packed, delta))
        })
        .collect::<Result<_>>()?;
    for (v, p, d) in packed {
        let e = listed.get_mut(&v).expect("listed");
        e.packed = Some(p);
        e.delta = d;
    }
    Ok(())
}

//! Retail-content detection ("leak" measurement): which bytes of a file also occur in retail content.
//!
//! Every 64-byte window gets a rolling hash; a window is *sampled* if its mixed hash has the low bits
//! of `mdiv` zero (1 in `mdiv` windows) and it is not near-uniform (runs of one byte are everywhere).
//! The [`Index`] holds the sampled windows of all retail content of all editions. A file's hits are its
//! sampled windows found in the index; [`covered`] turns hit positions into bytes. Because of sampling
//! this is a lower bound: only shared runs of about 64 + `mdiv` bytes or more are reliably detected.
//!
//! Used by the publish compliance gate and by the `compliance`, `final-check`, `exe`, `exe-leak`
//! analyses.
use anyhow::Result;
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

use crate::legacy::retail::Entry;

const W: usize = 64;

pub fn check_mdiv(mdiv: u64) -> Result<()> {
    if mdiv == 0 || !mdiv.is_power_of_two() {
        anyhow::bail!("window sampling divisor must be a power of two, got {mdiv}");
    }
    Ok(())
}

/// Calls f(pos, mixed_hash) for every selected, non-uniform 64-byte window (pos = window start).
pub fn windows(mut r: impl Read, mask: u64, f: &mut impl FnMut(u64, u64)) -> Result<()> {
    const B: u64 = 0x100000001b3;
    let mut pw = 1u64; // B^W
    for _ in 0..W {
        pw = pw.wrapping_mul(B);
    }
    let mut ring = [0u8; W];
    let mut eqr = [false; W];
    let (mut h, mut eqc, mut pos) = (0u64, 0u32, 0u64);
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let k = r.read(&mut buf)?;
        if k == 0 {
            break;
        }
        for &b in &buf[..k] {
            let i = (pos % W as u64) as usize;
            let out = ring[i];
            h = h.wrapping_mul(B).wrapping_add(b as u64 + 1).wrapping_sub(if pos >= W as u64 { (out as u64 + 1).wrapping_mul(pw) } else { 0 });
            let eq = pos > 0 && ring[(i + W - 1) % W] == b;
            // eq flags of the last 63 pairs: remove the flag leaving the window
            if eqr[i] {
                eqc -= 1;
            }
            eqr[i] = eq;
            if eq {
                eqc += 1;
            }
            ring[i] = b;
            if pos >= W as u64 - 1 {
                let m = (h ^ (h >> 29)).wrapping_mul(0x9E3779B97F4A7C15);
                // eqc covers 64 pairs; the one in slot (i+1)%W straddles the window start (byte before the
                // window, first byte), so leave it out: sampling must depend on the window's content only
                let inner = eqc - eqr[(i + 1) % W] as u32;
                if (m >> 32) & mask == 0 && inner < 56 {
                    f(pos + 1 - W as u64, m);
                }
            }
            pos += 1;
        }
    }
    Ok(())
}

fn open_entry<'a>(z: &'a mut zip::ZipArchive<BufReader<File>>, name: &str) -> Result<zip::read::ZipFile<'a, BufReader<File>>> {
    Ok(z.by_name(name)?)
}

pub fn covered(pos: &[u64]) -> u64 {
    let (mut tot, mut end) = (0u64, 0u64);
    for &p in pos {
        let e = p + W as u64;
        tot += e - p.max(end);
        end = e;
    }
    tot
}

pub struct Edition {
    pub root: PathBuf,
    pub by_path: HashMap<String, Vec<(String, String)>>, // lowercase entry path -> (file, entry)
}

fn load_edition(root: &Path, jsonl: &Path) -> Result<Edition> {
    let mut by_path: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for l in std::io::BufRead::lines(BufReader::new(File::open(jsonl)?)) {
        let e: Entry = serde_json::from_str(&l?)?;
        if let Some(en) = &e.entry {
            by_path.entry(en.to_lowercase()).or_default().push((e.file.clone(), en.clone()));
        }
    }
    Ok(Edition { root: root.to_path_buf(), by_path })
}

pub fn source_set(ed: &Edition, path: &str, mask: u64) -> Result<HashSet<u64>> {
    let mut s = HashSet::new();
    for (file, entry) in ed.by_path.get(path).map(|v| v.as_slice()).unwrap_or(&[]) {
        let mut z = zip::ZipArchive::new(BufReader::new(File::open(ed.root.join(file))?))?;
        windows(open_entry(&mut z, entry)?, mask, &mut |_, m| {
            s.insert(m);
        })?;
    }
    Ok(s)
}

/// A retail content a window comes from: (edition, file, archive entry or None for a loose file).
pub type Source = (usize, String, Option<String>);

/// Sampled windows of all retail content. `keys` is sorted; a key repeats at most once per edition,
/// `ids[i]` is the source of `keys[i]` (index into `srcs`).
pub struct Index {
    pub keys: Vec<u64>,
    pub ids: Vec<u32>,
    pub srcs: Vec<Source>,
    pub editions: Vec<Edition>,
}

impl Index {
    /// Whether window `m` occurs in any retail content.
    pub fn contains(&self, m: u64) -> bool {
        self.keys.binary_search(&m).is_ok()
    }

    /// Where window `m` comes from, preferring edition `ed`.
    pub fn source(&self, m: u64, ed: usize) -> Option<&Source> {
        source_of(&self.keys, &self.ids, &self.srcs, m, ed).map(|i| &self.srcs[i as usize])
    }
}

/// Source id of window `m`, preferring edition `ed` (keys may repeat once per edition).
pub fn source_of(keys: &[u64], ids: &[u32], srcs: &[(usize, String, Option<String>)], m: u64, ed: usize) -> Option<u32> {
    let (lo, hi) = (keys.partition_point(|k| *k < m), keys.partition_point(|k| *k <= m));
    ids[lo..hi].iter().copied().find(|&i| srcs[i as usize].0 == ed).or_else(|| ids.get(lo).copied().filter(|_| lo < hi))
}

pub fn build_index(baselines: &[PathBuf], roots: &[PathBuf], mdiv: u64) -> Result<Index> {
    check_mdiv(mdiv)?;
    if roots.len() != baselines.len() {
        anyhow::bail!("{} roots for {} baselines; give one root per baseline, same order", roots.len(), baselines.len());
    }
    let mask = mdiv - 1;
    let mut items: HashMap<String, (usize, String, Option<String>)> = HashMap::new(); // hash -> (edition, file, entry)
    let mut editions = vec![];
    for (i, (root, jl)) in roots.iter().zip(baselines).enumerate() {
        for l in std::io::BufRead::lines(BufReader::new(File::open(jl)?)) {
            let e: Entry = serde_json::from_str(&l?)?;
            items.entry(e.hash.clone()).or_insert((i, e.file.clone(), e.entry.clone()));
        }
        editions.push(load_edition(root, jl)?);
    }
    let mut groups: BTreeMap<(usize, String), Vec<Option<String>>> = BTreeMap::new();
    for (_, (ed, file, entry)) in items {
        groups.entry((ed, file)).or_default().push(entry);
    }
    let groups: Vec<_> = groups.into_iter().collect();
    // source id = one baseline entry or loose file (first edition that has the content)
    let mut srcs: Vec<(usize, String, Option<String>)> = vec![];
    let mut base_id: Vec<Vec<u32>> = vec![]; // per group, per entry
    for ((ed, file), entries) in &groups {
        let mut ids = vec![];
        for e in entries {
            ids.push(srcs.len() as u32);
            srcs.push((*ed, file.clone(), e.clone()));
        }
        base_id.push(ids);
    }
    log::info!("indexing {} baseline files (window sampling 1/{mdiv}) ...", groups.len());
    let parts: Vec<Vec<(u64, u32)>> = groups
        .par_iter()
        .zip(base_id.par_iter())
        .map(|(((ed, file), entries), ids)| -> Result<Vec<(u64, u32)>> {
            let p = roots[*ed].join(file);
            let mut v = vec![];
            if entries.iter().all(|e| e.is_none()) {
                let id = ids[0];
                windows(BufReader::new(File::open(&p)?), mask, &mut |_, m| v.push((m, id)))?;
            } else {
                let mut z = zip::ZipArchive::new(BufReader::new(File::open(&p)?))?;
                for (e, id) in entries.iter().zip(ids) {
                    if let Some(e) = e {
                        windows(open_entry(&mut z, e)?, mask, &mut |_, m| v.push((m, *id)))?;
                    }
                }
            }
            Ok(v)
        })
        .collect::<Result<_>>()?;
    let mut pairs: Vec<(u64, u32)> = parts.into_iter().flatten().collect();
    pairs.par_sort_unstable();
    // one source per window AND edition: a window shared by both editions' (different) files must be
    // attributable to each edition's own file, otherwise dictionary repair cannot find GOG's copy
    pairs.dedup_by_key(|p| (p.0, srcs[p.1 as usize].0));
    let index: Vec<u64> = pairs.iter().map(|p| p.0).collect();
    let index_src: Vec<u32> = pairs.iter().map(|p| p.1).collect();
    drop(pairs);
    log::debug!("index: {} sampled windows ({:.1} GB)", index.len(), index.len() as f64 * 12e-9);

    Ok(Index { keys: index, ids: index_src, srcs, editions })
}

/// Positions of the windows of `data` that occur in retail content, with their keys.
pub fn hits(index: &Index, data: &[u8], mask: u64) -> Result<Vec<(u64, u64)>> {
    let mut v = vec![];
    windows(data, mask, &mut |p, m| {
        if index.contains(m) {
            v.push((p, m));
        }
    })?;
    Ok(v)
}

/// Keys of all sampled windows of `data` (what a dictionary provides).
pub fn window_set(data: &[u8], mask: u64) -> Result<HashSet<u64>> {
    let mut s = HashSet::new();
    windows(data, mask, &mut |_, m| {
        s.insert(m);
    })?;
    Ok(s)
}

/// Retail bytes among `hits` that `provided` does not contain (what a patch would carry as literals).
pub fn uncovered_bytes(hits: &[(u64, u64)], provided: &HashSet<u64>) -> u64 {
    covered(&hits.iter().filter(|(_, m)| !provided.contains(m)).map(|h| h.0).collect::<Vec<_>>())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(seed: u64, n: usize) -> Vec<u8> {
        let mut x = seed;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn covered_merges_overlapping_windows() {
        assert_eq!(covered(&[]), 0);
        assert_eq!(covered(&[0]), 64);
        assert_eq!(covered(&[0, 10]), 74);
        assert_eq!(covered(&[0, 100]), 128);
    }

    #[test]
    fn copied_run_is_detected_wherever_it_lands() {
        let retail = noise(1, 20_000);
        let mut target = noise(2, 5_000);
        target.extend_from_slice(&retail[7_000..9_000]); // a 2000-byte copied run
        target.extend(noise(3, 5_000));
        let (a, b) = (window_set(&retail, 7).unwrap(), window_set(&target, 7).unwrap());
        let shared = a.intersection(&b).count();
        assert!(shared > 100, "a 2 KB run must share many sampled windows at 1/8, got {shared}");
        assert!(window_set(&vec![0u8; 10_000], 0).unwrap().is_empty(), "uniform data is never sampled");
    }

    #[test]
    fn sampling_depends_on_window_content_only() {
        // a window with exactly 55 equal adjacent pairs inside (the threshold is 56): whether it is sampled
        // must not depend on the byte before it
        let mut w = vec![7u8; 56];
        w.extend(noise(9, 8));
        let kw = window_set(&w, 0).unwrap();
        assert_eq!(kw.len(), 1);
        let key = kw.iter().next().unwrap();
        for pred in [7u8, 8u8] {
            let mut x = vec![pred];
            x.extend_from_slice(&w);
            assert!(window_set(&x, 0).unwrap().contains(key), "predecessor {pred}");
        }
    }

    #[test]
    fn mdiv_must_be_power_of_two() {
        assert!(check_mdiv(32).is_ok());
        assert!(check_mdiv(0).is_err());
        assert!(check_mdiv(24).is_err());
    }
}

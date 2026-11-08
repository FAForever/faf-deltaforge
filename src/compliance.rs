//! Phase 3: compliance check. Index sampled 64-byte windows of all retail content (all
//! editions); then for every distinct FAF overlay content count windows that match retail
//! content which the client would NOT get from its own source file (i.e. would have to be
//! shipped as literals). Per edition. Detects runs >= ~64+M bytes (M = sampling divisor).
use anyhow::Result;
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use crate::faf::{build, Class, Item, Model};
use crate::inventory::Entry;

const W: usize = 64;

pub(crate) fn check_mdiv(mdiv: u64) -> Result<()> {
    if mdiv == 0 || !mdiv.is_power_of_two() {
        anyhow::bail!("window sampling divisor must be a power of two, got {mdiv}");
    }
    Ok(())
}

/// Calls f(pos, mixed_hash) for every selected, non-uniform 64-byte window (pos = window start).
pub(crate) fn windows(mut r: impl Read, mask: u64, f: &mut impl FnMut(u64, u64)) -> Result<()> {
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

pub(crate) fn covered(pos: &[u64]) -> u64 {
    let (mut tot, mut end) = (0u64, 0u64);
    for &p in pos {
        let e = p + W as u64;
        tot += e - p.max(end);
        end = e;
    }
    tot
}

pub(crate) struct Edition {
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

pub(crate) fn source_set(ed: &Edition, path: &str, mask: u64) -> Result<HashSet<u64>> {
    let mut s = HashSet::new();
    for (file, entry) in ed.by_path.get(path).map(|v| v.as_slice()).unwrap_or(&[]) {
        let mut z = zip::ZipArchive::new(BufReader::new(File::open(ed.root.join(file))?))?;
        windows(open_entry(&mut z, entry)?, mask, &mut |_, m| {
            s.insert(m);
        })?;
    }
    Ok(s)
}

pub(crate) struct Index {
    pub keys: Vec<u64>,
    pub ids: Vec<u32>,
    pub srcs: Vec<(usize, String, Option<String>)>,
    pub editions: Vec<Edition>,
}

/// Source id of window `m`, preferring edition `ed` (keys may repeat once per edition).
pub(crate) fn source_of(keys: &[u64], ids: &[u32], srcs: &[(usize, String, Option<String>)], m: u64, ed: usize) -> Option<u32> {
    let (lo, hi) = (keys.partition_point(|k| *k < m), keys.partition_point(|k| *k <= m));
    ids[lo..hi].iter().copied().find(|&i| srcs[i as usize].0 == ed).or_else(|| ids.get(lo).copied().filter(|_| lo < hi))
}

pub(crate) fn build_index(baselines: &[PathBuf], roots: &[PathBuf], mdiv: u64) -> Result<Index> {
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
    eprintln!("indexing {} baseline files (window sampling 1/{mdiv}) ...", groups.len());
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
    eprintln!("index: {} sampled windows ({:.1} GB)", index.len(), index.len() as f64 * 12e-9);

    Ok(Index { keys: index, ids: index_src, srcs, editions })
}

pub fn run(dir: &Path, files_csv: &Path, logical_csv: &Path, baselines: &[PathBuf], roots: &[PathBuf], out: &Path, mdiv: u64, min_cover: u64, min_windows: usize) -> Result<()> {
    check_mdiv(mdiv)?;
    let mask = mdiv - 1;
    let Index { keys: index, ids: index_src, srcs, editions } = build_index(baselines, roots, mdiv)?;

    // --- 2. distinct overlay contents
    let Model { rows, parts, id_names, .. } = build(dir, files_csv, logical_csv, baselines, false)?;
    let manifests = crate::manifest::resolve(&rows, &parts, &id_names);
    let mut seen: HashSet<(u32, (u32, u64))> = HashSet::new();
    let mut targets: Vec<(Item, usize, u32)> = vec![]; // item, part, first version
    for (v, items) in &manifests {
        for (it, ri) in items {
            if it.class != Class::Copy && seen.insert((it.path, (it.crc, it.size))) {
                targets.push((*it, *ri, *v));
            }
        }
    }
    eprintln!("checking {} distinct contents ...", targets.len());

    // --- 3. check
    struct Res {
        item: Item,
        ver: u32,
        win: Vec<usize>,
        cov: Vec<u64>,
        tally: Vec<(u32, usize)>, // source id, hit windows not provided by the first edition's own source
    }
    let res: Vec<Res> = targets
        .par_iter()
        .map(|(it, ri, ver)| -> Result<Res> {
            let path = &id_names[it.path as usize];
            let mut z = zip::ZipArchive::new(BufReader::new(File::open(dir.join(&rows[*ri].name))?))?;
            let mut hits: Vec<(u64, u64, u32)> = vec![];
            windows(z.by_index(it.zidx as usize)?, mask, &mut |p, m| {
                if let Some(id) = source_of(&index, &index_src, &srcs, m, 0) {
                    hits.push((p, m, id));
                }
            })?;
            let (mut win, mut cov) = (vec![], vec![]);
            let mut tally: HashMap<u32, usize> = HashMap::new();
            for (e, ed) in editions.iter().enumerate() {
                let src = if it.class == Class::Modified && !hits.is_empty() { source_set(ed, path, mask)? } else { HashSet::new() };
                let miss: Vec<&(u64, u64, u32)> = hits.iter().filter(|(_, m, _)| !src.contains(m)).collect();
                if e == 0 {
                    // candidate extra sources: only windows the own source does not already provide (a window
                    // of the own content may be credited to an identical copy in another archive)
                    for h in &miss {
                        *tally.entry(h.2).or_default() += 1;
                    }
                }
                win.push(miss.len());
                cov.push(covered(&miss.iter().map(|h| h.0).collect::<Vec<_>>()));
            }
            let mut tally: Vec<(u32, usize)> = tally.into_iter().collect();
            tally.sort_by_key(|t| (std::cmp::Reverse(t.1), t.0));
            Ok(Res { item: *it, ver: *ver, win, cov, tally })
        })
        .collect::<Result<_>>()?;

    // --- 4. report
    let mut w = BufWriter::new(File::create(out.join("compliance.csv"))?);
    writeln!(w, "path,class,size,first_version,steam_windows,steam_bytes,gog_windows,gog_bytes")?;
    let cls = |c: Class| if c == Class::New { "new" } else { "modified" };
    for r in &res {
        if r.cov.iter().any(|c| *c > 0) {
            writeln!(w, "{},{},{},{},{},{},{},{}", id_names[r.item.path as usize], cls(r.item.class), r.item.size, r.ver, r.win[0], r.cov[0], r.win[1], r.cov[1])?;
        }
    }
    drop(w);
    // derived_sources.csv: contents that need retail sources (best 3 by hit windows)
    let mut w = BufWriter::new(File::create(out.join("derived_sources.csv"))?);
    writeln!(w, "path,crc,size,class,sources")?;
    let (mut nd_new, mut nd_mod) = (0, 0);
    for r in &res {
        let path = &id_names[r.item.path as usize];
        let own = |id: u32| srcs[id as usize].2.as_ref().is_some_and(|e| e.to_lowercase() == *path);
        let extra: Vec<&(u32, usize)> = r.tally.iter().filter(|(id, n)| *n >= min_windows && !own(*id)).take(3).collect();
        let cover = r.cov[0].max(r.cov[1]);
        let derived_new = r.item.class == Class::New && cover >= min_cover && !extra.is_empty();
        let extra_mod = r.item.class == Class::Modified && !extra.is_empty() && cover >= min_cover;
        if derived_new || extra_mod {
            if derived_new { nd_new += 1 } else { nd_mod += 1 }
            let list: Vec<String> = extra.iter().map(|(id, n)| { let (ed, f, e) = &srcs[*id as usize]; format!("{ed}|{f}|{}|{n}", e.clone().unwrap_or_default()) }).collect();
            writeln!(w, "{path},{:08x},{},{},{}", r.item.crc, r.item.size, cls(r.item.class), list.join(";"))?;
        }
    }
    drop(w);
    println!("reclassified as derived: {nd_new} new-path contents; {nd_mod} modified contents gain extra sources (min {min_windows} windows, >= {min_cover} B covered)");
    let mb = |b: u64| b as f64 / 1048576.0;
    for class in [Class::New, Class::Modified] {
        let rs: Vec<&Res> = res.iter().filter(|r| r.item.class == class).collect();
        println!("\n== {} contents ({} checked, {:.0} MB) ==", cls(class), rs.len(), mb(rs.iter().map(|r| r.item.size).sum()));
        for (e, name) in ["steam", "gog"].iter().enumerate() {
            let hit = |t: u64| rs.iter().filter(|r| r.cov[e] >= t).count();
            let tot: u64 = rs.iter().map(|r| r.cov[e]).sum();
            println!("  edition {name}: leaking >=64B: {}, >=1KB: {}, >=64KB: {}; covered bytes (lower bound) {:.1} MB", hit(64), hit(1024), hit(65536), mb(tot));
        }
        let mut top: Vec<&&Res> = rs.iter().collect();
        top.sort_by_key(|r| std::cmp::Reverse(r.cov.iter().max().copied().unwrap_or(0)));
        for r in top.iter().take(20).filter(|r| r.cov.iter().any(|c| *c > 0)) {
            println!("    v{:<5} {:>9} B file, leak steam {:>9} B gog {:>9} B  {}", r.ver, r.item.size, r.cov[0], r.cov[1], id_names[r.item.path as usize]);
        }
    }
    let diff: Vec<&Res> = res.iter().filter(|r| r.item.class == Class::Modified && (r.cov[0] >= 64) != (r.cov[1] >= 64)).collect();
    println!("\nmodified contents that leak in only one edition: {}", diff.len());
    for r in diff.iter().take(15) {
        println!("    v{} steam {} B gog {} B {}", r.ver, r.cov[0], r.cov[1], id_names[r.item.path as usize]);
    }
    println!("wrote {}/compliance.csv", out.display());
    Ok(())
}

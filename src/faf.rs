//! Phase 2: resolve a manifest for every FAF version from the legacy zips and classify
//! entries against the retail baseline (by path + CRC32/size, no decompression needed).
use anyhow::{Context, Result};
use md5::{Digest, Md5};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::Path;

use crate::inventory::Entry;

pub struct Row {
    pub file_id: u32,
    pub version: u32,
    pub name: String,
    pub md5: String,
}

#[derive(Clone, Copy, PartialEq)]
#[repr(u8)]
pub enum Class {
    Identical = 0, // same path, same content as a baseline entry
    Copy = 1,      // content exists in baseline, but at another path
    Modified = 2,  // path exists in baseline, content differs
    New = 3,       // neither
}

#[derive(Clone, Copy)]
pub struct Item {
    pub path: u32,
    pub crc: u32,
    pub size: u64,
    pub class: Class,
    pub zidx: u32,
}

pub struct Part {
    pub on_disk: bool,
    pub md5_ok: Option<bool>,
    pub file_size: u64,
    pub is_zip: bool,
    names: Vec<(String, u32, u64, u32)>, // lowercase path, crc, size, zip index
    pub items: Vec<Item>,
}

/// Rows of `updates_faf_files.csv`. Several rows for the same (fileId, version) are reduced to the one
/// with the highest row id (the later upload; e.g. fileId 18 / 3832 has a broken `projectiles_3832.nx2`,
/// row 2657, superseded by `projectiles.3832.nx2`, row 2658), so every resolver sees exactly one row per
/// (fileId, version) and the "highest version <= N" rule has no ties.
fn read_rows(p: &Path) -> Result<Vec<Row>> {
    let mut v: Vec<(u64, Row)> = vec![];
    for (n, l) in BufReader::new(File::open(p)?).lines().enumerate() {
        let l = l?;
        let c: Vec<&str> = l.trim().split(',').collect();
        if c.len() < 6 {
            continue;
        }
        let ctx = || format!("{}:{}", p.display(), n + 1);
        v.push((c[0].parse().with_context(ctx)?, Row { file_id: c[1].parse().with_context(ctx)?, version: c[2].parse().with_context(ctx)?, name: c[3].into(), md5: c[4].to_lowercase() }));
    }
    let mut best: HashMap<(u32, u32), usize> = HashMap::new();
    for (i, (id, r)) in v.iter().enumerate() {
        match best.get(&(r.file_id, r.version)) {
            Some(&j) => {
                let (jid, jr) = &v[j];
                if jr.name != r.name || jr.md5 != r.md5 {
                    let (keep, drop) = if id > jid { (r, jr) } else { (jr, r) };
                    eprintln!("note: fileId {} version {} has two rows; using {} (higher row id), ignoring {}", r.file_id, r.version, keep.name, drop.name);
                }
                if id > jid {
                    best.insert((r.file_id, r.version), i);
                }
            }
            None => {
                best.insert((r.file_id, r.version), i);
            }
        }
    }
    let keep: HashSet<usize> = best.into_values().collect();
    Ok(v.into_iter().enumerate().filter(|(i, _)| keep.contains(i)).map(|(_, (_, r))| r).collect())
}

fn load_baseline(paths: &[std::path::PathBuf]) -> Result<Vec<Entry>> {
    let mut v = vec![];
    for p in paths {
        for l in BufReader::new(File::open(p).with_context(|| p.display().to_string())?).lines() {
            let e: Entry = serde_json::from_str(&l?)?;
            if e.entry.is_some() && e.crc32.is_some() {
                v.push(e);
            }
        }
    }
    Ok(v)
}

fn load_part(dir: &Path, name: &str, want_md5: &str, check_md5: bool) -> Part {
    let p = dir.join(name);
    let mut part = Part { on_disk: false, md5_ok: None, file_size: 0, is_zip: false, names: vec![], items: vec![] };
    let Ok(f) = File::open(&p) else { return part };
    part.on_disk = true;
    part.file_size = f.metadata().map(|m| m.len()).unwrap_or(0);
    if check_md5 {
        let mut h = Md5::new();
        let mut r = BufReader::with_capacity(1 << 20, &f);
        let mut buf = vec![0u8; 1 << 20];
        let mut ok = true;
        loop {
            match r.read(&mut buf) {
                Ok(0) => break,
                Ok(k) => h.update(&buf[..k]),
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        let got: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        part.md5_ok = Some(ok && got == want_md5);
    }
    let lower = name.to_lowercase();
    if lower.ends_with(".nxt") || lower.ends_with(".nx2") || lower.ends_with(".faf") {
        if let Ok(mut z) = zip::ZipArchive::new(BufReader::new(File::open(&p).unwrap())) {
            part.is_zip = true;
            for i in 0..z.len() {
                if let Ok(f) = z.by_index_raw(i) {
                    if f.is_dir() {
                        continue;
                    }
                    let n = String::from_utf8_lossy(f.name_raw()).to_lowercase().replace('\\', "/");
                    part.names.push((n, f.crc32(), f.size(), i as u32));
                }
            }
        }
    }
    part
}

fn mb(b: u64) -> f64 {
    b as f64 / 1048576.0
}

pub struct Model {
    pub rows: Vec<Row>,
    pub logical: HashMap<u32, String>,
    pub parts: Vec<Part>,
    pub id_names: Vec<String>,
    pub id_in_base: Vec<bool>,
}

pub fn build(dir: &Path, files_csv: &Path, logical_csv: &Path, baselines: &[std::path::PathBuf], check_md5: bool) -> Result<Model> {
    let rows = read_rows(files_csv)?;
    let logical: HashMap<u32, String> = BufReader::new(File::open(logical_csv)?)
        .lines()
        .collect::<std::io::Result<Vec<_>>>()?
        .into_iter()
        .filter_map(|l| {
            let c: Vec<_> = l.split(',').map(str::to_string).collect();
            Some((c.get(1)?.parse().ok()?, c.get(2)?.clone()))
        })
        .collect();

    // --- baseline index
    let base = load_baseline(baselines)?;
    let mut base_path: HashMap<String, Vec<(u32, u64)>> = HashMap::new();
    let mut base_content: HashSet<(u32, u64)> = HashSet::new();
    for e in &base {
        let k = (e.crc32.unwrap(), e.size);
        base_path.entry(e.entry.as_ref().unwrap().to_lowercase()).or_default().push(k);
        base_content.insert(k);
    }
    eprintln!("baseline: {} paths, {} distinct contents", base_path.len(), base_content.len());

    // --- load all parts in parallel (md5 + central directory)
    eprintln!("reading {} rows (md5 check: {check_md5}) ...", rows.len());
    let mut parts: Vec<Part> = rows.par_iter().map(|r| load_part(dir, &r.name, &r.md5, check_md5)).collect();

    // intern paths, classify
    let mut ids: HashMap<String, u32> = HashMap::new();
    let mut id_names: Vec<String> = vec![];
    let mut id_in_base: Vec<bool> = vec![];
    for part in parts.iter_mut() {
        let names = std::mem::take(&mut part.names);
        for (n, crc, size, zidx) in names {
            let id = *ids.entry(n.clone()).or_insert_with(|| {
                id_in_base.push(base_path.contains_key(&n));
                id_names.push(n.clone());
                (id_names.len() - 1) as u32
            });
            let class = match base_path.get(&n) {
                Some(v) if v.contains(&(crc, size)) => Class::Identical,
                Some(_) => Class::Modified,
                None if base_content.contains(&(crc, size)) && size > 0 => Class::Copy,
                None => Class::New,
            };
            part.items.push(Item { path: id, crc, size, class, zidx });
        }
    }

    Ok(Model { rows, logical, parts, id_names, id_in_base })
}

pub fn scan(dir: &Path, files_csv: &Path, logical_csv: &Path, baselines: &[std::path::PathBuf], out: &Path, check_md5: bool) -> Result<()> {
    std::fs::create_dir_all(out)?;
    let Model { rows, logical, parts, id_names, id_in_base } = build(dir, files_csv, logical_csv, baselines, check_md5)?;
    // --- integrity report
    let on_disk: HashSet<String> = std::fs::read_dir(dir)?.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    let csv_names: HashSet<&str> = rows.iter().map(|r| r.name.as_str()).collect();
    let missing: Vec<_> = rows.iter().zip(&parts).filter(|(_, p)| !p.on_disk).map(|(r, _)| r.name.as_str()).collect();
    let bad: Vec<_> = rows.iter().zip(&parts).filter(|(_, p)| p.md5_ok == Some(false)).map(|(r, _)| r.name.as_str()).collect();
    let unlisted: Vec<_> = on_disk.iter().filter(|n| !csv_names.contains(n.as_str())).collect();
    println!("== integrity ==");
    println!("rows {}; missing on disk {}; md5 mismatch {}; on disk but not in CSV {}", rows.len(), missing.len(), bad.len(), unlisted.len());
    for n in missing.iter().take(30) {
        println!("  MISSING {n}");
    }
    for n in bad.iter().take(30) {
        println!("  BADMD5 {n}");
    }
    let mut ul: Vec<_> = unlisted.iter().map(|s| s.as_str()).collect();
    ul.sort();
    for n in ul.iter().take(15) {
        println!("  UNLISTED {n}");
    }
    let nonzip: Vec<_> = rows.iter().zip(&parts).filter(|(r, p)| p.on_disk && !p.is_zip && (r.name.ends_with(".nxt") || r.name.ends_with(".nx2") || r.name.ends_with(".faf"))).map(|(r, _)| &r.name).collect();
    println!("archive rows that failed to parse as zip: {} {:?}", nonzip.len(), nonzip.iter().take(5).collect::<Vec<_>>());

    // --- per-version manifests
    let mut by_version: std::collections::BTreeMap<u32, Vec<usize>> = Default::default();
    for (i, r) in rows.iter().enumerate() {
        by_version.entry(r.version).or_default().push(i);
    }
    let mut current: std::collections::BTreeMap<u32, usize> = Default::default(); // fileId -> row idx
    let n = id_names.len();
    let mut prev: Vec<Option<Item>> = vec![None; n];
    let mut change_count: Vec<u32> = vec![0; n];
    let mut seen_content: HashSet<(u32, u32, u64)> = HashSet::new();
    let mut seen_blob: HashSet<(u32, u64)> = HashSet::new();
    let mut ever_overlay_bytes = 0u64; // distinct (path,content), overlay classes only
    let mut ever_blob_bytes = 0u64; // distinct content only
    let mut first = true;
    let mut w = BufWriter::new(File::create(out.join("faf_versions.csv"))?);
    writeln!(w, "version,exe,paths,total_mb,identical,identical_mb,copy,copy_mb,modified,modified_mb,new,new_mb,overlay_mb,conflicts,added,removed,changed,added_identical,reverted_to_retail,removed_modified,new_distinct_overlay_mb")?;
    let mut retro: Vec<(u32, usize, u64)> = vec![];
    let mut max_overlay = (0u64, 0u32);
    for (&v, idxs) in &by_version {
        for &i in idxs {
            current.insert(rows[i].file_id, i);
        }
        let mut cur: Vec<Option<Item>> = vec![None; n];
        let mut conflicts = 0u32;
        let mut exe = String::new();
        for (&fid, &ri) in &current {
            if fid == 1 {
                exe = rows[ri].name.clone();
            }
            for it in &parts[ri].items {
                if let Some(o) = &cur[it.path as usize] {
                    if (o.crc, o.size) != (it.crc, it.size) {
                        conflicts += 1;
                    }
                }
                cur[it.path as usize] = Some(*it);
            }
        }
        let mut cnt = [0u64; 4];
        let mut bytes = [0u64; 4];
        let (mut added, mut removed, mut changed, mut add_ident, mut reverted, mut rem_mod) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
        let mut new_overlay = 0u64;
        let mut retro_here = (0usize, 0u64);
        for p in 0..n {
            match (&prev[p], &cur[p]) {
                (None, Some(c)) => {
                    added += 1;
                    if c.class == Class::Identical {
                        add_ident += 1;
                        if !first {
                            retro_here.0 += 1;
                            retro_here.1 += c.size;
                        }
                    }
                }
                (Some(o), None) => {
                    removed += 1;
                    if o.class == Class::Modified {
                        rem_mod += 1;
                    }
                }
                (Some(o), Some(c)) if (o.crc, o.size) != (c.crc, c.size) => {
                    changed += 1;
                    if c.class == Class::Identical && o.class != Class::Identical {
                        reverted += 1;
                    }
                }
                _ => {}
            }
            if let Some(c) = &cur[p] {
                cnt[c.class as usize] += 1;
                bytes[c.class as usize] += c.size;
                let changed_here = match &prev[p] {
                    Some(o) => (o.crc, o.size) != (c.crc, c.size),
                    None => true,
                };
                if changed_here {
                    change_count[p] += 1;
                }
                if c.class != Class::Identical && seen_content.insert((c.path, c.crc, c.size)) {
                    new_overlay += c.size;
                    ever_overlay_bytes += c.size;
                    if seen_blob.insert((c.crc, c.size)) {
                        ever_blob_bytes += c.size;
                    }
                }
            }
        }
        if retro_here.0 > 0 {
            retro.push((v, retro_here.0, retro_here.1));
        }
        let ov = bytes[1] + bytes[2] + bytes[3];
        if ov > max_overlay.0 {
            max_overlay = (ov, v);
        }
        let total: u64 = bytes.iter().sum();
        writeln!(
            w,
            "{v},{exe},{},{:.1},{},{:.1},{},{:.1},{},{:.1},{},{:.1},{:.1},{conflicts},{added},{removed},{changed},{add_ident},{reverted},{rem_mod},{:.1}",
            cnt.iter().sum::<u64>(), mb(total), cnt[0], mb(bytes[0]), cnt[1], mb(bytes[1]), cnt[2], mb(bytes[2]), cnt[3], mb(bytes[3]), mb(ov), mb(new_overlay)
        )?;
        prev = cur;
        first = false;
    }
    drop(w);

    // --- change frequency
    let mut freq: Vec<(u32, usize)> = change_count.iter().enumerate().filter(|(_, c)| **c > 0).map(|(i, c)| (*c, i)).collect();
    freq.sort_by_key(|x| std::cmp::Reverse(x.0));
    let mut w = BufWriter::new(File::create(out.join("faf_change_freq.csv"))?);
    writeln!(w, "path,changes,in_baseline")?;
    for (c, i) in &freq {
        writeln!(w, "{},{c},{}", id_names[*i], id_in_base[*i])?;
    }
    drop(w);

    println!("\n== versions ==");
    println!("{} manifest-changing versions ({}..{}); logical files: {}", by_version.len(), by_version.keys().next().unwrap(), by_version.keys().last().unwrap(), logical.len());
    println!("distinct paths ever: {}; of which in retail baseline: {}", n, id_in_base.iter().filter(|b| **b).count());
    println!("max overlay (modified+copy+new) {:.1} MB at version {}", mb(max_overlay.0), max_overlay.1);
    println!("distinct (path,content) overlay entries ever, uncompressed: {:.0} MB; distinct content blobs only: {:.0} MB", mb(ever_overlay_bytes), mb(ever_blob_bytes));
    let total_zip: u64 = parts.iter().map(|p| p.file_size).sum();
    println!("legacy files on disk: {:.1} GB", total_zip as f64 / 1e9);
    println!("\n== top 25 most frequently changing paths ==");
    for (c, i) in freq.iter().take(25) {
        println!("  {c:4}  {}{}", id_names[*i], if id_in_base[*i] { "  [retail path]" } else { "" });
    }
    let never: usize = freq.iter().filter(|(c, _)| *c == 1).count();
    println!("paths that never changed after first appearance: {never} of {}", freq.len());
    println!("\n== retroactive copies: retail-identical paths appearing after the first manifest ==");
    println!("{} versions affected", retro.len());
    for (v, c, b) in retro.iter().take(30) {
        println!("  v{v}: +{c} paths, {:.1} MB", mb(*b));
    }
    println!("\nwrote {}/faf_versions.csv, {}/faf_change_freq.csv", out.display(), out.display());
    Ok(())
}

//! Phase 3 (first step): zstd patch-from sizes for every distinct overlay content, and
//! download-size scenarios (fresh / N versions behind / replay) from them. Steam baseline only.
use anyhow::{anyhow, Result};
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::Path;
use zstd::zstd_safe::{CCtx, CParameter, DCtx, DParameter};

use crate::faf::{build, Class, Item, Model};
use crate::inventory::Entry;

fn wlog(n: usize) -> u32 {
    (usize::BITS - n.max(1 << 16).leading_zeros() + 1).clamp(17, 31)
}

pub(crate) fn zpatch(src: &[u8], prefix: Option<&[u8]>, level: i32) -> Result<usize> {
    Ok(zpatch_bytes(src, prefix, level)?.len())
}

pub(crate) fn zpatch_bytes(src: &[u8], prefix: Option<&[u8]>, level: i32) -> Result<Vec<u8>> {
    let wl = wlog(src.len() + prefix.map_or(0, |p| p.len()));
    let level = if src.len() > (32 << 20) { level.min(9) } else { level };
    let mut c = CCtx::create();
    c.set_parameter(CParameter::CompressionLevel(level)).map_err(|e| anyhow!("{e}"))?;
    c.set_parameter(CParameter::WindowLog(wl)).map_err(|e| anyhow!("{e}"))?;
    if let Some(p) = prefix {
        c.ref_prefix(p).map_err(|e| anyhow!("{e}"))?;
    }
    let mut dst = vec![0u8; zstd::zstd_safe::compress_bound(src.len())];
    let n = c.compress2(&mut dst[..], src).map_err(|e| anyhow!("{e}"))?;
    dst.truncate(n);
    // verify roundtrip
    let mut d = DCtx::create();
    d.set_parameter(DParameter::WindowLogMax(31)).map_err(|e| anyhow!("{e}"))?;
    if let Some(p) = prefix {
        d.ref_prefix(p).map_err(|e| anyhow!("{e}"))?;
    }
    let mut out = vec![0u8; src.len()];
    let k = d.decompress(&mut out[..], &dst[..]).map_err(|e| anyhow!("{e}"))?;
    if k != src.len() || out != src {
        return Err(anyhow!("patch roundtrip mismatch"));
    }
    Ok(dst)
}

pub(crate) fn read_zip_entry(p: &Path, entry: &str) -> Result<Vec<u8>> {
    let mut z = zip::ZipArchive::new(BufReader::new(File::open(p)?))?;
    let mut f = z.by_name(entry)?;
    let mut v = Vec::with_capacity(f.size() as usize);
    f.read_to_end(&mut v)?;
    Ok(v)
}

pub(crate) fn read_zip_idx(p: &Path, idx: u32) -> Result<Vec<u8>> {
    let mut z = zip::ZipArchive::new(BufReader::new(File::open(p)?))?;
    let mut f = z.by_index(idx as usize)?;
    let mut v = Vec::with_capacity(f.size() as usize);
    f.read_to_end(&mut v)?;
    Ok(v)
}

pub(crate) type Extra = HashMap<(String, u32, u64), Vec<(usize, String, String)>>;

pub(crate) fn load_extra(derived_csv: &Path) -> Result<Extra> {
    let mut extra: Extra = HashMap::new();
    if derived_csv.exists() {
        for l in BufReader::new(File::open(derived_csv)?).lines().skip(1) {
            let l = l?;
            let c: Vec<&str> = l.splitn(5, ',').collect();
            let srcs = c[4].split(';').filter_map(|x| {
                let f: Vec<&str> = x.split('|').collect();
                Some((f[0].parse().ok()?, f[1].to_string(), f[2].to_string()))
            });
            extra.insert((c[0].to_string(), u32::from_str_radix(c[1], 16)?, c[2].parse()?), srcs.collect());
        }
    }

    Ok(extra)
}

struct Content {
    key: (u32, u64),
    item: Item,
    part: usize,
    first_idx: usize, // index into manifest list where it first appears
    full: usize,
    base: Option<usize>, // None = no baseline source
    prev: Option<usize>, // patch from previous distinct content of the same path
    derived: bool,
    n_src: usize,
}

pub fn run(dir: &Path, files_csv: &Path, logical_csv: &Path, baselines: &[std::path::PathBuf], roots: &[std::path::PathBuf], derived_csv: &Path, out: &Path, level: i32) -> Result<()> {
    let Model { rows, parts, id_names, .. } = build(dir, files_csv, logical_csv, baselines, false)?;
    let manifests = crate::manifest::resolve(&rows, &parts, &id_names);

    // baseline source index from the Steam inventory
    let mut by_path: HashMap<String, (String, String)> = HashMap::new();
    let mut by_content: HashMap<(u32, u64), (String, String)> = HashMap::new();
    for l in BufReader::new(File::open(&baselines[0])?).lines() {
        let e: Entry = serde_json::from_str(&l?)?;
        if let (Some(en), Some(crc)) = (&e.entry, e.crc32) {
            by_path.entry(en.to_lowercase()).or_insert((e.file.clone(), en.clone()));
            by_content.entry((crc, e.size)).or_insert((e.file.clone(), en.clone()));
        }
    }

    // extra retail sources from the compliance check: (path,crc,size) -> [(edition,file,entry)]
    let extra = load_extra(derived_csv)?;

    // distinct contents per path, in order of first appearance
    let mut per_path: HashMap<u32, Vec<Content>> = HashMap::new();
    for (mi, (_, items)) in manifests.iter().enumerate() {
        for (it, ri) in items {
            let list = per_path.entry(it.path).or_default();
            if !list.iter().any(|c| c.key == (it.crc, it.size)) {
                list.push(Content { key: (it.crc, it.size), item: *it, part: *ri, first_idx: mi, full: 0, base: None, prev: None, derived: matches!(it.class, Class::Copy | Class::Modified), n_src: 0 });
            }
        }
    }
    let total: usize = per_path.values().map(|v| v.len()).sum();
    eprintln!("{} paths, {total} distinct contents; compressing (level {level}) ...", per_path.len());

    let mut work: Vec<(u32, Vec<Content>)> = per_path.into_iter().collect();
    work.sort_by_key(|(p, _)| *p);
    let errs = std::sync::atomic::AtomicUsize::new(0);
    work.par_iter_mut().for_each(|(pid, list)| {
        let r: Result<()> = (|| {
            let mut prev_bytes: Option<Vec<u8>> = None;
            for c in list.iter_mut() {
                let bytes = read_zip_idx(&dir.join(&rows[c.part].name), c.item.zidx)?;
                c.full = zpatch(&bytes, None, level)?;
                let path = &id_names[*pid as usize];
                let ex = extra.get(&(path.clone(), c.item.crc, c.item.size));
                match c.item.class {
                    Class::Copy => c.base = Some(0), // pure reference to a baseline entry
                    Class::Modified | Class::New if ex.is_some() || c.item.class == Class::Modified => {
                        let mut src = vec![];
                        if c.item.class == Class::Modified {
                            let (f, e) = &by_path[path];
                            src = read_zip_entry(&roots[0].join(f), e)?;
                            c.n_src = 1;
                        }
                        for (ed, f, e) in ex.map(|v| v.as_slice()).unwrap_or(&[]) {
                            let p = roots[*ed].join(f);
                            let b = if e.is_empty() { std::fs::read(&p)? } else { read_zip_entry(&p, e)? };
                            src.extend_from_slice(&b);
                            c.n_src += 1;
                        }
                        c.base = Some(zpatch(&bytes, Some(&src), level)?);
                        c.derived = true;
                    }
                    _ => {}
                }
                if let Some(pb) = &prev_bytes {
                    c.prev = Some(zpatch(&bytes, Some(pb), level)?);
                }
                prev_bytes = Some(bytes);
            }
            Ok(())
        })();
        if let Err(e) = r {
            errs.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            eprintln!("error {}: {e:#}", id_names[*pid as usize]);
        }
    });
    let _ = &by_content;
    let table: HashMap<(u32, (u32, u64)), &Content> = work.iter().flat_map(|(p, v)| v.iter().map(move |c| ((*p, c.key), c))).collect();

    // per-content CSV
    let mut w = BufWriter::new(File::create(out.join("patch_sizes.csv"))?);
    writeln!(w, "path,class,derived,sources,size,full_zst,base_patch,prev_patch,first_version")?;
    let mut all: Vec<&Content> = work.iter().flat_map(|(_, v)| v.iter()).collect();
    all.sort_by_key(|c| (c.first_idx, c.item.path));
    for c in &all {
        let cl = ["identical", "copy", "modified", "new"][c.item.class as usize];
        writeln!(w, "{},{cl},{},{},{},{},{},{},{}", id_names[c.item.path as usize], c.derived, c.n_src, c.item.size, c.full, c.base.map_or(String::new(), |x| x.to_string()), c.prev.map_or(String::new(), |x| x.to_string()), manifests[c.first_idx].0)?;
    }
    drop(w);

    // storage totals
    let mb = |b: usize| b as f64 / 1048576.0;
    let (mut raw, mut full_all, mut base_all, mut prev_all, mut best_all) = (0, 0, 0, 0, 0);
    let mut by_class = [(0usize, 0usize, 0usize); 5]; // count, raw, best
    for c in &all {
        raw += c.item.size as usize;
        full_all += c.full;
        let derived = c.derived;
        let best = match (derived, c.base, c.prev) {
            (true, Some(b), Some(p)) => b.min(p),
            (true, Some(b), None) => b,
            (false, _, Some(p)) => c.full.min(p),
            _ => c.full,
        };
        base_all += if derived { c.base.unwrap_or(0) } else { c.full };
        prev_all += if derived { c.prev.or(c.base).unwrap_or(0) } else { c.full };
        best_all += best;
        let k = &mut by_class[if c.derived && c.item.class == Class::New { 4 } else { c.item.class as usize }];
        k.0 += 1;
        k.1 += c.item.size as usize;
        k.2 += best;
    }
    println!("== server storage, all {} distinct contents ==", all.len());
    println!("raw {:.0} MB | everything as full zstd (NOT allowed for derived) {:.0} MB", mb(raw), mb(full_all));
    println!("patches only from baseline (+full for new) {:.0} MB | cheapest of baseline/prev {:.0} MB", mb(base_all), mb(best_all));
    let _ = prev_all;
    for (i, n) in ["identical", "copy", "modified", "new", "new->derived"].iter().enumerate().skip(1) {
        let k = by_class[i];
        println!("  {n:9} {:6} contents, raw {:7.0} MB, best-patch/full {:7.0} MB", k.0, mb(k.1), mb(k.2));
    }

    // download scenarios
    // cost(A -> B): A = None (fresh) or Some(manifest idx)
    let idx_of: Vec<HashMap<u32, (u32, u64)>> = manifests.iter().map(|(_, it)| it.iter().map(|(i, _)| (i.path, (i.crc, i.size))).collect()).collect();
    let cost = |a: Option<usize>, b: usize| -> (usize, usize) {
        let (mut dl, mut nofix) = (0usize, 0usize);
        for (it, _) in &manifests[b].1 {
            let key = (it.crc, it.size);
            let have = a.and_then(|a| idx_of[a].get(&it.path).copied());
            if have == Some(key) {
                continue;
            }
            let c = table[&(it.path, key)];
            let derived = c.derived;
            // patch from client's current content of this path, if that is the previous distinct content
            let prev_ok = have.map_or(false, |h| {
                let l = &work.binary_search_by_key(&it.path, |(p, _)| *p).map(|i| &work[i].1).unwrap();
                l.iter().position(|x| x.key == key).map_or(false, |pos| pos > 0 && l[pos - 1].key == h)
            });
            let mut best = if derived { c.base.unwrap_or(usize::MAX) } else { c.full };
            if prev_ok {
                best = best.min(c.prev.unwrap_or(usize::MAX));
            }
            dl += best;
            nofix += c.full;
        }
        (dl, nofix)
    };
    println!("\n== client download (MB), steam baseline, zstd patches, no keyframes ==");
    println!("{:>8} {:>10} {:>12} {:>12}", "target", "scenario", "download", "all-full*");
    let n = manifests.len();
    for &t in &[3630u32, 3700, 3750, 3800, u32::MAX] {
        let b = manifests.iter().rposition(|(v, _)| *v <= t).unwrap();
        let v = manifests[b].0;
        let (d, f) = cost(None, b);
        println!("{v:>8} {:>10} {:>12.1} {:>12.1}", "fresh", mb(d), mb(f));
        for back in [1usize, 10] {
            if b >= back {
                let (d, f) = cost(Some(b - back), b);
                println!("{v:>8} {:>10} {:>12.1} {:>12.1}", format!("{back} behind"), mb(d), mb(f));
            }
        }
    }
    let avg = |back: usize| {
        let r: Vec<_> = (n - 40..n).map(|b| cost(Some(b - back), b).0).collect();
        r.iter().sum::<usize>() as f64 / r.len() as f64
    };
    println!("last 40 versions, mean download: 1 behind {:.2} MB, 10 behind {:.2} MB", avg(1) / 1048576.0, avg(10) / 1048576.0);
    println!("(*all-full = every changed file as full zstd, i.e. what plain file-level updates would cost; includes original content, so only a size reference)");
    println!("errors: {}; wrote {}/patch_sizes.csv", errs.load(std::sync::atomic::Ordering::Relaxed), out.display());
    Ok(())
}

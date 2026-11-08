//! Exe analysis: FAF ForgedAlliance.exe builds (fileId 1) vs the retail SupremeCommander.exe
//! of each edition (legacy replay support) and vs the previous build (future: FAF-authored exe,
//! full download + patches between builds). Compares zstd patch-from and bsdiff, checks leaks.
use anyhow::Result;
use md5::{Digest, Md5};
use rayon::prelude::*;
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufReader, Write};
use std::path::Path;

use crate::leak::{build_index, covered, windows};
use crate::legacy::Inputs;
use crate::codec::zstd_size as zpatch;

fn bsdiff(src: &[u8], dst: &[u8]) -> Result<usize> {
    let mut out = Vec::new();
    qbsdiff::Bsdiff::new(src, dst).compression_level(9).compare(&mut out)?;
    Ok(out.len())
}

fn med(v: &mut [usize]) -> (usize, usize, usize) {
    v.sort();
    (v[0], v[v.len() / 2], v[v.len() - 1])
}

pub fn run(inp: &Inputs, out: &Path, level: i32, mdiv: u64) -> Result<()> {
    let Inputs { legacy_dir: dir, files_csv, baselines, roots, .. } = inp;
    // builds of logical file 1, ordered by version
    let mut builds: Vec<(u32, String, String)> = vec![];
    for l in std::io::BufRead::lines(BufReader::new(File::open(files_csv)?)) {
        let l = l?;
        let c: Vec<&str> = l.trim().split(',').collect();
        if c.len() >= 6 && c[1] == "1" {
            builds.push((c[2].parse()?, c[3].to_string(), c[4].to_lowercase()));
        }
    }
    builds.sort();
    let mut data: Vec<(u32, String, Vec<u8>)> = vec![];
    for (v, name, md5) in &builds {
        let b = std::fs::read(dir.join(name))?;
        let got: String = Md5::digest(&b).iter().map(|x| format!("{x:02x}")).collect();
        if got != *md5 {
            log::warn!("skipping {name}: md5 mismatch");
            continue;
        }
        data.push((*v, name.clone(), b));
    }
    if data.is_empty() {
        anyhow::bail!("no exe builds with a matching md5 in {}", files_csv.display());
    }
    if roots.len() != 2 || baselines.len() != 2 {
        anyhow::bail!("exe compares exactly two editions (steam, gog); got {} roots, {} baselines", roots.len(), baselines.len());
    }
    let srcs: Vec<Vec<u8>> = roots.iter().map(|r| std::fs::read(r.join("bin/SupremeCommander.exe"))).collect::<std::io::Result<_>>()?;
    log::info!("{} exe builds; sources: {:?} bytes; indexing retail ...", data.len(), srcs.iter().map(|s| s.len()).collect::<Vec<_>>());
    let idx = build_index(baselines, roots, mdiv)?;
    crate::leak::check_mdiv(mdiv)?;
    let mask = mdiv - 1;
    let src_sets: Vec<HashSet<u64>> = srcs
        .iter()
        .map(|s| {
            let mut h = HashSet::new();
            windows(&s[..], mask, &mut |_, m| {
                h.insert(m);
            })
            .unwrap();
            h
        })
        .collect();

    struct R {
        full: usize,
        zbase: Vec<usize>,
        bbase: Vec<usize>,
        zprev: Option<usize>,
        bprev: Option<usize>,
        leak: Vec<u64>,
        leak_from: String,
    }
    let res: Vec<R> = (0..data.len())
        .into_par_iter()
        .map(|i| -> Result<R> {
            let t = &data[i].2;
            let full = zpatch(t, None, level)?;
            let zbase = srcs.iter().map(|s| zpatch(t, Some(s), level)).collect::<Result<Vec<_>>>()?;
            let bbase = srcs.iter().map(|s| bsdiff(s, t)).collect::<Result<Vec<_>>>()?;
            let (zprev, bprev) = if i > 0 { (Some(zpatch(t, Some(&data[i - 1].2), level)?), Some(bsdiff(&data[i - 1].2, t)?)) } else { (None, None) };
            let mut hits: Vec<(u64, u64, u32)> = vec![];
            windows(&t[..], mask, &mut |p, m| {
                if let Ok(k) = idx.keys.binary_search(&m) {
                    hits.push((p, m, idx.ids[k]));
                }
            })?;
            let mut leak = vec![];
            let mut from: std::collections::HashMap<String, usize> = Default::default();
            for (e, set) in src_sets.iter().enumerate() {
                let miss: Vec<&(u64, u64, u32)> = hits.iter().filter(|h| !set.contains(&h.1)).collect();
                leak.push(covered(&miss.iter().map(|h| h.0).collect::<Vec<_>>()));
                if e == 1 || src_sets.len() == 1 {
                    for h in miss {
                        let (ed, f, en) = &idx.srcs[h.2 as usize];
                        *from.entry(format!("{ed}:{f}{}", en.as_ref().map(|x| format!("::{x}")).unwrap_or_default())).or_default() += 1;
                    }
                }
            }
            let mut fv: Vec<_> = from.into_iter().collect();
            fv.sort_by_key(|x| std::cmp::Reverse(x.1));
            Ok(R { full, zbase, bbase, zprev, bprev, leak, leak_from: fv.first().map(|x| format!("{} ({} windows)", x.0, x.1)).unwrap_or_default() })
        })
        .collect::<Result<_>>()?;

    let mut w = std::io::BufWriter::new(File::create(out.join("exe_sizes.csv"))?);
    writeln!(w, "version,name,size,full_zst,zst_steam,zst_gog,bsdiff_steam,bsdiff_gog,zst_prev,bsdiff_prev,leak_steam_B,leak_gog_B")?;
    for ((v, n, b), r) in data.iter().zip(&res) {
        writeln!(w, "{v},{n},{},{},{},{},{},{},{},{},{},{}", b.len(), r.full, r.zbase[0], r.zbase[1], r.bbase[0], r.bbase[1], r.zprev.unwrap_or(0), r.bprev.unwrap_or(0), r.leak[0], r.leak[1])?;
    }
    drop(w);

    let kb = |b: usize| b as f64 / 1024.0;
    let col = |f: &dyn Fn(&R) -> Option<usize>| -> Vec<usize> { res.iter().filter_map(f).collect() };
    println!("== {} FAF exe builds (md5-valid), retail exes: steam {:.1} MB, gog {:.1} MB ==", data.len(), srcs[0].len() as f64 / 1e6, srcs[1].len() as f64 / 1e6);
    println!("{:>26} {:>9} {:>9} {:>9} {:>11}", "size per build (KB)", "min", "median", "max", "sum (MB)");
    for (name, v) in [
        ("full zstd", col(&|r| Some(r.full))),
        ("zstd patch from steam exe", col(&|r| Some(r.zbase[0]))),
        ("zstd patch from gog exe", col(&|r| Some(r.zbase[1]))),
        ("bsdiff from steam exe", col(&|r| Some(r.bbase[0]))),
        ("bsdiff from gog exe", col(&|r| Some(r.bbase[1]))),
        ("zstd patch from prev build", col(&|r| r.zprev)),
        ("bsdiff from prev build", col(&|r| r.bprev)),
    ] {
        if v.is_empty() {
            continue; // e.g. no previous build
        }
        let sum: usize = v.iter().sum();
        let mut v = v;
        let (a, m, z) = med(&mut v);
        println!("{name:>26} {:>9.0} {:>9.0} {:>9.0} {:>11.1}", kb(a), kb(m), kb(z), sum as f64 / 1048576.0);
    }
    let leaking = |e: usize, t: u64| res.iter().filter(|r| r.leak[e] >= t).count();
    println!("\nbuilds whose patch from <edition> exe would carry retail bytes the source lacks:");
    for (e, n) in ["steam", "gog"].iter().enumerate() {
        let tot: u64 = res.iter().map(|r| r.leak[e]).sum();
        let mx = res.iter().map(|r| r.leak[e]).max().unwrap_or(0);
        println!("  {n}: >=64B {} / >=1KB {} / >=64KB {} of {}; max {:.1} KB, mean {:.1} KB", leaking(e, 64), leaking(e, 1024), leaking(e, 65536), res.len(), mx as f64 / 1024.0, tot as f64 / res.len() as f64 / 1024.0);
    }
    if let Some(r) = res.iter().max_by_key(|r| r.leak[1]) {
        println!("  largest gog leak comes from: {}", r.leak_from);
    }

    // keyframe policies on prev/keyframe zstd patches (future FAF-authored exe: no retail source)
    println!("\n== future model: FAF-authored exe, zstd level {level}; keyframes vs plain previous-patch ==");
    let n = data.len();
    let pol: Vec<Option<f64>> = vec![None, Some(0.2), Some(0.3), Some(0.5)];
    let sims: Vec<(Vec<usize>, Vec<Option<usize>>, Vec<bool>)> = pol
        .par_iter()
        .map(|p| -> Result<_> {
            let mut keysz = vec![0usize; n]; // size of patch from the keyframe active at i (0: none/self)
            let mut kat = vec![None; n];
            let mut is_key = vec![false; n];
            let mut key: Option<usize> = None;
            for i in 0..n {
                kat[i] = key;
                if let Some(k) = key {
                    keysz[i] = if k == i.wrapping_sub(1) { res[i].zprev.unwrap() } else { zpatch(&data[i].2, Some(&data[k].2), level)? };
                }
                if let Some(t) = p {
                    let cost = if key.is_some() { keysz[i] } else { res[i].full };
                    if cost as f64 > t * data[i].2.len() as f64 {
                        key = Some(i);
                        is_key[i] = true;
                    }
                }
            }
            Ok((keysz, kat, is_key))
        })
        .collect::<Result<_>>()?;
    println!("{:>7} {:>10} {:>12} {:>12} {:>12}", "policy", "keyframes", "1 behind KB", "10 behind KB", "fresh KB");
    for (pi, p) in pol.iter().enumerate() {
        let (keysz, kat, is_key) = &sims[pi];
        let cost = |a: usize, b: usize| -> usize {
            // client has build a, wants b (a < b)
            let mut best = res[b].full;
            let chain: usize = (a + 1..=b).map(|j| res[j].zprev.unwrap()).sum();
            best = best.min(chain);
            if let Some(k) = kat[b] {
                if k == a {
                    best = best.min(keysz[b]);
                }
                best = best.min(res[k].full + keysz[b]);
            }
            best
        };
        let m = |back: usize| super::mean_cost(0..n, back, cost) / 1024.0;
        let fresh = (0..n).map(|b| kat[b].map_or(res[b].full, |k| (res[k].full + keysz[b]).min(res[b].full))).sum::<usize>() as f64 / n as f64 / 1024.0;
        println!("{:>7} {:>10} {:>12.0} {:>12.0} {:>12.0}", p.map_or("none".into(), |t| format!("T={:.0}%", t * 100.0)), is_key.iter().filter(|x| **x).count(), m(1), m(10), fresh);
    }
    println!("(1/10 behind: best of full, summed prev-patch chain, keyframe patch; means over all builds)");
    println!("wrote {}/exe_sizes.csv", out.display());
    Ok(())
}

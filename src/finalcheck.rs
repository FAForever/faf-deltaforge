//! Final compliance check: leak per overlay content measured against its FINAL dictionary
//! (same-path baseline entry + the extra retail sources from derived_sources.csv), per edition.
//! Residual = bytes of retail content (>= ~64 B windows) that no dictionary source covers, i.e.
//! what a patch would have to carry as literals (lower bound; detection needs runs of ~200 B).
use anyhow::Result;
use rayon::prelude::*;
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::compliance::{build_index, covered, source_set, windows, Index};
use crate::faf::{build, Class, Item, Model};
use crate::simulate::{load_extra, read_zip_entry};

pub fn run(dir: &Path, files_csv: &Path, logical_csv: &Path, baselines: &[PathBuf], roots: &[PathBuf], derived_csv: &Path, out: &Path, mdiv: u64) -> Result<()> {
    crate::compliance::check_mdiv(mdiv)?;
    let mask = mdiv - 1;
    let Index { keys, ids: _, srcs: _, editions } = build_index(baselines, roots, mdiv)?;
    let extra = load_extra(derived_csv)?;
    let Model { rows, parts, id_names, .. } = build(dir, files_csv, logical_csv, baselines, false)?;
    let manifests = crate::manifest::resolve(&rows, &parts, &id_names);
    let mut seen: HashSet<(u32, (u32, u64))> = HashSet::new();
    let mut targets: Vec<(Item, usize, u32)> = vec![];
    for (v, items) in &manifests {
        for (it, ri) in items {
            if it.class != Class::Copy && seen.insert((it.path, (it.crc, it.size))) {
                targets.push((*it, *ri, *v));
            }
        }
    }
    eprintln!("checking {} distinct contents against final dictionaries ...", targets.len());
    struct Res {
        item: Item,
        ver: u32,
        derived: bool,
        naive: u64,
        resid: Vec<u64>,
    }
    let res: Vec<Res> = targets
        .par_iter()
        .map(|(it, ri, ver)| -> Result<Res> {
            let path = &id_names[it.path as usize];
            let mut z = zip::ZipArchive::new(std::io::BufReader::new(std::fs::File::open(dir.join(&rows[*ri].name))?))?;
            let mut hits: Vec<(u64, u64)> = vec![];
            windows(z.by_index(it.zidx as usize)?, mask, &mut |p, m| {
                if keys.binary_search(&m).is_ok() {
                    hits.push((p, m));
                }
            })?;
            let ex = extra.get(&(path.clone(), it.crc, it.size));
            let naive = covered(&hits.iter().map(|h| h.0).collect::<Vec<_>>());
            let mut resid = vec![];
            for ed in &editions {
                if hits.is_empty() {
                    resid.push(0);
                    continue;
                }
                let mut dict: HashSet<u64> = if it.class == Class::Modified { source_set(ed, path, mask)? } else { HashSet::new() };
                for (_, f, e) in ex.map(|v| v.as_slice()).unwrap_or(&[]) {
                    let p = ed.root.join(f);
                    if !p.exists() {
                        continue;
                    }
                    let bytes = if e.is_empty() { std::fs::read(&p)? } else { read_zip_entry(&p, e)? };
                    windows(&bytes[..], mask, &mut |_, m| {
                        dict.insert(m);
                    })?;
                }
                resid.push(covered(&hits.iter().filter(|(_, m)| !dict.contains(m)).map(|h| h.0).collect::<Vec<_>>()));
            }
            Ok(Res { item: *it, ver: *ver, derived: ex.is_some(), naive, resid })
        })
        .collect::<Result<_>>()?;

    let mb = |b: u64| b as f64 / 1048576.0;
    let mut w = std::io::BufWriter::new(std::fs::File::create(out.join("final_leak.csv"))?);
    writeln!(w, "path,class,derived,size,first_version,naive_bytes,steam_resid,gog_resid")?;
    for r in &res {
        if r.resid.iter().any(|c| *c > 0) {
            writeln!(w, "{},{},{},{},{},{},{},{}", id_names[r.item.path as usize], if r.item.class == Class::New { "new" } else { "modified" }, r.derived, r.item.size, r.ver, r.naive, r.resid[0], r.resid[1])?;
        }
    }
    drop(w);
    println!("residual leak against final dictionaries (lower bound, 1/{mdiv} window sampling)");
    for (label, f) in [("new, FAF-authored (no sources)", 0u8), ("new, derived (extra sources)", 1), ("modified", 2)] {
        let rs: Vec<&Res> = res
            .iter()
            .filter(|r| match f {
                0 => r.item.class == Class::New && !r.derived,
                1 => r.item.class == Class::New && r.derived,
                _ => r.item.class == Class::Modified,
            })
            .collect();
        println!("\n== {label}: {} contents, {:.0} MB ==", rs.len(), mb(rs.iter().map(|r| r.item.size).sum()));
        println!("  naive (any retail hit, no dictionary): >=64B {}, >=1KB {}, {:.1} MB", rs.iter().filter(|r| r.naive >= 64).count(), rs.iter().filter(|r| r.naive >= 1024).count(), mb(rs.iter().map(|r| r.naive).sum()));
        for (e, name) in ["steam", "gog"].iter().enumerate() {
            let hit = |t: u64| rs.iter().filter(|r| r.resid[e] >= t).count();
            println!("  residual {name}: >=64B {}, >=1KB {}, >=64KB {}, total {:.2} MB, max {} B", hit(64), hit(1024), hit(65536), mb(rs.iter().map(|r| r.resid[e]).sum()), rs.iter().map(|r| r.resid[e]).max().unwrap_or(0));
        }
    }
    let mut top: Vec<&Res> = res.iter().collect();
    top.sort_by_key(|r| std::cmp::Reverse(r.resid.iter().max().copied().unwrap_or(0)));
    println!("\nlargest residuals:");
    for r in top.iter().take(20).filter(|r| r.resid.iter().any(|c| *c > 0)) {
        println!("  v{:<5} {:>9} B file, steam {:>8} B gog {:>8} B  derived={} {}", r.ver, r.item.size, r.resid[0], r.resid[1], r.derived, id_names[r.item.path as usize]);
    }
    // what the latest manifest would carry
    let last: HashSet<(u32, u32, u64)> = manifests.last().unwrap().1.iter().map(|(i, _)| (i.path, i.crc, i.size)).collect();
    let (mut n, mut tot) = (0, 0u64);
    for r in &res {
        if last.contains(&(r.item.path, r.item.crc, r.item.size)) && r.resid[0].max(r.resid[1]) >= 64 {
            n += 1;
            tot += r.resid[0].max(r.resid[1]);
        }
    }
    println!("\nlatest manifest ({}): {n} contents with residual >= 64 B, {:.2} MB total", manifests.last().unwrap().0, mb(tot));
    Ok(())
}

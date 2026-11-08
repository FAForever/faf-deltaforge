//! `compliance` (phase 3): for every distinct FAF overlay content, the retail bytes the client would NOT
//! get from its own same-path source (i.e. that a patch would have to carry as literals), per edition.
//! Also writes `derived_sources.csv`: new-path contents that are really derived from retail files.
use anyhow::Result;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::path::Path;

use crate::leak::{build_index, check_mdiv, covered, source_of, source_set, windows, Index};
use crate::legacy::history::{Class, Item, Model};
use crate::legacy::Inputs;

pub fn run(inp: &Inputs, out: &Path, mdiv: u64, min_cover: u64, min_windows: usize) -> Result<()> {
    let dir: &Path = &inp.legacy_dir;
    check_mdiv(mdiv)?;
    let mask = mdiv - 1;
    let Index { keys: index, ids: index_src, srcs, editions } = build_index(&inp.baselines, &inp.roots, mdiv)?;

    // --- 2. distinct overlay contents
    let Model { rows, parts, id_names, .. } = inp.model(false)?;
    let manifests = crate::analysis::manifest::resolve(&rows, &parts, &id_names);
    let mut seen: HashSet<(u32, (u32, u64))> = HashSet::new();
    let mut targets: Vec<(Item, usize, u32)> = vec![]; // item, part, first version
    for (v, items) in &manifests {
        for (it, ri) in items {
            if it.class != Class::Copy && seen.insert((it.path, (it.crc, it.size))) {
                targets.push((*it, *ri, *v));
            }
        }
    }
    log::info!("checking {} distinct contents ...", targets.len());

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

//! Overlay patches against the GOG baseline vs the Steam baseline. Only the 6 lua.scd UI files
//! differ between the editions, so only contents whose dictionary includes one of them can differ.
use anyhow::Result;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::io::BufRead;

use crate::legacy::history::{Class, Item, Model};
use crate::legacy::Inputs;
use crate::legacy::retail::Entry;
use crate::legacy::derived::load as load_extra;
use crate::util::read_zip_entry;
use crate::util::read_zip_idx;
use crate::codec::zstd_size as zpatch;

const DIFFERING: [&str; 6] = [
    "lua/ui/lobby/gamecreate.lua",
    "lua/ui/lobby/gameselect.lua",
    "lua/ui/lobby/lobby.lua",
    "lua/ui/lobby/lobbycomm.lua",
    "lua/ui/lobby/restrictedunitsdata.lua",
    "lua/ui/menus/main.lua",
];

pub fn run(inp: &Inputs, level: i32) -> Result<()> {
    let Inputs { legacy_dir: dir, baselines, roots, derived_csv, .. } = inp;
    let Model { rows, parts, id_names, .. } = inp.model(false)?;
    let manifests = crate::analysis::manifest::resolve(&rows, &parts, &id_names);
    let extra = load_extra(derived_csv)?;
    let mut by_path: Vec<HashMap<String, (String, String)>> = vec![];
    for b in baselines {
        let mut m = HashMap::new();
        for l in std::io::BufReader::new(std::fs::File::open(b)?).lines() {
            let e: Entry = serde_json::from_str(&l?)?;
            if let Some(en) = &e.entry {
                m.entry(en.to_lowercase()).or_insert((e.file.clone(), en.clone()));
            }
        }
        by_path.push(m);
    }
    let diff: HashSet<&str> = DIFFERING.iter().copied().collect();
    let mut seen: HashSet<(u32, u32, u64)> = HashSet::new();
    let mut sel: Vec<(Item, usize, u32)> = vec![];
    for (v, items) in &manifests {
        for (it, ri) in items {
            if it.class == Class::Copy || !seen.insert((it.path, it.crc, it.size)) {
                continue;
            }
            let path = &id_names[it.path as usize];
            let ex = extra.get(&(path.clone(), it.crc, it.size));
            let uses = (it.class == Class::Modified && diff.contains(path.as_str())) || ex.is_some_and(|v| v.iter().any(|(_, _, e)| diff.contains(e.to_lowercase().as_str())));
            if uses {
                sel.push((*it, *ri, *v));
            }
        }
    }
    println!("{} distinct contents use one of the 6 edition-specific files as a source", sel.len());
    let res: Vec<(String, u32, usize, usize, usize, usize)> = sel
        .par_iter()
        .map(|(it, ri, v)| -> Result<_> {
            let path = &id_names[it.path as usize];
            let bytes = read_zip_idx(&dir.join(&rows[*ri].name), it.zidx)?;
            let ex = extra.get(&(path.clone(), it.crc, it.size));
            let mut sizes = vec![];
            for e in 0..2 {
                let mut dict = vec![];
                if it.class == Class::Modified {
                    let (f, en) = by_path[e].get(path).ok_or_else(|| anyhow::anyhow!("modified {path} has no entry in edition {e}"))?;
                    dict.extend(read_zip_entry(&roots[e].join(f), en)?);
                }
                for (_, f, en) in ex.map(|v| v.as_slice()).unwrap_or(&[]) {
                    let p = roots[e].join(f);
                    dict.extend(if en.is_empty() { std::fs::read(&p)? } else { read_zip_entry(&p, en)? });
                }
                sizes.push(zpatch(&bytes, if dict.is_empty() { None } else { Some(&dict) }, level)?);
            }
            Ok((path.clone(), *v, bytes.len(), sizes[0], sizes[1], zpatch(&bytes, None, level)?))
        })
        .collect::<Result<_>>()?;
    let (s, g, f): (usize, usize, usize) = res.iter().fold((0, 0, 0), |a, r| (a.0 + r.3, a.1 + r.4, a.2 + r.5));
    println!("sum of patches: steam {:.2} MB, gog {:.2} MB (full zstd without sources {:.2} MB)", s as f64 / 1048576.0, g as f64 / 1048576.0, f as f64 / 1048576.0);
    let worse = res.iter().filter(|r| r.4 > r.3 + 64).count();
    println!("gog patch larger than steam patch by >64 B in {worse} of {} contents; max difference {} B", res.len(), res.iter().map(|r| (r.4 as i64 - r.3 as i64).abs()).max().unwrap_or(0));
    let mut top: Vec<_> = res.iter().collect();
    top.sort_by_key(|r| std::cmp::Reverse((r.4 as i64 - r.3 as i64).abs()));
    for r in top.iter().take(8) {
        println!("  v{} {:>8} B  steam {:>7} gog {:>7}  {}", r.1, r.2, r.3, r.4, r.0);
    }
    Ok(())
}

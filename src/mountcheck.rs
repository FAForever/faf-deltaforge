//! Mount-order check. Our resolver let the highest fileId win a path conflict between FAF parts.
//! The engine mounts FAF parts via init_faf: first mounted wins, order = sorted file name
//! (effects, env, etc, loc, lua, meshes, modules, projectiles, schook, textures, units), and only
//! whitelisted parts are mounted at all. This compares both rules per version.
use anyhow::Result;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::faf::{build, Class, Item, Model};

/// Names of the mounted nx2 parts according to an init file; None = no whitelist (everything mounted).
fn whitelist(text: &str) -> Option<HashSet<String>> {
    let q = |l: &str| -> Vec<String> { l.split('"').skip(1).step_by(2).map(|s| s.to_lowercase()).collect() };
    if text.contains("allowedAssetsNxy") {
        let mut s = HashSet::new();
        for l in text.lines() {
            let t = l.trim_start();
            if t.starts_with("allowedAssetsNxy[") && t.contains("= true") {
                s.extend(q(t));
            }
        }
        return Some(s);
    }
    if let Some(i) = text.find("whitelist =") {
        let rest = &text[i..];
        let end = rest.find('}')?;
        return Some(rest[..end].lines().flat_map(q).collect());
    }
    None
}

pub fn run(dir: &Path, files_csv: &Path, logical_csv: &Path, baselines: &[PathBuf], out: &Path) -> Result<()> {
    let Model { rows, logical, parts, .. } = build(dir, files_csv, logical_csv, baselines, false)?;
    let mut by_version: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    for (i, r) in rows.iter().enumerate() {
        by_version.entry(r.version).or_default().push(i);
    }
    let mut current: BTreeMap<u32, usize> = BTreeMap::new();
    let mut w = std::io::BufWriter::new(std::fs::File::create(out.join("mountcheck.csv"))?);
    writeln!(w, "version,whitelist,unmounted_parts,paths_multi,winner_differs,winner_differs_content,hidden_only_unmounted,mb_differs,hidden_overlay_mb")?;
    let mut pairs: HashMap<(String, String), usize> = HashMap::new();
    let mut hidden_names: HashMap<String, usize> = HashMap::new();
    let (mut nver, mut nver_diff, mut max_diff, mut max_diff_mb) = (0, 0, 0usize, 0f64);
    let mut init_cache: HashMap<String, Option<HashSet<String>>> = HashMap::new();
    let mut last_wl: Option<HashSet<String>> = None;
    for (&v, idxs) in &by_version {
        for &i in idxs {
            current.insert(rows[i].file_id, i);
        }
        // whitelist from the init_faf file that is current in this version (fileId 2)
        let wl = match current.get(&2) {
            Some(&ri) => {
                let n = rows[ri].name.clone();
                if !init_cache.contains_key(&n) {
                    // an unreadable init must not silently mean "mount everything"
                    let t = anyhow::Context::with_context(std::fs::read_to_string(dir.join(&n)), || format!("init file {n}"))?;
                    init_cache.insert(n.clone(), whitelist(&t));
                }
                init_cache[&n].clone()
            }
            None => last_wl.clone(),
        };
        last_wl = wl.clone();
        // parts with items, in engine order (sorted logical name; lowercase)
        let mut ps: Vec<(String, usize)> = current
            .iter()
            .filter(|(fid, ri)| !parts[**ri].items.is_empty() && logical.get(fid).is_some_and(|n| n.ends_with(".nx2") || n.ends_with(".faf")))
            .map(|(fid, ri)| (logical[fid].to_lowercase(), *ri))
            .collect();
        ps.sort();
        let mounted = |name: &str| !name.ends_with(".faf") && wl.as_ref().is_none_or(|s| s.contains(name));
        let unm: Vec<String> = ps.iter().filter(|(n, _)| !mounted(n)).map(|(n, _)| n.clone()).collect();
        // cand[path] = [(part name, item)] in engine order
        let mut cand: HashMap<u32, Vec<(&str, Item, bool)>> = HashMap::new();
        for (n, ri) in &ps {
            let m = mounted(n);
            for it in &parts[*ri].items {
                cand.entry(it.path).or_default().push((n.as_str(), *it, m));
            }
        }
        let (mut multi, mut diff, mut diffc, mut hidden, mut bytes, mut hbytes) = (0, 0, 0, 0, 0u64, 0u64);
        for c in cand.values() {
            // old rule: highest fileId wins = last in fileId order; approximate through ps order of fileId
            if c.len() > 1 {
                multi += 1;
            }
            let eng = c.iter().find(|x| x.2).map(|x| x.1);
            // old winner: part with the highest file id
            let old = {
                let mut best: Option<(u32, Item)> = None;
                for (n, it, _) in c {
                    let fid = *logical.iter().find(|(_, l)| l.to_lowercase() == *n).map(|(k, _)| k).unwrap();
                    if best.is_none_or(|b| fid > b.0) {
                        best = Some((fid, *it));
                    }
                }
                best.map(|b| b.1)
            };
            match (eng, old) {
                (None, Some(o)) => {
                    hidden += 1;
                    if o.class != Class::Identical {
                        hbytes += o.size;
                    }
                    for (n, _, _) in c {
                        *hidden_names.entry(n.to_string()).or_default() += 1;
                    }
                }
                (Some(e), Some(o)) => {
                    if (e.crc, e.size) != (o.crc, o.size) || e.class != o.class {
                        diff += 1;
                    }
                    if (e.crc, e.size) != (o.crc, o.size) {
                        diffc += 1;
                        bytes += e.size.max(o.size);
                        let a = c.iter().find(|x| x.2).unwrap().0.to_string();
                        let b = c.iter().find(|x| (x.1.crc, x.1.size) == (o.crc, o.size)).unwrap().0.to_string();
                        *pairs.entry((a, b)).or_default() += 1;
                    }
                }
                _ => {}
            }
        }
        nver += 1;
        if diffc > 0 {
            nver_diff += 1;
        }
        max_diff = max_diff.max(diffc);
        max_diff_mb = max_diff_mb.max(bytes as f64 / 1048576.0);
        writeln!(w, "{v},{},{},{multi},{diff},{diffc},{hidden},{:.1},{:.1}", wl.is_some(), unm.join("|"), bytes as f64 / 1048576.0, hbytes as f64 / 1048576.0)?;
        if v == 3840 || v == 3818 || v == 3700 {
            println!("v{v}: unmounted {:?}; paths only in unmounted parts: {hidden}, of which non-identical {:.1} MB; engine-vs-fileId winner content differs: {diffc}", unm, hbytes as f64 / 1048576.0);
        }
    }
    println!("versions {nver}; versions where engine-order winner has different content than highest-fileId winner: {nver_diff}; max paths {max_diff}, max {max_diff_mb:.1} MB");
    let mut pv: Vec<_> = pairs.into_iter().collect();
    pv.sort_by_key(|x| std::cmp::Reverse(x.1));
    println!("conflicting pairs (engine winner part vs old-rule winner part), summed over versions:");
    for ((a, b), n) in pv.iter().take(10) {
        println!("  {a:<16} beats {b:<16} {n}");
    }
    let mut hv: Vec<_> = hidden_names.into_iter().collect();
    hv.sort_by_key(|x| std::cmp::Reverse(x.1));
    println!("paths present only in unmounted parts (summed over versions), by part: {hv:?}");
    Ok(())
}

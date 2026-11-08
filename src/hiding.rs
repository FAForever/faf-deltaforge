//! Hiding question: retail archives that FAF's init no longer mounts. Which retail entries are
//! lost to the game (not provided by any mounted FAF part or other mounted retail archive)?
use anyhow::Result;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use crate::faf::{build, Model};
use crate::inventory::Entry;

pub(crate) fn scd_whitelist(text: &str) -> Option<HashSet<String>> {
    let q = |l: &str| -> Vec<String> { l.split('"').skip(1).step_by(2).map(|s| s.to_lowercase()).collect() };
    if text.contains("allowedAssetsScd") {
        let mut s = HashSet::new();
        for l in text.lines() {
            let t = l.trim_start();
            if t.starts_with("allowedAssetsScd[") && t.contains("= true") {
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

pub(crate) fn nx2_whitelist(text: &str) -> Option<HashSet<String>> {
    let q = |l: &str| -> Vec<String> { l.split('"').skip(1).step_by(2).map(|s| s.to_lowercase()).collect() };
    if text.contains("allowedAssetsNxy") {
        return Some(text.lines().map(|l| l.trim_start()).filter(|t| t.starts_with("allowedAssetsNxy[") && t.contains("= true")).flat_map(&q).collect());
    }
    if let Some(i) = text.find("whitelist =") {
        let rest = &text[i..];
        let end = rest.find('}')?;
        return Some(rest[..end].lines().flat_map(q).collect());
    }
    None
}

pub fn run(dir: &Path, files_csv: &Path, logical_csv: &Path, baselines: &[PathBuf], out: &Path) -> Result<()> {
    let Model { rows, logical, parts, id_names, .. } = build(dir, files_csv, logical_csv, baselines, false)?;
    // Steam retail entries per gamedata archive
    let mut arch: BTreeMap<String, Vec<(String, u64)>> = BTreeMap::new();
    for l in std::io::BufReader::new(std::fs::File::open(&baselines[0])?).lines() {
        let e: Entry = serde_json::from_str(&l?)?;
        if let Some(en) = &e.entry {
            if e.file.starts_with("gamedata/") && e.file.ends_with(".scd") {
                arch.entry(e.file.trim_start_matches("gamedata/").to_lowercase()).or_default().push((en.to_lowercase(), e.size));
            }
        }
    }
    eprintln!("{} retail archives: {:?}", arch.len(), arch.iter().map(|(k, v)| (k.as_str(), v.len())).collect::<Vec<_>>());
    let mut by_version: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    for (i, r) in rows.iter().enumerate() {
        by_version.entry(r.version).or_default().push(i);
    }
    let mut current: BTreeMap<u32, usize> = BTreeMap::new();
    let mut w = std::io::BufWriter::new(std::fs::File::create(out.join("hiding.csv"))?);
    writeln!(w, "version,unmounted_scds,hidden_entries,hidden_mb,provided_by_faf,lost_entries,lost_mb")?;
    let mut cache: HashMap<String, (Option<HashSet<String>>, Option<HashSet<String>>)> = HashMap::new();
    let mut last = (None, None);
    let show = [3626u32, 3721, 3750, 3818, 3840];
    for (&v, idxs) in &by_version {
        for &i in idxs {
            current.insert(rows[i].file_id, i);
        }
        let wl = match current.get(&2) {
            Some(&ri) => {
                let n = rows[ri].name.clone();
                if !cache.contains_key(&n) {
                    // an unreadable init must not silently mean "mount everything"
                    let t = anyhow::Context::with_context(std::fs::read_to_string(dir.join(&n)), || format!("init file {n}"))?;
                    cache.insert(n.clone(), (scd_whitelist(&t), nx2_whitelist(&t)));
                }
                cache[&n].clone()
            }
            None => last.clone(),
        };
        last = wl.clone();
        // paths provided by mounted FAF parts
        let mut faf: HashSet<&str> = HashSet::new();
        for (fid, &ri) in &current {
            let Some(n) = logical.get(fid).map(|n| n.to_lowercase()) else { continue };
            if !n.ends_with(".nx2") || wl.1.as_ref().is_some_and(|s| !s.contains(&n)) {
                continue;
            }
            for it in &parts[ri].items {
                faf.insert(id_names[it.path as usize].as_str());
            }
        }
        let mounted = |a: &str| wl.0.as_ref().is_none_or(|s| s.contains(a));
        let mut vis: HashSet<&str> = faf.clone();
        for (a, es) in &arch {
            if mounted(a) {
                vis.extend(es.iter().map(|e| e.0.as_str()));
            }
        }
        let unm: Vec<&str> = arch.keys().filter(|a| !mounted(a)).map(|a| a.as_str()).collect();
        let (mut hid, mut hid_b, mut prov, mut lost, mut lost_b) = (0, 0u64, 0, 0, 0u64);
        let mut lost_by: BTreeMap<&str, (usize, u64)> = BTreeMap::new();
        let mut lost_ext: BTreeMap<String, (usize, u64)> = BTreeMap::new();
        for a in &unm {
            for (e, sz) in &arch[*a] {
                hid += 1;
                hid_b += sz;
                if vis.contains(e.as_str()) {
                    prov += 1;
                } else {
                    lost += 1;
                    if v == 3840 && *a != "editor.scd" { println!("    lost entry {a}: {e} ({sz} B)"); }
                    lost_b += sz;
                    let x = lost_by.entry(a).or_default();
                    x.0 += 1;
                    x.1 += sz;
                    let ext = e.rsplit('.').next().unwrap_or("").to_string();
                    let y = lost_ext.entry(ext).or_default();
                    y.0 += 1;
                    y.1 += sz;
                }
            }
        }
        writeln!(w, "{v},{},{hid},{:.1},{prov},{lost},{:.1}", unm.join("|"), hid_b as f64 / 1048576.0, lost_b as f64 / 1048576.0)?;
        if show.contains(&v) || v == 3638 {
            println!("v{v}: unmounted retail archives {:?}", unm);
            println!("  entries in them: {hid} ({:.1} MB); provided anyway by FAF/other mounted archives: {prov}; LOST to the game: {lost} ({:.1} MB)", hid_b as f64 / 1048576.0, lost_b as f64 / 1048576.0);
            for (a, (n, b)) in &lost_by {
                println!("    lost from {a}: {n} entries, {:.1} MB", *b as f64 / 1048576.0);
            }
            let mut ex: Vec<_> = lost_ext.iter().collect();
            ex.sort_by_key(|x| std::cmp::Reverse(x.1 .1));
            println!("    by extension: {:?}", ex.iter().take(6).map(|(k, v)| (k.as_str(), v.0, (v.1 as f64 / 1048576.0 * 10.0).round() / 10.0)).collect::<Vec<_>>());
        }
    }
    Ok(())
}

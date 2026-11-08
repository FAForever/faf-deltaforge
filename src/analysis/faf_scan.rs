//! `scan-faf` (phase 2 report): integrity of the legacy files, per-version overlay sizes, change
//! frequency per path and retroactive copies.
use anyhow::Result;
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use crate::legacy::history::{Class, Item, Model};
use crate::legacy::Inputs;
use crate::util::mb;

pub fn run(inp: &Inputs, out: &Path, check_md5: bool) -> Result<()> {
    std::fs::create_dir_all(out)?;
    let dir: &Path = &inp.legacy_dir;
    let Model { rows, logical, parts, id_names, id_in_base } = inp.model(check_md5)?;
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

//! Where do the retail bytes in FAF exe builds come from that the client's own retail exe lacks?
//! Per build and edition: (A) in other files of the client's own install (locally usable as extra
//! patch source), (B) only in the other edition (cannot be sourced locally = real leak).
use anyhow::Result;
use md5::{Digest, Md5};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use crate::leak::{covered, windows};
use crate::legacy::Inputs;
use crate::legacy::retail::Entry;

/// PE sections as (name, file offset start, end). Empty if `b` is not a PE file.
fn sections(b: &[u8]) -> Vec<(String, u64, u64)> {
    let u16at = |o: usize| b.get(o..o + 2).map(|x| u16::from_le_bytes(x.try_into().unwrap()) as usize);
    let u32at = |o: usize| b.get(o..o + 4).map(|x| u32::from_le_bytes(x.try_into().unwrap()) as u64);
    let parse = || -> Option<Vec<(String, u64, u64)>> {
        let pe = u32at(0x3c)? as usize;
        if b.get(pe..pe + 4)? != b"PE\0\0" {
            return None;
        }
        let (n, opt) = (u16at(pe + 6)?, u16at(pe + 20)?);
        (0..n)
            .map(|i| {
                let o = pe + 24 + opt + i * 40;
                let name = String::from_utf8_lossy(b.get(o..o + 8)?).trim_end_matches('\0').to_string();
                Some((name, u32at(o + 20)?, u32at(o + 20)? + u32at(o + 16)?))
            })
            .collect()
    };
    parse().unwrap_or_default()
}

pub fn run(inp: &Inputs, out: &Path, mdiv: u64) -> Result<()> {
    let Inputs { legacy_dir: dir, files_csv, baselines, roots, .. } = inp;
    crate::leak::check_mdiv(mdiv)?;
    let mask = mdiv - 1;
    let mut builds: Vec<(u32, String, String)> = vec![];
    for l in std::io::BufRead::lines(BufReader::new(File::open(files_csv)?)) {
        let c: Vec<String> = l?.trim().split(',').map(|s| s.to_string()).collect();
        if c.len() >= 6 && c[1] == "1" {
            builds.push((c[2].parse()?, c[3].clone(), c[4].to_lowercase()));
        }
    }
    builds.sort();
    let mut data: Vec<(u32, Vec<u8>)> = vec![];
    for (v, name, md5) in &builds {
        let b = std::fs::read(dir.join(name))?;
        let got: String = Md5::digest(&b).iter().map(|x| format!("{x:02x}")).collect();
        if got == *md5 {
            data.push((*v, b));
        }
    }
    if data.is_empty() {
        anyhow::bail!("no exe builds with a matching md5 in {}", files_csv.display());
    }
    if baselines.len() != 2 {
        anyhow::bail!("exe-leak compares exactly two editions (steam, gog); got {} baselines", baselines.len());
    }
    // target windows per build
    let hits: Vec<Vec<(u64, u64)>> = data
        .par_iter()
        .map(|(_, b)| {
            let mut v = vec![];
            windows(&b[..], mask, &mut |p, m| v.push((p, m))).unwrap();
            v
        })
        .collect();
    // flags: bit0 steam exe, bit1 gog exe, bit2 steam other, bit3 gog other; plus a file name for "other"
    let mut map: HashMap<u64, (u8, [u32; 2])> = HashMap::new();
    for h in &hits {
        for (_, m) in h {
            map.entry(*m).or_insert((0, [u32::MAX; 2]));
        }
    }
    log::info!("{} builds, {} distinct target windows", data.len(), map.len());
    let mut fnames: Vec<String> = vec![];
    if roots.len() != baselines.len() {
        anyhow::bail!("{} roots for {} baselines; give one root per baseline, same order", roots.len(), baselines.len());
    }
    for (ed, (root, jl)) in roots.iter().zip(baselines).enumerate() {
        let mut groups: BTreeMap<String, Vec<Option<String>>> = BTreeMap::new();
        for l in std::io::BufRead::lines(BufReader::new(File::open(jl)?)) {
            let e: Entry = serde_json::from_str(&l?)?;
            groups.entry(e.file.clone()).or_default().push(e.entry.clone());
        }
        let groups: Vec<_> = groups.into_iter().collect();
        let base = fnames.len() as u32;
        fnames.extend(groups.iter().map(|g| format!("{}:{}", ["steam", "gog"][ed], g.0)));
        let found: Vec<Vec<u64>> = groups
            .par_iter()
            .map(|(file, entries)| -> Result<Vec<u64>> {
                let p = root.join(file);
                let mut v = vec![];
                let mut f = |_: u64, m: u64| {
                    if map.contains_key(&m) {
                        v.push(m)
                    }
                };
                if entries.iter().all(|e| e.is_none()) {
                    windows(BufReader::new(File::open(&p)?), mask, &mut f)?;
                } else {
                    let mut z = zip::ZipArchive::new(BufReader::new(File::open(&p)?))?;
                    for e in entries.iter().flatten() {
                        windows(z.by_name(e)?, mask, &mut f)?;
                    }
                }
                Ok(v)
            })
            .collect::<Result<_>>()?;
        for (gi, v) in found.iter().enumerate() {
            let is_exe = groups[gi].0 == "bin/SupremeCommander.exe";
            for m in v {
                let e = map.get_mut(m).unwrap();
                if is_exe {
                    e.0 |= 1 << ed;
                } else {
                    e.0 |= 1 << (2 + ed);
                    if e.1[ed] == u32::MAX {
                        e.1[ed] = base + gi as u32;
                    }
                }
            }
        }
    }
    println!("per build: retail-matching bytes NOT in client's own exe (KB): A = in client's other files, B = only in the other edition");
    println!("{:>6} | {:>10} {:>8} {:>8} | {:>10} {:>8} {:>8}", "build", "steam:tot", "A", "B", "gog:tot", "A", "B");
    let mut sums = [[0u64; 3]; 2];
    let mut src_a: [HashMap<u32, u64>; 2] = Default::default();
    let n = data.len();
    for (i, (v, _)) in data.iter().enumerate() {
        let mut row = String::new();
        for e in 0..2usize {
            let (own_exe, own_oth) = (1u8 << e, 1u8 << (2 + e));
            let (mut a, mut bb) = (vec![], vec![]);
            for (p, m) in &hits[i] {
                let (f, ids) = map[m];
                if f == 0 || f & own_exe != 0 {
                    continue;
                }
                if f & own_oth != 0 {
                    a.push(*p);
                    *src_a[e].entry(ids[e]).or_default() += 1;
                } else {
                    bb.push(*p);
                }
            }
            let (ca, cb) = (covered(&a), covered(&bb));
            sums[e][0] += ca + cb;
            sums[e][1] += ca;
            sums[e][2] += cb;
            row += &format!(" | {:>10.1} {:>8.1} {:>8.1}", (ca + cb) as f64 / 1024.0, ca as f64 / 1024.0, cb as f64 / 1024.0);
        }
        if i % 20 == 0 || i == n - 1 {
            println!("{v:>6}{row}");
        }
    }
    for e in 0..2 {
        println!(
            "mean {}: total {:.1} KB, A {:.1} KB (locally sourceable), B {:.1} KB (only other edition)",
            ["steam", "gog"][e],
            sums[e][0] as f64 / n as f64 / 1024.0,
            sums[e][1] as f64 / n as f64 / 1024.0,
            sums[e][2] as f64 / n as f64 / 1024.0
        );
        let mut v: Vec<_> = src_a[e].iter().collect();
        v.sort_by_key(|x| std::cmp::Reverse(*x.1));
        println!("  A comes from (windows summed over builds): {:?}", v.iter().take(6).map(|(k, c)| (fnames[**k as usize].as_str(), **c)).collect::<Vec<_>>());
    }
    // B regions of the newest build, per section
    let (v, b) = data.last().unwrap();
    let secs = sections(b);
    for e in 0..2usize {
        let (own_exe, own_oth) = (1u8 << e, 1u8 << (2 + e));
        let mut pos: Vec<u64> = hits[n - 1].iter().filter(|(_, m)| { let f = map[m].0; f != 0 && f & own_exe == 0 && f & own_oth == 0 }).map(|x| x.0).collect();
        pos.sort();
        println!("build {v}, client {}: B regions by PE section:", ["steam", "gog"][e]);
        let mut per: BTreeMap<String, Vec<u64>> = BTreeMap::new();
        for p in &pos {
            let s = secs.iter().find(|s| *p >= s.1 && *p < s.2).map(|s| s.0.clone()).unwrap_or("(header/other)".into());
            per.entry(s).or_default().push(*p);
        }
        for (s, ps) in &per {
            let size = secs.iter().find(|x| &x.0 == s).map(|x| x.2 - x.1).unwrap_or(0);
            println!("  {s:<16} {:>8.1} KB of {:>8.1} KB section", covered(ps) as f64 / 1024.0, size as f64 / 1024.0);
        }
    }
    let _ = out;
    Ok(())
}

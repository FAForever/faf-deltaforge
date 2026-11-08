//! Build overlay-only manifests per FAF version (path, sha256, size) and measure how well
//! they compress: full (.json.zst) and as zstd patch-from deltas against the previous version.
use anyhow::{anyhow, Result};
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use zstd::zstd_safe::{CCtx, CParameter, DCtx};

use crate::faf::{build, Class, Item, Model};

fn compress(src: &[u8], prefix: Option<&[u8]>, level: i32) -> Result<Vec<u8>> {
    let mut c = CCtx::create();
    c.set_parameter(CParameter::CompressionLevel(level)).map_err(|e| anyhow!("{e}"))?;
    c.set_parameter(CParameter::WindowLog(26)).map_err(|e| anyhow!("{e}"))?;
    if let Some(p) = prefix {
        c.ref_prefix(p).map_err(|e| anyhow!("{e}"))?;
    }
    let mut dst = vec![0u8; zstd::zstd_safe::compress_bound(src.len())];
    let n = c.compress2(&mut dst[..], src).map_err(|e| anyhow!("{e}"))?;
    dst.truncate(n);
    Ok(dst)
}

fn decompress(src: &[u8], prefix: Option<&[u8]>, size: usize) -> Result<Vec<u8>> {
    let mut d = DCtx::create();
    if let Some(p) = prefix {
        d.ref_prefix(p).map_err(|e| anyhow!("{e}"))?;
    }
    let mut dst = vec![0u8; size];
    let n = d.decompress(&mut dst[..], src).map_err(|e| anyhow!("{e}"))?;
    dst.truncate(n);
    Ok(dst)
}

fn sha256_hex(mut r: impl Read) -> Result<String> {
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let k = r.read(&mut buf)?;
        if k == 0 {
            break;
        }
        h.update(&buf[..k]);
    }
    Ok(format!("sha256:{}", h.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>()))
}

fn pct(v: &[usize], p: f64) -> usize {
    v[((v.len() - 1) as f64 * p) as usize]
}

/// Overlay-only manifest (non-identical entries, sorted by path) for every manifest-changing version.
///
/// Measurement model, not the engine's mount rule: the highest fileId wins a path conflict and every part
/// counts, including parts the init never mounts (`faforever.faf`, `modules.nx2`/`schook.nx2` later).
/// `mount-check` showed that the winner is the same as under the engine rule (first mounted wins), so the
/// only bias is that unmounted parts are included: about 10.8 MB of overlay at 3840 that the game never
/// sees (DESIGN-NEXT.md, mount order). The numbers recorded so far were made with this model. `publish`
/// and `verify` (`proto::plan`) use the engine rule.
pub fn resolve(rows: &[crate::faf::Row], parts: &[crate::faf::Part], id_names: &[String]) -> Vec<(u32, Vec<(Item, usize)>)> {
    let mut by_version: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    for (i, r) in rows.iter().enumerate() {
        by_version.entry(r.version).or_default().push(i);
    }
    let mut current: BTreeMap<u32, usize> = BTreeMap::new();
    let mut manifests: Vec<(u32, Vec<(Item, usize)>)> = vec![];
    for (&v, idxs) in &by_version {
        for &i in idxs {
            current.insert(rows[i].file_id, i);
        }
        let mut cur: HashMap<u32, (Item, usize)> = HashMap::new();
        for &ri in current.values() {
            for it in &parts[ri].items {
                cur.insert(it.path, (*it, ri));
            }
        }
        let mut v_items: Vec<(Item, usize)> = cur.into_values().filter(|(it, _)| it.class != Class::Identical).collect();
        v_items.sort_by(|a, b| id_names[a.0.path as usize].cmp(&id_names[b.0.path as usize]));
        manifests.push((v, v_items));
    }

    manifests
}

pub fn run(dir: &Path, files_csv: &Path, logical_csv: &Path, baselines: &[std::path::PathBuf], work: &Path, out: &Path, level: i32) -> Result<()> {
    let Model { rows, parts, id_names, .. } = build(dir, files_csv, logical_csv, baselines, false)?;

    let manifests = resolve(&rows, &parts, &id_names);

    // --- sha256 of each distinct (crc,size) overlay content, decompressing each part once
    let mut need: HashMap<(u32, u64), (usize, u32)> = HashMap::new();
    for (_, items) in &manifests {
        for (it, ri) in items {
            need.entry((it.crc, it.size)).or_insert((*ri, it.zidx));
        }
    }
    let mut per_part: HashMap<usize, Vec<((u32, u64), u32)>> = HashMap::new();
    for (k, (ri, z)) in &need {
        per_part.entry(*ri).or_default().push((*k, *z));
    }
    eprintln!("hashing {} distinct contents in {} parts ...", need.len(), per_part.len());
    let hashed: Vec<Vec<((u32, u64), String)>> = per_part
        .par_iter()
        .map(|(ri, list)| -> Result<Vec<_>> {
            let mut z = zip::ZipArchive::new(BufReader::new(File::open(dir.join(&rows[*ri].name))?))?;
            list.iter().map(|(k, zi)| Ok((*k, sha256_hex(z.by_index(*zi as usize)?)?))).collect()
        })
        .collect::<Result<_>>()?;
    let sha: HashMap<(u32, u64), String> = hashed.into_iter().flatten().collect();

    // --- write + compress
    std::fs::create_dir_all(work.join("manifests"))?;
    let mut csv = BufWriter::new(File::create(out.join("manifest_sizes.csv"))?);
    writeln!(csv, "version,entries,json_bytes,full_zst,delta_zst")?;
    let mut prev: Option<Vec<u8>> = None;
    let (mut fulls, mut deltas, mut raws, mut entries) = (vec![], vec![], vec![], vec![]);
    for (v, items) in &manifests {
        let mut j = format!("{{\"version\":{v},\"overlay_of\":\"retail\",\"files\":[\n");
        for (n, (it, _)) in items.iter().enumerate() {
            j.push_str(&format!(
                "{{\"path\":{},\"hash\":\"{}\",\"size\":{}}}{}\n",
                serde_json::to_string(&id_names[it.path as usize])?,
                sha[&(it.crc, it.size)],
                it.size,
                if n + 1 < items.len() { "," } else { "" }
            ));
        }
        j.push_str("]}\n");
        let jb = j.into_bytes();
        let full = compress(&jb, None, level)?;
        let delta = match &prev {
            Some(p) => {
                let d = compress(&jb, Some(p), level)?;
                assert_eq!(decompress(&d, Some(p), jb.len())?, jb, "delta roundtrip v{v}");
                d.len()
            }
            None => full.len(),
        };
        std::fs::write(work.join(format!("manifests/{v}.json.zst")), &full)?;
        writeln!(csv, "{v},{},{},{},{delta}", items.len(), jb.len(), full.len())?;
        raws.push(jb.len());
        fulls.push(full.len());
        deltas.push(delta);
        entries.push(items.len());
        prev = Some(jb);
    }
    drop(csv);

    let n = fulls.len();
    let tot = |v: &[usize]| v.iter().sum::<usize>() as f64 / 1048576.0;
    let (lv, lf, ld, lr) = (manifests[n - 1].0, fulls[n - 1], deltas[n - 1], raws[n - 1]);
    println!("manifests: {n} versions, zstd level {level}");
    println!("latest (v{lv}): {} entries, json {:.2} MB, full .zst {:.0} KB, delta .zst {:.1} KB", entries[n - 1], lr as f64 / 1048576.0, lf as f64 / 1024.0, ld as f64 / 1024.0);
    let mut sd = deltas[1..].to_vec();
    sd.sort();
    println!("delta vs previous version: median {:.1} KB, p95 {:.1} KB, max {:.1} KB", pct(&sd, 0.5) as f64 / 1024.0, pct(&sd, 0.95) as f64 / 1024.0, *sd.last().unwrap() as f64 / 1024.0);
    let mut sf = fulls.clone();
    sf.sort();
    println!("full .zst: median {:.0} KB, max {:.0} KB", pct(&sf, 0.5) as f64 / 1024.0, *sf.last().unwrap() as f64 / 1024.0);
    println!("all versions: raw json {:.0} MB; all fulls {:.0} MB; all deltas {:.1} MB (+1 full)", tot(&raws), tot(&fulls), tot(&deltas));
    println!("wrote {}/manifest_sizes.csv; compressed manifests in {}/manifests", out.display(), work.display());
    Ok(())
}

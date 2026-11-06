//! Prototype server (`publish`), client (`install`) and end-to-end check (`verify`).
//!
//! Repository layout (static files, any web server can host it):
//!   manifests/<version>.json   overlay manifest: path -> hash + recipes, mounted retail archives
//!   blobs/<sha256 hex>         recipe payloads (zstd frames / zstd patches / bsdiff patches)
//! The client never modifies the retail install: it builds a content store and a tree per version
//! in its work directory (store/<hex>, trees/<version>/<path>, trees/<version>/mounts.json).
use anyhow::{anyhow, bail, Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

use crate::faf::{build, Class, Item, Model};
use crate::hiding::{nx2_whitelist, scd_whitelist};
use crate::inventory::Entry;
use crate::remote::Repo;
use crate::simulate::{load_extra, read_zip_entry, read_zip_idx, zpatch_bytes};

const EXE_PATH: &str = "bin/forgedalliance.exe";

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Recipe {
    /// "zstd" (full), "zstd-patch", "bsdiff", "copy"
    pub codec: String,
    /// ordered content hashes the client needs (retail entries or earlier store content)
    pub sources: Vec<String>,
    pub blob: Option<String>,
    pub blob_size: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct MEntry {
    pub path: String,
    pub hash: String,
    pub size: u64,
    pub recipes: Vec<Recipe>,
}

#[derive(Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    pub version: u32,
    /// retail archives (gamedata/<name>) the engine mounts in this version, in mount order
    pub mounted_retail: Vec<String>,
    pub entries: Vec<MEntry>,
    /// intermediate nodes that recipe chains need (content that is not part of this version, e.g. earlier exe builds)
    #[serde(default)]
    pub aux: Vec<MEntry>,
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}
fn sha(b: &[u8]) -> String {
    format!("sha256:{}", hex(&Sha256::digest(b)))
}
fn hexpart(h: &str) -> &str {
    h.trim_start_matches("sha256:")
}

fn bsdiff_bytes(src: &[u8], dst: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    qbsdiff::Bsdiff::new(src, dst).compression_level(9).compare(&mut out)?;
    Ok(out)
}

fn read_loose_or_entry(root: &Path, file: &str, entry: &Option<String>) -> Result<Vec<u8>> {
    let p = root.join(file);
    match entry {
        Some(e) => read_zip_entry(&p, e),
        None => Ok(std::fs::read(&p)?),
    }
}

// ---------------------------------------------------------------- mount plan (shared)

struct Plan {
    /// mounted FAF nx2 parts: (logical name, row index), engine order (first wins)
    faf: Vec<(String, usize)>,
    /// mounted retail archives (lowercase name under gamedata/), engine order
    scds: Vec<String>,
}

fn current_rows(model: &Model, v: u32) -> BTreeMap<u32, usize> {
    let mut cur: BTreeMap<u32, usize> = BTreeMap::new();
    for (i, r) in model.rows.iter().enumerate() {
        if r.version <= v && cur.get(&r.file_id).map_or(true, |&j| model.rows[j].version < r.version) {
            cur.insert(r.file_id, i);
        }
    }
    cur
}

fn plan(model: &Model, dir: &Path, v: u32, retail_scds: &[String]) -> (Plan, BTreeMap<u32, usize>) {
    let cur = current_rows(model, v);
    let text = cur.get(&2).and_then(|&ri| std::fs::read_to_string(dir.join(&model.rows[ri].name)).ok()).unwrap_or_default();
    let (swl, nwl) = (scd_whitelist(&text), nx2_whitelist(&text));
    let mut faf: Vec<(String, usize)> = cur
        .iter()
        .filter_map(|(fid, &ri)| {
            let n = model.logical.get(fid)?.to_lowercase();
            if !n.ends_with(".nx2") || model.parts[ri].items.is_empty() || nwl.as_ref().map_or(false, |s| !s.contains(&n)) {
                return None;
            }
            Some((n, ri))
        })
        .collect();
    faf.sort();
    let mut scds: Vec<String> = retail_scds.iter().filter(|a| swl.as_ref().map_or(true, |s| s.contains(*a))).cloned().collect();
    scds.sort();
    (Plan { faf, scds }, cur)
}

// ---------------------------------------------------------------- retail index (per edition)

struct Retail {
    entries: Vec<Entry>,
    by_hash: HashMap<String, usize>,         // hash -> entry index (first)
    by_path: HashMap<String, String>,        // lowercase entry path -> hash (first)
    by_loc: HashMap<(String, String), String>, // (file, entry) -> hash
    by_crc: HashMap<(u32, u64), String>,
    scds: Vec<String>,
    vis: HashMap<String, HashMap<String, String>>, // archive name -> (lowercase path -> hash)
}

impl Retail {
    fn new(entries: Vec<Entry>) -> Retail {
        let mut r = Retail { entries: vec![], by_hash: HashMap::new(), by_path: HashMap::new(), by_loc: HashMap::new(), by_crc: HashMap::new(), scds: vec![], vis: HashMap::new() };
        for (i, e) in entries.iter().enumerate() {
            r.by_hash.entry(e.hash.clone()).or_insert(i);
            if let Some(en) = &e.entry {
                r.by_path.entry(en.to_lowercase()).or_insert(e.hash.clone());
                r.by_loc.insert((e.file.clone(), en.clone()), e.hash.clone());
                if let Some(c) = e.crc32 {
                    r.by_crc.entry((c, e.size)).or_insert(e.hash.clone());
                }
                if e.file.starts_with("gamedata/") && e.file.ends_with(".scd") {
                    let a = e.file.trim_start_matches("gamedata/").to_lowercase();
                    r.vis.entry(a).or_default().entry(en.to_lowercase()).or_insert(e.hash.clone());
                }
            } else {
                // loose file: derived_sources.csv names these as (file, "")
                r.by_loc.insert((e.file.clone(), String::new()), e.hash.clone());
            }
        }
        r.scds = r.vis.keys().cloned().collect();
        r.entries = entries;
        r
    }
    fn load(p: &Path) -> Result<Retail> {
        let mut v = vec![];
        for l in BufReader::new(File::open(p).with_context(|| p.display().to_string())?).lines() {
            v.push(serde_json::from_str::<Entry>(&l?)?);
        }
        Ok(Retail::new(v))
    }
    fn visible(&self, scds: &[String]) -> HashMap<String, String> {
        let mut m: HashMap<String, String> = HashMap::new();
        for a in scds {
            if let Some(f) = self.vis.get(a) {
                for (p, h) in f {
                    m.entry(p.clone()).or_insert(h.clone());
                }
            }
        }
        m
    }
    fn read(&self, root: &Path, hash: &str) -> Result<Vec<u8>> {
        let e = &self.entries[*self.by_hash.get(hash).ok_or_else(|| anyhow!("retail content {hash} not found"))?];
        read_loose_or_entry(root, &e.file, &e.entry)
    }
}

// ---------------------------------------------------------------- publish

#[derive(Clone)]
enum Loc {
    Zip(usize, u32),
    File(String),
}

struct Job {
    crc: u32,
    path: String,
    hash: String,
    size: u64,
    loc: Loc,
    exe: bool,
    /// exe only: also emit the retail-anchor recipes (otherwise only the previous-build chain)
    anchor: bool,
    prev: Option<(String, Loc)>,
}

fn read_loc(dir: &Path, rows: &[crate::faf::Row], l: &Loc) -> Result<Vec<u8>> {
    match l {
        Loc::Zip(ri, z) => read_zip_idx(&dir.join(&rows[*ri].name), *z),
        Loc::File(n) => Ok(std::fs::read(dir.join(n))?),
    }
}

/// Compliance gate: per recipe, the retail bytes (any edition) that the blob would have to carry because
/// the recipe's own sources do not contain them. Measured with the sampled rolling-hash windows of
/// `compliance` (lower bound: only runs of about 200 B or more are detected).
pub struct GateCfg {
    pub enabled: bool,
    pub mdiv: u64,
    /// budget per overlay recipe (bytes)
    pub max_leak: u64,
    /// budget per exe recipe (bytes)
    pub max_leak_exe: u64,
    /// publish anyway, listing violations (recipes over budget are still dropped)
    pub allow_violations: bool,
    pub report: PathBuf,
}

pub struct SignCfg {
    /// release signing key (hex file); None = write an unsigned index (clients must use --insecure)
    pub key: Option<PathBuf>,
    pub repo_id: String,
    pub valid_days: u64,
}

struct Gate {
    keys: Vec<u64>,
    ids: Vec<u32>,
    srcs: Vec<(usize, String, Option<String>)>,
    mask: u64,
}

pub fn publish(dir: &Path, files_csv: &Path, logical_csv: &Path, baselines: &[PathBuf], roots: &[PathBuf], derived_csv: &Path, repo: &Path, versions: &[u32], level: i32, gc: &GateCfg, anchor_every: u32, sc: &SignCfg) -> Result<()> {
    let gate: Option<Gate> = if gc.enabled {
        eprintln!("building retail window index for the compliance gate (1/{}) ...", gc.mdiv);
        let ix = crate::compliance::build_index(baselines, roots, gc.mdiv)?;
        Some(Gate { keys: ix.keys, ids: ix.ids, srcs: ix.srcs, mask: gc.mdiv - 1 })
    } else {
        None
    };
    struct Leak {
        path: String,
        hash: String,
        codec: String,
        size: u64,
        leak: u64,
        budget: u64,
        exe: bool,
    }
    let leaks: std::sync::Mutex<Vec<Leak>> = std::sync::Mutex::new(vec![]);
    let model = build(dir, files_csv, logical_csv, baselines, false)?;
    let retail: Vec<Retail> = baselines.iter().map(|b| Retail::load(b)).collect::<Result<_>>()?;
    let extra = load_extra(derived_csv)?;
    let all_scds: Vec<String> = {
        let mut s: HashSet<String> = HashSet::new();
        for r in &retail {
            s.extend(r.scds.iter().cloned());
        }
        s.into_iter().collect()
    };
    std::fs::create_dir_all(repo.join("blobs"))?;
    std::fs::create_dir_all(repo.join("manifests"))?;
    let mut versions = versions.to_vec();
    versions.sort();

    // ---- pass 1: winners per version, content hashes
    struct VPlan {
        v: u32,
        mounted: Vec<String>,
        winners: Vec<(String, Item, usize)>, // path, item, part row
        exe: Option<usize>,
    }
    let mut vplans: Vec<VPlan> = vec![];
    let mut to_hash: HashMap<(u32, u64), (usize, u32)> = HashMap::new();
    for &v in &versions {
        let (pl, cur) = plan(&model, dir, v, &all_scds);
        let mut win: HashMap<u32, (Item, usize)> = HashMap::new();
        for (_, ri) in &pl.faf {
            for it in &model.parts[*ri].items {
                win.entry(it.path).or_insert((*it, *ri));
            }
        }
        let mut winners: Vec<(String, Item, usize)> = win.into_iter().map(|(p, (it, ri))| (model.id_names[p as usize].clone(), it, ri)).collect();
        winners.sort_by(|a, b| a.0.cmp(&b.0));
        for (_, it, ri) in &winners {
            if it.class == Class::New || it.class == Class::Modified {
                to_hash.entry((it.crc, it.size)).or_insert((*ri, it.zidx));
            }
        }
        vplans.push(VPlan { v, mounted: pl.scds, winners, exe: cur.get(&1).copied() });
    }
    eprintln!("hashing {} distinct contents ...", to_hash.len());
    let mut per_part: HashMap<usize, Vec<((u32, u64), u32)>> = HashMap::new();
    for (k, (ri, z)) in &to_hash {
        per_part.entry(*ri).or_default().push((*k, *z));
    }
    let hashed: Vec<Vec<((u32, u64), String)>> = per_part
        .par_iter()
        .map(|(ri, list)| -> Result<Vec<_>> {
            let mut z = zip::ZipArchive::new(BufReader::new(File::open(dir.join(&model.rows[*ri].name))?))?;
            let mut out = vec![];
            for (k, idx) in list {
                let mut f = z.by_index(*idx as usize)?;
                let mut b = Vec::with_capacity(f.size() as usize);
                f.read_to_end(&mut b)?;
                out.push((*k, sha(&b)));
            }
            Ok(out)
        })
        .collect::<Result<_>>()?;
    let hash_of: HashMap<(u32, u64), String> = hashed.into_iter().flatten().collect();
    let content_hash = |it: &Item| -> Option<String> { hash_of.get(&(it.crc, it.size)).cloned().or_else(|| retail.iter().find_map(|r| r.by_crc.get(&(it.crc, it.size)).cloned())) };

    // ---- pass 2: entries per version and jobs
    let mut entries_by_v: Vec<(u32, Vec<(String, String, u64)>)> = vec![];
    let mut jobs: Vec<Job> = vec![];
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut last: HashMap<String, (String, Loc)> = HashMap::new();
    let mut exe_hash: HashMap<usize, (String, u64)> = HashMap::new();
    let mut n_exe = 0usize;
    for vp in &vplans {
        let vis: Vec<HashMap<String, String>> = retail.iter().map(|r| r.visible(&vp.mounted)).collect();
        let mut ents = vec![];
        for (path, it, ri) in &vp.winners {
            let h = content_hash(it).ok_or_else(|| anyhow!("no hash for {path}"))?;
            if vis.iter().all(|m| m.get(path) == Some(&h)) {
                continue; // every edition's mounted retail already provides this exact content
            }
            ents.push((path.clone(), h.clone(), it.size));
            if seen.insert((path.clone(), h.clone())) {
                let prev = last.get(path).filter(|(p, _)| *p != h).cloned();
                jobs.push(Job { crc: it.crc, path: path.clone(), hash: h.clone(), size: it.size, loc: Loc::Zip(*ri, it.zidx), exe: false, anchor: true, prev });
            }
            last.insert(path.clone(), (h, Loc::Zip(*ri, it.zidx)));
        }
        if let Some(ri) = vp.exe {
            let name = model.rows[ri].name.clone();
            let (h, size) = match exe_hash.get(&ri) {
                Some(x) => x.clone(),
                None => {
                    let b = std::fs::read(dir.join(&name))?;
                    let x = (sha(&b), b.len() as u64);
                    exe_hash.insert(ri, x.clone());
                    x
                }
            };
            ents.push((EXE_PATH.to_string(), h.clone(), size));
            if seen.insert((EXE_PATH.to_string(), h.clone())) {
                let prev = last.get(EXE_PATH).filter(|(p, _)| *p != h).cloned();
                let anchor = prev.is_none() || (anchor_every > 0 && n_exe % anchor_every as usize == 0);
                n_exe += 1;
                jobs.push(Job { crc: 0, path: EXE_PATH.into(), hash: h.clone(), size, loc: Loc::File(name.clone()), exe: true, anchor, prev });
            }
            last.insert(EXE_PATH.into(), (h, Loc::File(name)));
        }
        ents.sort();
        entries_by_v.push((vp.v, ents));
    }
    eprintln!("{} versions, {} distinct (path, content) jobs", vplans.len(), jobs.len());

    // ---- pass 3: recipes (parallel)
    let blob_bytes = AtomicU64::new(0);
    let done = AtomicUsize::new(0);
    let blob_dir = repo.join("blobs");
    let put = |data: &[u8]| -> Result<String> {
        let h = sha(data);
        let p = blob_dir.join(hexpart(&h));
        if !p.exists() {
            std::fs::write(&p, data)?;
            blob_bytes.fetch_add(data.len() as u64, Relaxed);
        }
        Ok(h)
    };
    let table: HashMap<(String, String), Vec<Recipe>> = jobs
        .par_iter()
        .map(|j| -> Result<((String, String), Vec<Recipe>)> {
            let content = read_loc(dir, &model.rows, &j.loc)?;
            let mut recipes: Vec<Recipe> = vec![];
            // retail windows found in the target (computed once); a recipe leaks those its sources lack
            let hits: Vec<(u64, u64)> = match &gate {
                Some(g) => {
                    let mut hv = vec![];
                    crate::compliance::windows(&content[..], g.mask, &mut |p, m| {
                        if g.keys.binary_search(&m).is_ok() {
                            hv.push((p, m));
                        }
                    })?;
                    hv
                }
                None => vec![],
            };
            let mut push = |codec: &str, sources: Vec<String>, blob: Vec<u8>, srcb: &[u8]| -> Result<()> {
                if let Some(g) = &gate {
                    if !hits.is_empty() {
                        let mut d: HashSet<u64> = HashSet::new();
                        crate::compliance::windows(srcb, g.mask, &mut |_, m| {
                            d.insert(m);
                        })?;
                        let leak = crate::compliance::covered(&hits.iter().filter(|(_, m)| !d.contains(m)).map(|h| h.0).collect::<Vec<_>>());
                        if leak > 0 {
                            let budget = if j.exe { gc.max_leak_exe } else { gc.max_leak };
                            leaks.lock().unwrap().push(Leak { path: j.path.clone(), hash: j.hash.clone(), codec: codec.into(), size: j.size, leak, budget, exe: j.exe });
                            if leak > budget {
                                if std::env::var("GATE_DEBUG").is_ok() {
                                    eprintln!("GATE {} codec {codec} sources {:?} dict {} B hits {} leak {leak}", j.path, sources, srcb.len(), hits.len());
                                }
                                return Ok(()); // over budget: this recipe is not published
                            }
                        }
                    }
                }
                let h = put(&blob)?;
                recipes.push(Recipe { codec: codec.into(), sources, blob: Some(h), blob_size: blob.len() as u64 });
                Ok(())
            };
            let prev_bytes = match &j.prev {
                Some((_, l)) => Some(read_loc(dir, &model.rows, l)?),
                None => None,
            };
            if j.exe {
                // one bsdiff recipe per distinct retail exe (editions differ), plus previous build
                let mut seen_src: HashSet<String> = HashSet::new();
                for (e, r) in retail.iter().enumerate().filter(|_| j.anchor) {
                    let ex = r.entries.iter().find(|x| x.entry.is_none() && x.file == "bin/SupremeCommander.exe").ok_or_else(|| anyhow!("retail exe missing"))?;
                    if !seen_src.insert(ex.hash.clone()) {
                        continue;
                    }
                    let src = std::fs::read(roots[e].join("bin/SupremeCommander.exe"))?;
                    push("bsdiff", vec![ex.hash.clone()], bsdiff_bytes(&src, &content)?, &src)?;
                }
                if let (Some((ph, _)), Some(pb)) = (&j.prev, &prev_bytes) {
                    push("bsdiff", vec![ph.clone()], bsdiff_bytes(pb, &content)?, pb)?;
                }
            } else {
                // editions that already hold this exact content are served by a copy recipe;
                // for the others, one patch (or full) recipe per distinct dictionary
                let mut distinct: Vec<Vec<String>> = vec![];
                let ex = extra.get(&(j.path.clone(), j.crc, j.size));
                for (e, r) in retail.iter().enumerate().filter(|(_, r)| !r.by_hash.contains_key(&j.hash)) {
                    let mut l: Vec<String> = r.by_path.get(&j.path).cloned().into_iter().collect();
                    for (_, f, en) in ex.map(|v| v.as_slice()).unwrap_or(&[]) {
                        if let Some(h) = r.by_loc.get(&(f.clone(), en.clone())) {
                            if !l.contains(h) {
                                l.push(h.clone());
                            }
                        }
                    }
                    // dictionary repair: while the recipe would leak more than the budget, add the retail
                    // files (of this edition) that contain the uncovered windows
                    if let (Some(g), false) = (&gate, hits.is_empty()) {
                        for _round in 0..8 {
                            let mut dict = vec![];
                            for h in &l {
                                dict.extend(r.read(&roots[e], h)?);
                            }
                            let mut d: HashSet<u64> = HashSet::new();
                            crate::compliance::windows(&dict[..], g.mask, &mut |_, m| {
                                d.insert(m);
                            })?;
                            let unmatched: Vec<(u64, u64)> = hits.iter().filter(|(_, m)| !d.contains(m)).copied().collect();
                            if crate::compliance::covered(&unmatched.iter().map(|h| h.0).collect::<Vec<_>>()) <= gc.max_leak {
                                break;
                            }
                            let mut tally: HashMap<String, usize> = HashMap::new();
                            for (_, m) in &unmatched {
                                if let Ok(i) = g.keys.binary_search(m) {
                                    let (ed, f, en) = &g.srcs[g.ids[i] as usize];
                                    if let Some(h) = retail[*ed].by_loc.get(&(f.clone(), en.clone().unwrap_or_default())) {
                                        if r.by_hash.contains_key(h) && !l.contains(h) {
                                            *tally.entry(h.clone()).or_default() += 1;
                                        }
                                    }
                                }
                            }
                            let mut t: Vec<(String, usize)> = tally.into_iter().collect();
                            t.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
                            if t.is_empty() {
                                break;
                            }
                            l.extend(t.into_iter().take(2).map(|x| x.0));
                        }
                    }
                    if !distinct.contains(&l) {
                        distinct.push(l);
                    }
                }
                for l in distinct {
                    let mut dict = vec![];
                    for h in &l {
                        let (e, r) = retail.iter().enumerate().find(|(_, r)| r.by_hash.contains_key(h)).ok_or_else(|| anyhow!("source {h} not in any baseline"))?;
                        dict.extend(r.read(&roots[e], h)?);
                    }
                    let (codec, base) = if l.is_empty() { ("zstd", zpatch_bytes(&content, None, level)?) } else { ("zstd-patch", zpatch_bytes(&content, Some(&dict), level)?) };
                    let base_len = base.len();
                    push(codec, l.clone(), base, &dict)?;
                    if let (Some((ph, _)), Some(pb)) = (&j.prev, &prev_bytes) {
                        let mut d2 = dict.clone();
                        d2.extend_from_slice(pb);
                        let p = zpatch_bytes(&content, Some(&d2), level)?;
                        if p.len() < base_len {
                            let mut s2 = l.clone();
                            s2.push(ph.clone());
                            push("zstd-patch", s2, p, &d2)?;
                        }
                    }
                }
                if retail.iter().any(|r| r.by_hash.contains_key(&j.hash)) {
                    recipes.push(Recipe { codec: "copy".into(), sources: vec![j.hash.clone()], blob: None, blob_size: 0 });
                }
            }
            let n = done.fetch_add(1, Relaxed) + 1;
            if n % 2000 == 0 {
                eprintln!("  {n}/{} jobs", jobs.len());
            }
            Ok(((j.path.clone(), j.hash.clone()), recipes))
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .collect();

    // ---- compliance gate: report, and make sure every edition still has a standalone recipe
    if gate.is_some() {
        let lk = leaks.into_inner().unwrap();
        let mut w = std::io::BufWriter::new(File::create(&gc.report)?);
        writeln!(w, "path,hash,codec,size,leak_bytes,budget,over_budget")?;
        for l in &lk {
            writeln!(w, "{},{},{},{},{},{},{}", l.path, l.hash, l.codec, l.size, l.leak, l.budget, l.leak > l.budget)?;
        }
        drop(w);
        let over: Vec<&Leak> = lk.iter().filter(|l| l.leak > l.budget).collect();
        let stat = |exe: bool| {
            let v: Vec<&Leak> = lk.iter().filter(|l| l.exe == exe).collect();
            format!("{} recipes with leak > 0, {} >= 1 KB, {} >= 64 KB, max {} B, total {:.2} MB", v.len(), v.iter().filter(|l| l.leak >= 1024).count(), v.iter().filter(|l| l.leak >= 65536).count(), v.iter().map(|l| l.leak).max().unwrap_or(0), v.iter().map(|l| l.leak).sum::<u64>() as f64 / 1048576.0)
        };
        println!("compliance gate (1/{} sampling, lower bound): overlay budget {} B, exe budget {} B", gc.mdiv, gc.max_leak, gc.max_leak_exe);
        println!("  overlay: {}", stat(false));
        println!("  exe:     {}", stat(true));
        println!("  recipes over budget (dropped): {}, report {}", over.len(), gc.report.display());
        // every edition needs a way to build each content from its own retail alone. Overlay recipes must
        // use retail sources directly (no aux nodes are shipped for them); exe recipes may chain through
        // earlier exe builds, which the manifest carries as aux nodes.
        let mut uncovered: Vec<String> = vec![];
        for (e, r) in retail.iter().enumerate() {
            let mut reach: HashSet<&String> = HashSet::new();
            loop {
                let mut grew = false;
                for j in &jobs {
                    if reach.contains(&j.hash) || r.by_hash.contains_key(&j.hash) {
                        continue;
                    }
                    let rs = &table[&(j.path.clone(), j.hash.clone())];
                    let ok = rs.iter().any(|x| x.codec == "copy" || x.sources.iter().all(|h| r.by_hash.contains_key(h) || (j.exe && reach.contains(h))));
                    if ok {
                        reach.insert(&j.hash);
                        grew = true;
                    }
                }
                if !grew {
                    break;
                }
            }
            for j in &jobs {
                if !reach.contains(&j.hash) && !r.by_hash.contains_key(&j.hash) {
                    uncovered.push(format!("{} {} (edition {e})", j.path, j.hash));
                }
            }
        }
        if !uncovered.is_empty() {
            println!("  {} (path, edition) pairs left without a standalone recipe, e.g.:", uncovered.len());
            for u in uncovered.iter().take(10) {
                println!("    {u}");
            }
            if !gc.allow_violations {
                bail!("compliance gate failed: {} recipes over budget leave {} (content, edition) pairs unservable; adjust --max-leak / --max-leak-exe, fix the derived sources, or pass --allow-leak-violations", over.len(), uncovered.len());
            }
        }
    }

    // ---- pass 4: manifests
    let exe_size: HashMap<String, u64> = jobs.iter().filter(|j| j.exe).map(|j| (j.hash.clone(), j.size)).collect();
    let mut index = vec![];
    let mut signed_entries: std::collections::BTreeMap<String, crate::sign::IndexEntry> = Default::default();
    for (vp, (v, ents)) in vplans.iter().zip(&entries_by_v) {
        let m = Manifest {
            format: 1,
            version: *v,
            mounted_retail: vp.mounted.clone(),
            entries: ents.iter().map(|(p, h, s)| MEntry { path: p.clone(), hash: h.clone(), size: *s, recipes: table[&(p.clone(), h.clone())].clone() }).collect(),
            aux: {
                // exe chain: every source that no edition's retail holds is an intermediate node
                let mut aux: Vec<MEntry> = vec![];
                if let Some((_, h, _)) = ents.iter().find(|(p, _, _)| p == EXE_PATH) {
                    let mut seen_aux: HashSet<String> = HashSet::from([h.clone()]);
                    let mut stack = vec![h.clone()];
                    while let Some(cur) = stack.pop() {
                        for r in &table[&(EXE_PATH.to_string(), cur)] {
                            for src in &r.sources {
                                if retail.iter().any(|x| x.by_hash.contains_key(src)) || !seen_aux.insert(src.clone()) {
                                    continue;
                                }
                                let recipes = table.get(&(EXE_PATH.to_string(), src.clone())).ok_or_else(|| anyhow!("chain node {src} has no recipes"))?.clone();
                                aux.push(MEntry { path: EXE_PATH.into(), hash: src.clone(), size: exe_size[src], recipes });
                                stack.push(src.clone());
                            }
                        }
                    }
                }
                aux
            },
        };
        let mb = serde_json::to_vec(&m)?;
        std::fs::write(repo.join("manifests").join(format!("{v}.json")), &mb)?;
        signed_entries.insert(v.to_string(), crate::sign::IndexEntry { sha256: crate::sign::sha_hex(&mb), size: mb.len() as u64 });
        println!("version {v}: {} entries, mounted retail {:?}", m.entries.len(), m.mounted_retail.len());
        index.push(*v);
    }
    match &sc.key {
        Some(kp) => {
            let sk = crate::sign::load_signing_key(kp)?;
            let p = crate::sign::make_index(repo, &sk, &sc.repo_id, sc.valid_days, signed_entries)?;
            println!("signed index.json: repo '{}', sequence {}, {} versions, valid {} days", p.repo_id, p.sequence, p.versions.len(), sc.valid_days);
        }
        None => {
            std::fs::write(repo.join("index.json"), serde_json::to_vec(&index)?)?;
            println!("index.json is UNSIGNED (no --sign-key); clients need --insecure");
        }
    }
    println!("repository {}: {} versions, {:.1} MB of new blobs", repo.display(), index.len(), blob_bytes.load(Relaxed) as f64 / 1048576.0);
    Ok(())
}


// ---------------------------------------------------------------- client

fn load_retail_index(root: &Path, work: &Path, rescan: bool) -> Result<Retail> {
    std::fs::create_dir_all(work)?;
    let idx = work.join("retail_index.jsonl");
    if rescan || !idx.exists() {
        eprintln!("indexing retail install {} ...", root.display());
        let entries = crate::inventory::scan_entries(root)?;
        let mut w = std::io::BufWriter::new(File::create(&idx)?);
        for e in &entries {
            writeln!(w, "{}", serde_json::to_string(e)?)?;
        }
    }
    Retail::load(&idx)
}

fn decode_zstd(blob: &[u8], prefix: Option<&[u8]>, size: usize) -> Result<Vec<u8>> {
    use zstd::zstd_safe::{DCtx, DParameter};
    let mut d = DCtx::create();
    d.set_parameter(DParameter::WindowLogMax(31)).map_err(|e| anyhow!("{e}"))?;
    if let Some(p) = prefix {
        d.ref_prefix(p).map_err(|e| anyhow!("{e}"))?;
    }
    let mut out = vec![0u8; size];
    let n = d.decompress(&mut out[..], blob).map_err(|e| anyhow!("zstd: {e}"))?;
    if n != size {
        bail!("zstd output size {n} != {size}");
    }
    Ok(out)
}


/// Client-side recipe graph: contents are nodes, a recipe builds one node from source nodes. A source is
/// free if the client holds it (retail or content store), otherwise it has to be built by its own recipe.
struct Resolver<'a> {
    repo: &'a Repo,
    retail: &'a Retail,
    retail_root: &'a Path,
    store: &'a Path,
    nodes: HashMap<&'a str, &'a MEntry>,
    n_copy: &'a AtomicUsize,
    n_dl: &'a AtomicUsize,
    dl_bytes: &'a AtomicU64,
    n_hops: &'a AtomicUsize,
}

impl<'a> Resolver<'a> {
    fn have(&self, h: &str) -> bool {
        self.retail.by_hash.contains_key(h) || self.store.join(hexpart(h)).exists()
    }

    /// Download size of the cheapest way to get `h` (0 if held). None if no chain reaches held content.
    fn cost(&self, h: &str, memo: &mut HashMap<String, Option<u64>>, visiting: &mut HashSet<String>) -> Option<u64> {
        if self.have(h) {
            return Some(0);
        }
        if let Some(c) = memo.get(h) {
            return *c;
        }
        if !visiting.insert(h.to_string()) {
            return None; // cycle
        }
        let best = self.nodes.get(h).and_then(|n| n.recipes.iter().filter_map(|r| self.recipe_cost(r, memo, visiting)).min());
        visiting.remove(h);
        memo.insert(h.to_string(), best);
        best
    }

    fn recipe_cost(&self, r: &Recipe, memo: &mut HashMap<String, Option<u64>>, visiting: &mut HashSet<String>) -> Option<u64> {
        let mut c = r.blob_size;
        for s in &r.sources {
            c += self.cost(s, memo, visiting)?;
        }
        Some(c)
    }

    /// Build the content of `h` (verified). Intermediate contents stay in memory and are not stored.
    fn produce(&self, h: &str, path: &str) -> Result<Vec<u8>> {
        self.produce_inner(h, path, &mut HashMap::new(), true)
    }

    fn produce_inner(&self, h: &str, path: &str, memo: &mut HashMap<String, Option<u64>>, top: bool) -> Result<Vec<u8>> {
        let sp = self.store.join(hexpart(h));
        if sp.exists() {
            return Ok(std::fs::read(sp)?);
        }
        if self.retail.by_hash.contains_key(h) {
            return self.retail.read(self.retail_root, h);
        }
        let node = self.nodes.get(h).ok_or_else(|| anyhow!("{path}: no usable recipe (content {h} unknown; verify your game files)"))?;
        let r = node
            .recipes
            .iter()
            .filter_map(|r| self.recipe_cost(r, memo, &mut HashSet::new()).map(|c| (c, r)))
            .min_by_key(|x| x.0)
            .map(|x| x.1)
            .ok_or_else(|| anyhow!("{path}: no usable recipe (missing source content; verify your game files)"))?;
        let mut srcs: Vec<Vec<u8>> = vec![];
        for sh in &r.sources {
            srcs.push(self.produce_inner(sh, path, memo, false)?);
        }
        let out = if r.codec == "copy" {
            self.n_copy.fetch_add(1, Relaxed);
            srcs.swap_remove(0)
        } else {
            let bh = r.blob.as_ref().ok_or_else(|| anyhow!("recipe without blob"))?;
            let blob = self.repo.get(&format!("blobs/{}", hexpart(bh))).with_context(|| format!("blob {bh}"))?;
            if &sha(&blob) != bh {
                bail!("{path}: blob {bh} corrupt");
            }
            self.n_dl.fetch_add(1, Relaxed);
            self.dl_bytes.fetch_add(blob.len() as u64, Relaxed);
            match r.codec.as_str() {
                "zstd" => decode_zstd(&blob, None, node.size as usize)?,
                "zstd-patch" => {
                    let dict: Vec<u8> = srcs.concat();
                    decode_zstd(&blob, Some(&dict), node.size as usize)?
                }
                "bsdiff" => {
                    let mut o = Vec::with_capacity(node.size as usize);
                    qbsdiff::Bspatch::new(&blob)?.apply(&srcs[0], &mut o)?;
                    o
                }
                c => bail!("unknown codec {c}"),
            }
        };
        if sha(&out) != h {
            bail!("{path}: result hash mismatch (codec {})", r.codec);
        }
        if !top {
            self.n_hops.fetch_add(1, Relaxed); // an intermediate content built on the way, not stored
        }
        Ok(out)
    }
}

pub fn install(repo: &Repo, retail_root: &Path, work: &Path, version: u32, cache_mb: u64, rescan: bool, root_pub: Option<&ed25519_dalek::VerifyingKey>) -> Result<()> {
    let t0 = std::time::Instant::now();
    let retail = load_retail_index(retail_root, work, rescan)?;
    let mbytes = repo.get(&format!("manifests/{version}.json")).with_context(|| format!("version {version} is not published in {}", repo.describe()))?;
    match root_pub {
        Some(pk) => {
            let idx = crate::sign::verify_index(repo, pk, work)?;
            let e = idx.versions.get(&version.to_string()).ok_or_else(|| anyhow!("version {version} is not listed in the signed index"))?;
            if crate::sign::sha_hex(&mbytes) != e.sha256 || mbytes.len() as u64 != e.size {
                bail!("manifest {version}.json does not match the signed index (tampered or stale)");
            }
            eprintln!("signature ok: repo '{}', index sequence {}", idx.repo_id, idx.sequence);
        }
        None => eprintln!("WARNING: --insecure, the repository is not verified"),
    }
    let m: Manifest = serde_json::from_slice(&mbytes)?;
    if m.version != version {
        bail!("manifest says version {} but {version} was requested", m.version);
    }
    let store = work.join("store");
    std::fs::create_dir_all(&store)?;
    let (n_store, n_copy, n_dl) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
    let dl_bytes = AtomicU64::new(0);
    let n_hops = AtomicUsize::new(0);
    let in_store = |h: &str, size: u64| store.join(hexpart(h)).metadata().map_or(false, |m| m.len() == size);
    // same content at several paths is fetched once
    let mut seen_h: HashSet<&String> = HashSet::new();
    let uniq: Vec<&MEntry> = m.entries.iter().filter(|e| seen_h.insert(&e.hash)).collect();
    let nodes: HashMap<&str, &MEntry> = m.entries.iter().chain(m.aux.iter()).map(|e| (e.hash.as_str(), e)).collect();
    let ctx = Resolver { repo, retail: &retail, retail_root, store: &store, nodes, n_copy: &n_copy, n_dl: &n_dl, dl_bytes: &dl_bytes, n_hops: &n_hops };
    uniq.par_iter().try_for_each(|e| -> Result<()> {
        let sp = store.join(hexpart(&e.hash));
        if in_store(&e.hash, e.size) {
            File::options().write(true).open(&sp)?.set_modified(std::time::SystemTime::now())?;
            n_store.fetch_add(1, Relaxed);
            return Ok(());
        }
        // cheapest way to build this content from what the client holds, possibly through intermediate
        // contents (recipe chains, e.g. earlier exe builds); only the final result is stored
        let out = ctx.produce(&e.hash, &e.path)?;
        let tmp = store.join(format!("{}.tmp", hexpart(&e.hash)));
        std::fs::write(&tmp, &out)?;
        std::fs::rename(&tmp, &sp)?;
        Ok(())
    })?;
    // tree for this version (disposable): hard links into the content store
    let tree = work.join("trees").join(version.to_string());
    if tree.exists() {
        std::fs::remove_dir_all(&tree)?;
    }
    for e in &m.entries {
        let dst = tree.join(&e.path);
        std::fs::create_dir_all(dst.parent().unwrap())?;
        let src = store.join(hexpart(&e.hash));
        if std::fs::hard_link(&src, &dst).is_err() {
            std::fs::copy(&src, &dst)?;
        }
    }
    let mounts = serde_json::json!({
        "overlay": tree,
        "retail_root": retail_root,
        "retail_archives": m.mounted_retail.iter().map(|a| retail_root.join("gamedata").join(a)).collect::<Vec<_>>(),
    });
    std::fs::write(tree.join("mounts.json"), serde_json::to_vec_pretty(&mounts)?)?;
    // cache: evict least recently used store files that the current version does not use
    let keep: HashSet<String> = m.entries.iter().map(|e| hexpart(&e.hash).to_string()).collect();
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf, bool)> = vec![];
    for f in std::fs::read_dir(&store)? {
        let f = f?;
        let md = f.metadata()?;
        let name = f.file_name().to_string_lossy().into_owned();
        files.push((md.modified()?, md.len(), f.path(), keep.contains(&name)));
    }
    let total: u64 = files.iter().map(|f| f.1).sum();
    let mut evicted = (0usize, 0u64);
    if cache_mb > 0 && total > cache_mb << 20 {
        files.sort_by_key(|f| f.0);
        let mut cur = total;
        for (_, sz, p, used) in &files {
            if cur <= cache_mb << 20 {
                break;
            }
            if !used {
                std::fs::remove_file(p)?;
                cur -= sz;
                evicted.0 += 1;
                evicted.1 += sz;
            }
        }
    }
    println!(
        "installed {version} in {:.1}s: {} entries ({} from store, {} copied from retail, {} downloaded = {:.2} MB, {} intermediate hops); tree {}; store evicted {} files ({:.1} MB)",
        t0.elapsed().as_secs_f64(),
        m.entries.len(),
        n_store.load(Relaxed),
        n_copy.load(Relaxed),
        n_dl.load(Relaxed),
        dl_bytes.load(Relaxed) as f64 / 1048576.0,
        n_hops.load(Relaxed),
        tree.display(),
        evicted.0,
        evicted.1 as f64 / 1048576.0
    );
    Ok(())
}

// ---------------------------------------------------------------- verify

/// End-to-end check: compare the engine-visible file set of the installed tree + retail archives
/// with a reference built straight from the legacy FAF zips + the same retail archives.
pub fn verify(dir: &Path, files_csv: &Path, logical_csv: &Path, baselines: &[PathBuf], retail_root: &Path, work: &Path, version: u32) -> Result<()> {
    let model = build(dir, files_csv, logical_csv, baselines, false)?;
    let retail = load_retail_index(retail_root, work, false)?;
    let (pl, cur) = plan(&model, dir, version, &retail.scds);
    let tree = work.join("trees").join(version.to_string());
    // reference FAF winners
    let mut win: HashMap<u32, (Item, usize)> = HashMap::new();
    for (_, ri) in &pl.faf {
        for it in &model.parts[*ri].items {
            win.entry(it.path).or_insert((*it, *ri));
        }
    }
    let mut per_part: HashMap<usize, Vec<(u32, u32)>> = HashMap::new();
    for (p, (it, ri)) in &win {
        per_part.entry(*ri).or_default().push((*p, it.zidx));
    }
    let hashed: Vec<Vec<(u32, String)>> = per_part
        .par_iter()
        .map(|(ri, list)| -> Result<Vec<_>> {
            let mut z = zip::ZipArchive::new(BufReader::new(File::open(dir.join(&model.rows[*ri].name))?))?;
            let mut out = vec![];
            for (p, idx) in list {
                let mut f = z.by_index(*idx as usize)?;
                let mut b = Vec::with_capacity(f.size() as usize);
                f.read_to_end(&mut b)?;
                out.push((*p, sha(&b)));
            }
            Ok(out)
        })
        .collect::<Result<_>>()?;
    let faf_ref: HashMap<String, String> = hashed.into_iter().flatten().map(|(p, h)| (model.id_names[p as usize].clone(), h)).collect();
    let vis = retail.visible(&pl.scds);
    let mut expected: HashMap<&String, &String> = vis.iter().collect();
    for (p, h) in &faf_ref {
        expected.insert(p, h);
    }
    // actual: tree file if present, else retail
    let tree_files: Vec<String> = walkdir::WalkDir::new(&tree)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file() && e.file_name() != "mounts.json")
        .map(|e| e.path().strip_prefix(&tree).unwrap().to_string_lossy().replace('\\', "/"))
        .collect();
    let tree_hash: HashMap<String, String> = tree_files.par_iter().map(|p| -> Result<(String, String)> { Ok((p.clone(), sha(&std::fs::read(tree.join(p))?))) }).collect::<Result<Vec<_>>>()?.into_iter().collect();
    let (mut ok, mut bad) = (0usize, vec![]);
    for (p, exp) in &expected {
        let got = tree_hash.get(p.as_str()).or_else(|| vis.get(p.as_str()));
        match got {
            Some(g) if g == *exp => ok += 1,
            Some(_) => bad.push(format!("WRONG   {p}")),
            None => bad.push(format!("MISSING {p}")),
        }
    }
    let extra: Vec<&String> = tree_files.iter().filter(|p| !expected.contains_key(p) && p.as_str() != EXE_PATH).collect();
    // executable
    let exe_ok = match cur.get(&1) {
        Some(&ri) => {
            let want = sha(&std::fs::read(dir.join(&model.rows[ri].name))?);
            Some((tree_hash.get(EXE_PATH) == Some(&want), model.rows[ri].name.clone()))
        }
        None => None,
    };
    println!(
        "version {version}: {} engine-visible paths ({} from FAF parts, {} retail-only): {ok} correct, {} wrong/missing, {} extra files in tree",
        expected.len(),
        faf_ref.len(),
        expected.len() - faf_ref.len(),
        bad.len(),
        extra.len()
    );
    for b in bad.iter().take(10) {
        println!("  {b}");
    }
    for x in extra.iter().take(5) {
        println!("  EXTRA   {x}");
    }
    if let Some((good, name)) = exe_ok {
        println!("  exe {name}: {}", if good { "identical" } else { "MISMATCH" });
    }
    if !bad.is_empty() || !extra.is_empty() {
        bail!("verification failed");
    }
    Ok(())
}

/// Upload a local repository directory to another repository (s3:// or directory). Blobs first (skipping
/// those already there), then manifests, then index.json, so a reader never sees a manifest without its blobs.
pub fn push(from: &Path, to: &Repo) -> Result<()> {
    let list = |d: &str| -> Result<Vec<PathBuf>> { Ok(std::fs::read_dir(from.join(d))?.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_file()).collect()) };
    let blobs = list("blobs")?;
    let (up, skip, bytes) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicU64::new(0));
    eprintln!("pushing {} blobs to {} ...", blobs.len(), to.describe());
    blobs.par_iter().try_for_each(|p| -> Result<()> {
        let key = format!("blobs/{}", p.file_name().unwrap().to_string_lossy());
        if to.exists(&key)? {
            skip.fetch_add(1, Relaxed);
            return Ok(());
        }
        let data = std::fs::read(p)?;
        to.put(&key, &data)?;
        bytes.fetch_add(data.len() as u64, Relaxed);
        up.fetch_add(1, Relaxed);
        Ok(())
    })?;
    for p in list("manifests")? {
        to.put(&format!("manifests/{}", p.file_name().unwrap().to_string_lossy()), &std::fs::read(&p)?)?;
    }
    if from.join("keys.json").exists() {
        to.put("keys.json", &std::fs::read(from.join("keys.json"))?)?;
    }
    to.put("index.json", &std::fs::read(from.join("index.json"))?)?;
    println!("pushed {} blobs ({:.1} MB), {} already present", up.load(Relaxed), bytes.load(Relaxed) as f64 / 1048576.0, skip.load(Relaxed));
    Ok(())
}

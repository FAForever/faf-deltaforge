//! Server side: turn FAF versions from the legacy files into a static repository (see
//! [`crate::repo::format`]) without ever shipping retail content.
//!
//! Stages of [`publish`]:
//! 1. **plan**: per version, the mount plan and the FAF item that wins each path ([`crate::legacy::mount`]).
//! 2. **hash**: content hash of every distinct overlay item (read from the zips once).
//! 3. **jobs**: per version the entries retail does not already provide; one job per distinct
//!    (path, content), remembering the previous content of the same path (for previous-version patches).
//! 4. **recipes** (parallel): per job the recipes every edition can use: `copy` from retail, `zstd-patch`
//!    against retail sources (plus derived sources and dictionary repair), `zstd` for FAF-authored files,
//!    and for the exe `bsdiff` from the retail exe (anchors) or from the previous build (chain). Every
//!    candidate passes the compliance [`gate`].
//! 5. **coverage**: every edition must be able to build every content from its own retail alone.
//! 6. **manifests** and the (signed) **index** of the channel, after applying its retention (`keep`).
//!
//! Server-side clean-up of what retention or republishing leaves unreferenced is [`gc`].
use anyhow::{anyhow, bail, Context, Result};
use ed25519_dalek::SigningKey;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

use crate::codec::{bsdiff_encode, zstd_encode};
use crate::legacy::derived::{self, DerivedSources};
use crate::legacy::history::{Class, Item, Model};
use crate::legacy::mount::{plan, winners};
use crate::legacy::retail::RetailIndex;
use crate::legacy::Inputs;
use crate::repo::format::{channel_dir, check_channel, Codec, Manifest, Node, Recipe, EXE_PATH, MANIFEST_FORMAT};
use crate::repo::sign;
use crate::util::{content_hash, hash_hex, mb, write_atomic};

pub mod gate;
pub mod gc;
mod index;
pub mod push;

pub use gate::GateConfig;
use gate::{Gate, Target};

#[derive(Clone, Debug)]
pub struct SignConfig {
    /// release signing key (hex file); None = write an unsigned index (clients must use --insecure)
    pub key: Option<PathBuf>,
    pub repo_id: String,
    pub valid_days: u64,
}

#[derive(Clone, Debug)]
pub struct PublishConfig {
    /// channel to publish into (`stable`, `develop`, ...)
    pub channel: String,
    /// retention: keep only this many newest versions of the channel (0 = all)
    pub keep: usize,
    /// replace manifests the channel already has when this run computes different ones (other
    /// settings, fixed inputs). Off: published manifests never change, so clients' held manifests stay
    /// valid delta bases (a run that includes earlier versions only uses them as patch bases)
    pub rewrite: bool,
    pub versions: Vec<u32>,
    /// zstd level
    pub level: i32,
    /// exe: emit retail-anchor recipes for every N-th build (0 = only the first build of this run)
    pub exe_anchor_every: u32,
    pub gate: GateConfig,
    pub sign: SignConfig,
}

#[derive(Debug)]
pub struct PublishReport {
    pub repo: PathBuf,
    pub channel: String,
    /// retention setting of the run (0 = keep all)
    pub keep: usize,
    /// versions whose manifest this run wrote (new ones; changed ones only with `rewrite`)
    pub written: Vec<u32>,
    /// published versions whose manifest this run would have changed but kept (without `rewrite`)
    pub kept: Vec<u32>,
    /// versions listed in the channel's index (this run and earlier ones)
    pub listed: usize,
    /// versions dropped from the channel by retention (their blobs are left for `gc`)
    pub retired: Vec<u32>,
    pub new_blob_bytes: u64,
    pub recipes_dropped: usize,
    /// (path, hash, edition) left without a standalone recipe (only with `allow_violations`)
    pub uncovered: Vec<String>,
}

impl std::fmt::Display for PublishReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let list = |v: &[u32]| v.iter().map(u32::to_string).collect::<Vec<_>>().join(", ");
        if !self.kept.is_empty() {
            writeln!(f, "kept the published manifests of {} (this run would change them; --rewrite replaces them)", list(&self.kept))?;
        }
        if !self.retired.is_empty() {
            writeln!(f, "retention (keep {}): dropped {} from channel '{}'; run gc to remove what only they used", self.keep, list(&self.retired), self.channel)?;
        }
        write!(f, "repository {} channel '{}': {} versions written ({} listed), {:.1} MB of new blobs", self.repo.display(), self.channel, self.written.len(), self.listed, mb(self.new_blob_bytes))
    }
}

/// Where the bytes of a content are in the legacy files.
#[derive(Clone)]
enum Loc {
    /// entry `zidx` of the part of row `row`
    Zip { row: usize, zidx: u32 },
    /// a loose file (exe build)
    File(String),
}

struct VersionPlan {
    version: u32,
    mounted: Vec<String>,
    /// (path, item, part row) of the winning FAF items
    winners: Vec<(String, Item, usize)>,
    exe_row: Option<usize>,
}

/// One distinct (path, content) to make recipes for.
struct Job {
    path: String,
    hash: String,
    size: u64,
    crc: u32,
    loc: Loc,
    exe: bool,
    /// exe only: also emit the retail-anchor recipes (otherwise only the previous-build chain)
    anchor: bool,
    /// previous content of the same path (hash, location), if different
    prev: Option<(String, Loc)>,
}

/// (path, hash, size) entries of one version's manifest.
type Entries = Vec<(String, String, u64)>;
/// (path, hash) -> recipes
type RecipeTable = HashMap<(String, String), Vec<Recipe>>;

/// Content-addressed blob directory.
struct Blobs {
    dir: PathBuf,
    new_bytes: AtomicU64,
}

impl Blobs {
    fn put(&self, data: &[u8]) -> Result<String> {
        let h = content_hash(data);
        let p = self.dir.join(hash_hex(&h));
        // atomic: a crash mid-write must not leave a truncated blob that later runs skip as "exists"
        if !p.exists() {
            write_atomic(&p, data)?;
            self.new_bytes.fetch_add(data.len() as u64, Relaxed);
        }
        Ok(h)
    }
}

/// Everything the stages share.
struct Ctx<'a> {
    inp: &'a Inputs,
    model: Model,
    retail: Vec<RetailIndex>,
    derived: DerivedSources,
    level: i32,
    gate: Option<Gate>,
    blobs: Blobs,
}

pub fn publish(inp: &Inputs, repo: &Path, cfg: &PublishConfig) -> Result<PublishReport> {
    check_channel(&cfg.channel)?;
    if repo.join("index.json").exists() || repo.join("manifests").exists() {
        bail!("{} has the layout from before channels (index.json / manifests/ at the top); publish into a new directory", repo.display());
    }
    inp.check_roots()?;
    let mut versions = cfg.versions.clone();
    versions.sort();
    versions.dedup();
    let mdir = repo.join(channel_dir(&cfg.channel)).join("manifests");
    let retire = retention(&mdir, &versions, cfg.keep)?;
    let signer = load_signer(repo, &cfg.sign, &cfg.channel)?;
    std::fs::create_dir_all(repo.join("blobs"))?;
    std::fs::create_dir_all(&mdir)?;
    let ctx = Ctx {
        inp,
        gate: Gate::new(inp, &cfg.gate)?,
        model: inp.model(false)?,
        retail: inp.baselines.iter().map(|b| RetailIndex::load(b)).collect::<Result<_>>()?,
        derived: derived::load(&inp.derived_csv)?,
        level: cfg.level,
        blobs: Blobs { dir: repo.join("blobs"), new_bytes: AtomicU64::new(0) },
    };

    let plans = ctx.plan_versions(&versions)?;
    let hashes = ctx.hash_contents(&plans)?;
    let (entries, jobs) = ctx.make_jobs(&plans, &hashes, cfg.exe_anchor_every)?;
    log::info!("{} versions, {} distinct (path, content) jobs", plans.len(), jobs.len());

    let done = AtomicUsize::new(0);
    let table: RecipeTable = jobs
        .par_iter()
        .map(|j| -> Result<((String, String), Vec<Recipe>)> {
            let r = ctx.recipes(j).with_context(|| format!("{} {}", j.path, j.hash))?;
            let n = done.fetch_add(1, Relaxed) + 1;
            if n.is_multiple_of(2000) {
                log::info!("{n}/{} jobs", jobs.len());
            }
            Ok(((j.path.clone(), j.hash.clone()), r))
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .collect();

    let recipes_dropped = match ctx.gate {
        Some(g) => g.finish()?,
        None => 0,
    };
    let uncovered = uncovered(&ctx.retail, &jobs, &table);
    if !uncovered.is_empty() {
        log::warn!("{} (content, edition) pairs left without a standalone recipe, e.g.:", uncovered.len());
        for u in uncovered.iter().take(10) {
            log::warn!("  {u}");
        }
        if !cfg.gate.allow_violations {
            bail!("compliance gate failed: {recipes_dropped} recipes over budget leave {} (content, edition) pairs unservable; adjust --max-leak / --max-leak-percent / --max-leak-exe, fix the derived sources, or pass --allow-leak-violations", uncovered.len());
        }
    }

    let exe_sizes: HashMap<&str, u64> = jobs.iter().filter(|j| j.exe).map(|j| (j.hash.as_str(), j.size)).collect();
    let (mut written, mut kept) = (vec![], vec![]);
    for (vp, (v, ents)) in plans.iter().zip(&entries) {
        let m = Manifest {
            format: MANIFEST_FORMAT,
            version: *v,
            mounted_retail: vp.mounted.clone(),
            entries: ents.iter().map(|(p, h, s)| Node { path: p.clone(), hash: h.clone(), size: *s, recipes: table[&(p.clone(), h.clone())].clone() }).collect(),
            aux: exe_chain(ents, &table, &ctx.retail, &exe_sizes)?,
        };
        m.validate().with_context(|| format!("version {v}: publish produced an invalid manifest"))?;
        let (mp, bytes) = (mdir.join(format!("{v}.json")), serde_json::to_vec(&m)?);
        match std::fs::read(&mp) {
            Ok(old) if old == bytes => continue, // unchanged
            Ok(_) if !cfg.rewrite => {
                kept.push(*v);
                continue;
            }
            _ => {}
        }
        write_atomic(&mp, &bytes)?;
        log::info!("{} {v}: {} entries, mounted retail {}", cfg.channel, m.entries.len(), m.mounted_retail.len());
        written.push(*v);
    }
    for v in &retire {
        std::fs::remove_file(mdir.join(format!("{v}.json")))?;
    }
    let listed = index::write_index(repo, &cfg.channel, &ctx.blobs, signer.as_ref(), &cfg.sign)?;
    let new_blob_bytes = ctx.blobs.new_bytes.load(Relaxed);
    Ok(PublishReport { repo: repo.to_path_buf(), channel: cfg.channel.clone(), keep: cfg.keep, written, kept, listed, retired: retire, new_blob_bytes, recipes_dropped, uncovered })
}

/// Versions of the channel that retention drops: all but the `keep` newest of the published ones plus
/// this run's. Fails (before any work) if that would drop a version of this run.
fn retention(mdir: &Path, run: &[u32], keep: usize) -> Result<Vec<u32>> {
    let mut all: Vec<u32> = run.to_vec();
    if mdir.exists() {
        for f in std::fs::read_dir(mdir)? {
            let name = f?.file_name().to_string_lossy().into_owned();
            if let Some(v) = name.strip_suffix(".json").and_then(|n| n.parse::<u32>().ok()) {
                all.push(v);
            }
        }
    }
    all.sort_unstable_by(|a, b| b.cmp(a));
    all.dedup();
    if keep == 0 || all.len() <= keep {
        return Ok(vec![]);
    }
    let mut drop = all.split_off(keep);
    if let Some(v) = drop.iter().find(|v| run.contains(v)) {
        bail!("--keep {keep} would drop version {v} of this run (newer versions are already published)");
    }
    drop.sort_unstable();
    Ok(drop)
}

fn load_signer(repo: &Path, sc: &SignConfig, channel: &str) -> Result<Option<SigningKey>> {
    let Some(kp) = &sc.key else { return Ok(None) };
    let sk = sign::load_signing_key(kp)?;
    sign::check_delegation(repo, &sk, &sc.repo_id, channel)?;
    Ok(Some(sk))
}

impl Ctx<'_> {
    fn read(&self, l: &Loc) -> Result<Vec<u8>> {
        match l {
            Loc::Zip { row, zidx } => self.model.open_part(&self.inp.legacy_dir, *row)?.read(*zidx),
            Loc::File(n) => Ok(std::fs::read(self.inp.legacy_dir.join(n))?),
        }
    }

    /// Stage 1: mount plan and winning items per version.
    fn plan_versions(&self, versions: &[u32]) -> Result<Vec<VersionPlan>> {
        let mut all_scds: Vec<String> = self.retail.iter().flat_map(|r| r.archive_names()).collect();
        all_scds.sort();
        all_scds.dedup();
        versions
            .iter()
            .map(|&v| {
                let pl = plan(&self.model, &self.inp.legacy_dir, v, &all_scds)?;
                Ok(VersionPlan { version: v, winners: winners(&self.model, &pl), exe_row: pl.exe_row(), mounted: pl.scds })
            })
            .collect()
    }

    /// Stage 2: content hash per distinct overlay item, keyed by (crc32, size).
    fn hash_contents(&self, plans: &[VersionPlan]) -> Result<HashMap<(u32, u64), String>> {
        let mut per_part: HashMap<usize, HashMap<(u32, u64), u32>> = HashMap::new();
        for vp in plans {
            for (_, it, ri) in &vp.winners {
                if matches!(it.class, Class::New | Class::Modified) {
                    per_part.entry(*ri).or_default().entry((it.crc, it.size)).or_insert(it.zidx);
                }
            }
        }
        log::info!("hashing {} distinct contents ...", per_part.values().map(|m| m.len()).sum::<usize>());
        let hashed: Vec<Vec<((u32, u64), String)>> = per_part
            .par_iter()
            .map(|(ri, items)| -> Result<Vec<_>> {
                let mut z = self.model.open_part(&self.inp.legacy_dir, *ri)?;
                let mut out = vec![];
                for (k, idx) in items {
                    out.push((*k, content_hash(&z.read(*idx)?)));
                }
                Ok(out)
            })
            .collect::<Result<_>>()?;
        Ok(hashed.into_iter().flatten().collect())
    }

    /// Stage 3: manifest entries per version and the distinct jobs.
    fn make_jobs(&self, plans: &[VersionPlan], hashes: &HashMap<(u32, u64), String>, anchor_every: u32) -> Result<(Vec<(u32, Entries)>, Vec<Job>)> {
        // identical/copy items are retail content: their hash comes from the inventories
        let hash_of = |it: &Item| hashes.get(&(it.crc, it.size)).cloned().or_else(|| self.retail.iter().find_map(|r| r.by_crc.get(&(it.crc, it.size)).cloned()));
        let mut entries = vec![];
        let mut jobs: Vec<Job> = vec![];
        let mut seen: HashSet<(String, String)> = HashSet::new();
        let mut last: HashMap<String, (String, Loc)> = HashMap::new();
        let mut exe_hash: HashMap<usize, (String, u64)> = HashMap::new();
        let mut n_exe = 0usize;
        for vp in plans {
            let visible: Vec<HashMap<String, String>> = self.retail.iter().map(|r| r.visible(&vp.mounted)).collect();
            let mut ents: Entries = vec![];
            for (path, it, ri) in &vp.winners {
                let h = hash_of(it).ok_or_else(|| anyhow!("no hash for {path}"))?;
                if visible.iter().all(|m| m.get(path) == Some(&h)) {
                    continue; // every edition's mounted retail already provides this exact content
                }
                let loc = Loc::Zip { row: *ri, zidx: it.zidx };
                ents.push((path.clone(), h.clone(), it.size));
                if seen.insert((path.clone(), h.clone())) {
                    let prev = last.get(path).filter(|(p, _)| *p != h).cloned();
                    jobs.push(Job { path: path.clone(), hash: h.clone(), size: it.size, crc: it.crc, loc: loc.clone(), exe: false, anchor: false, prev });
                }
                last.insert(path.clone(), (h, loc));
            }
            if let Some(ri) = vp.exe_row {
                let name = self.model.rows[ri].name.clone();
                let (h, size) = match exe_hash.get(&ri) {
                    Some(x) => x.clone(),
                    None => {
                        let b = std::fs::read(self.inp.legacy_dir.join(&name))?;
                        let x = (content_hash(&b), b.len() as u64);
                        exe_hash.insert(ri, x.clone());
                        x
                    }
                };
                ents.push((EXE_PATH.to_string(), h.clone(), size));
                if seen.insert((EXE_PATH.to_string(), h.clone())) {
                    let prev = last.get(EXE_PATH).filter(|(p, _)| *p != h).cloned();
                    let anchor = prev.is_none() || (anchor_every > 0 && n_exe.is_multiple_of(anchor_every as usize));
                    n_exe += 1;
                    jobs.push(Job { path: EXE_PATH.into(), hash: h.clone(), size, crc: 0, loc: Loc::File(name.clone()), exe: true, anchor, prev });
                }
                last.insert(EXE_PATH.into(), (h, Loc::File(name)));
            }
            ents.sort();
            entries.push((vp.version, ents));
        }
        Ok((entries, jobs))
    }

    /// Stage 4: all admissible recipes for one job.
    fn recipes(&self, j: &Job) -> Result<Vec<Recipe>> {
        let content = self.read(&j.loc)?;
        let prev = match &j.prev {
            Some((h, l)) => Some((h.clone(), self.read(l)?)),
            None => None,
        };
        let hits = match &self.gate {
            Some(g) => g.hits(&content)?,
            None => vec![],
        };
        let target = Target { path: &j.path, hash: &j.hash, size: j.size, exe: j.exe, hits: &hits };
        let mut out = vec![];
        if j.exe {
            self.exe_recipes(j, &target, &content, prev.as_ref(), &mut out)?;
        } else {
            self.overlay_recipes(j, &target, &content, prev.as_ref(), &mut out)?;
        }
        Ok(out)
    }

    /// Publish a candidate recipe if the gate admits it. `dict` is what its decoder has as input.
    fn offer(&self, t: &Target, codec: Codec, sources: Vec<String>, blob: Vec<u8>, dict: &[u8], out: &mut Vec<Recipe>) -> Result<()> {
        if let Some(g) = &self.gate {
            if !g.admit(t, codec, dict)? {
                // very chatty; enable with FAF_DELTAFORGE_LOG=gate=debug
                log::debug!(target: "gate", "dropped {} codec {codec:?} sources {sources:?} dict {} B hits {}", t.path, dict.len(), t.hits.len());
                return Ok(()); // over budget: not published
            }
        }
        let h = self.blobs.put(&blob)?;
        out.push(Recipe { codec, sources, blob: Some(h), blob_size: blob.len() as u64 });
        Ok(())
    }

    /// Exe: bsdiff from each distinct retail exe (anchor builds only), and from the previous build.
    fn exe_recipes(&self, j: &Job, t: &Target, content: &[u8], prev: Option<&(String, Vec<u8>)>, out: &mut Vec<Recipe>) -> Result<()> {
        if j.anchor {
            let mut seen: HashSet<&str> = HashSet::new();
            for (e, r) in self.retail.iter().enumerate() {
                let h = r.exe_hash()?;
                if seen.insert(h) {
                    let src = r.read(&self.inp.roots[e], h)?;
                    self.offer(t, Codec::Bsdiff, vec![h.to_string()], bsdiff_encode(&src, content)?, &src, out)?;
                }
            }
        }
        if let Some((ph, pb)) = prev {
            self.offer(t, Codec::Bsdiff, vec![ph.clone()], bsdiff_encode(pb, content)?, pb, out)?;
        }
        Ok(())
    }

    /// Overlay file: `copy` for editions that hold the content, otherwise one patch (or full) recipe per
    /// distinct dictionary, plus a variant that also uses the previous content if that is smaller.
    fn overlay_recipes(&self, j: &Job, t: &Target, content: &[u8], prev: Option<&(String, Vec<u8>)>, out: &mut Vec<Recipe>) -> Result<()> {
        let extra = self.derived.get(&(j.path.clone(), j.crc, j.size)).map(|v| v.as_slice()).unwrap_or(&[]);
        let mut dicts: Vec<Vec<String>> = vec![];
        for (e, r) in self.retail.iter().enumerate().filter(|(_, r)| !r.has(&j.hash)) {
            let mut sources: Vec<String> = r.by_path.get(&j.path).cloned().into_iter().collect();
            for (_, f, en) in extra {
                if let Some(h) = r.by_loc.get(&(f.clone(), en.clone())) {
                    if !sources.contains(h) {
                        sources.push(h.clone());
                    }
                }
            }
            if let Some(g) = &self.gate {
                g.repair_dictionary(t, e, &self.retail, &self.inp.roots[e], &mut sources)?;
            }
            if !dicts.contains(&sources) {
                dicts.push(sources);
            }
        }
        for sources in dicts {
            let dict = self.dictionary(&sources)?;
            let (codec, blob) = if sources.is_empty() { (Codec::Zstd, zstd_encode(content, None, self.level)?) } else { (Codec::ZstdPatch, zstd_encode(content, Some(&dict), self.level)?) };
            let base_len = blob.len();
            self.offer(t, codec, sources.clone(), blob, &dict, out)?;
            if let Some((ph, pb)) = prev {
                let mut d2 = dict;
                d2.extend_from_slice(pb);
                let p = zstd_encode(content, Some(&d2), self.level)?;
                if p.len() < base_len {
                    let mut s2 = sources;
                    s2.push(ph.clone());
                    self.offer(t, Codec::ZstdPatch, s2, p, &d2, out)?;
                }
            }
        }
        if self.retail.iter().any(|r| r.has(&j.hash)) {
            out.push(Recipe { codec: Codec::Copy, sources: vec![j.hash.clone()], blob: None, blob_size: 0 });
        }
        Ok(())
    }

    /// Concatenated retail sources (from whichever edition holds each).
    fn dictionary(&self, sources: &[String]) -> Result<Vec<u8>> {
        let mut dict = vec![];
        for h in sources {
            let (e, r) = self.retail.iter().enumerate().find(|(_, r)| r.has(h)).ok_or_else(|| anyhow!("source {h} not in any baseline"))?;
            dict.extend(r.read(&self.inp.roots[e], h)?);
        }
        Ok(dict)
    }
}

/// Stage 5: (content, edition) pairs that edition cannot build from its own retail. Overlay recipes must
/// use retail sources directly (no aux nodes are shipped for them); exe recipes may chain through earlier
/// builds, which manifests carry as aux nodes. An edition without a language's retail archive may lack the
/// files of that language ([`RetailIndex::may_lack`]), as long as another edition can build them.
fn uncovered(retail: &[RetailIndex], jobs: &[Job], table: &RecipeTable) -> Vec<String> {
    let mut reached: Vec<HashSet<&str>> = vec![];
    for r in retail {
        let mut reach: HashSet<&str> = HashSet::new();
        loop {
            let mut grew = false;
            for j in jobs {
                if reach.contains(j.hash.as_str()) || r.has(&j.hash) {
                    continue;
                }
                let ok = table[&(j.path.clone(), j.hash.clone())].iter().any(|x| x.codec == Codec::Copy || x.sources.iter().all(|h| r.has(h) || (j.exe && reach.contains(h.as_str()))));
                if ok {
                    reach.insert(&j.hash);
                    grew = true;
                }
            }
            if !grew {
                break;
            }
        }
        reached.push(reach);
    }
    let builds = |e: usize, j: &Job| reached[e].contains(j.hash.as_str()) || retail[e].has(&j.hash);
    let mut out = vec![];
    for (e, r) in retail.iter().enumerate() {
        let missing = jobs.iter().filter(|j| !builds(e, j) && !(r.may_lack(&j.path) && (0..retail.len()).any(|o| builds(o, j))));
        out.extend(missing.map(|j| format!("{} {} (edition {e})", j.path, j.hash)));
    }
    out
}

/// Aux nodes of a version: every exe build on its recipe chains that no edition's retail holds.
fn exe_chain(ents: &Entries, table: &RecipeTable, retail: &[RetailIndex], exe_sizes: &HashMap<&str, u64>) -> Result<Vec<Node>> {
    let mut aux: Vec<Node> = vec![];
    let Some((_, h, _)) = ents.iter().find(|(p, _, _)| p == EXE_PATH) else { return Ok(aux) };
    let mut seen: HashSet<String> = HashSet::from([h.clone()]);
    let mut stack = vec![h.clone()];
    while let Some(cur) = stack.pop() {
        for r in &table[&(EXE_PATH.to_string(), cur)] {
            for src in &r.sources {
                if retail.iter().any(|x| x.has(src)) || !seen.insert(src.clone()) {
                    continue;
                }
                let recipes = table.get(&(EXE_PATH.to_string(), src.clone())).ok_or_else(|| anyhow!("chain node {src} has no recipes"))?.clone();
                aux.push(Node { path: EXE_PATH.into(), hash: src.clone(), size: exe_sizes[src.as_str()], recipes });
                stack.push(src.clone());
            }
        }
    }
    Ok(aux)
}

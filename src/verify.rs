//! End-to-end check of an installed version: compare what the engine would see (the installed tree over
//! the mounted retail archives) with a reference built straight from the legacy FAF zips over the same
//! retail archives, path by path, plus the exe.
//!
//! Caveat: the reference uses the same mount plan as `publish` ([`crate::legacy::mount`]), so a wrong
//! mount rule would not show up here; `mount-check` covers that.
use anyhow::Result;
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use crate::client::load_retail_index;
use crate::legacy::mount::{plan, winners};
use crate::legacy::Inputs;
use crate::repo::format::{EXE_PATH, MOUNTS_FILE};
use crate::util::content_hash;

#[derive(Debug)]
pub struct VerifyReport {
    /// engine-visible paths checked
    pub checked: usize,
    /// `WRONG <path>` / `MISSING <path>`
    pub bad: Vec<String>,
    /// files in the tree that the engine should not see
    pub extra: Vec<String>,
    /// exe identical (None: the version has no exe build)
    pub exe_ok: Option<bool>,
}

impl VerifyReport {
    pub fn ok(&self) -> bool {
        self.bad.is_empty() && self.extra.is_empty() && self.exe_ok != Some(false)
    }
}

pub fn verify(inp: &Inputs, retail_root: &Path, work: &Path, version: u32) -> Result<VerifyReport> {
    let dir = &inp.legacy_dir;
    let model = inp.model(false)?;
    let retail = load_retail_index(retail_root, work, false)?;
    let pl = plan(&model, dir, version, &retail.archive_names())?;
    let tree = work.join("trees").join(version.to_string());

    // reference: hash of every winning FAF item, read straight from the zips
    let mut per_part: HashMap<usize, Vec<(String, u32)>> = HashMap::new();
    for (path, it, ri) in winners(&model, &pl) {
        per_part.entry(ri).or_default().push((path, it.zidx));
    }
    let faf_ref: HashMap<String, String> = per_part
        .par_iter()
        .map(|(ri, list)| -> Result<Vec<(String, String)>> {
            let mut z = zip::ZipArchive::new(BufReader::new(File::open(dir.join(&model.rows[*ri].name))?))?;
            let mut out = vec![];
            for (p, idx) in list {
                let mut f = z.by_index(*idx as usize)?;
                let mut b = Vec::with_capacity(f.size() as usize);
                f.read_to_end(&mut b)?;
                out.push((p.clone(), content_hash(&b)));
            }
            Ok(out)
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();
    let visible = retail.visible(&pl.scds);
    let mut expected: HashMap<&String, &String> = visible.iter().collect();
    expected.extend(faf_ref.iter());

    // actual: tree file if present, else retail
    let tree_files: Vec<String> = walkdir::WalkDir::new(&tree)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file() && e.file_name() != MOUNTS_FILE)
        .filter_map(|e| Some(e.path().strip_prefix(&tree).ok()?.to_string_lossy().replace('\\', "/")))
        .collect();
    let tree_hash: HashMap<String, String> = tree_files.par_iter().map(|p| -> Result<(String, String)> { Ok((p.clone(), content_hash(&std::fs::read(tree.join(p))?))) }).collect::<Result<_>>()?;
    let mut bad = vec![];
    for (p, exp) in &expected {
        match tree_hash.get(p.as_str()).or_else(|| visible.get(p.as_str())) {
            Some(g) if g == *exp => {}
            Some(_) => bad.push(format!("WRONG   {p}")),
            None => bad.push(format!("MISSING {p}")),
        }
    }
    bad.sort();
    let mut extra: Vec<String> = tree_files.iter().filter(|p| !expected.contains_key(p) && p.as_str() != EXE_PATH).cloned().collect();
    extra.sort();
    let exe = match pl.exe_row() {
        Some(ri) => Some((tree_hash.get(EXE_PATH) == Some(&content_hash(&std::fs::read(dir.join(&model.rows[ri].name))?)), model.rows[ri].name.clone())),
        None => None,
    };
    let r = VerifyReport { checked: expected.len(), bad, extra, exe_ok: exe.as_ref().map(|x| x.0) };
    println!(
        "version {version}: {} engine-visible paths ({} from FAF parts, {} retail-only): {} correct, {} wrong/missing, {} extra files in tree",
        r.checked,
        faf_ref.len(),
        r.checked - faf_ref.len(),
        r.checked - r.bad.len(),
        r.bad.len(),
        r.extra.len()
    );
    for b in r.bad.iter().take(10) {
        println!("  {b}");
    }
    for x in r.extra.iter().take(5) {
        println!("  EXTRA   {x}");
    }
    if let Some((good, name)) = exe {
        println!("  exe {name}: {}", if good { "identical" } else { "MISMATCH" });
    }
    Ok(r)
}

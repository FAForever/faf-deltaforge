//! End-to-end check of an installed version: compare what the engine would see (the installed tree over
//! the mounted retail archives) with a reference built straight from the legacy FAF zips over the same
//! retail archives, path by path, plus the exe.
//!
//! Caveat: the reference uses the same mount plan as `publish` ([`crate::legacy::mount`]), so a wrong
//! mount rule would not show up here; `mount-check` covers that.
use anyhow::Result;
use rayon::prelude::*;
use std::collections::HashMap;
use std::path::Path;

use crate::client::retail_state;
use crate::legacy::mount::{plan, winners};
use crate::legacy::Inputs;
use crate::repo::format::{EXE_PATH, MOUNTS_FILE};
use crate::util::content_hash;

#[derive(Debug)]
pub struct VerifyReport {
    pub version: u32,
    /// engine-visible paths checked
    pub checked: usize,
    /// of those, paths a FAF part provides (the rest is retail-only)
    pub from_faf: usize,
    /// `WRONG <path>` / `MISSING <path>`
    pub bad: Vec<String>,
    /// files missing from the tree that this install may lack ([`RetailIndex::may_lack`])
    pub skipped: Vec<String>,
    /// files in the tree that the engine should not see
    pub extra: Vec<String>,
    /// exe build and whether the tree's exe is identical (None: the version has no exe build)
    pub exe: Option<(String, bool)>,
}

impl std::fmt::Display for VerifyReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "version {}: {} engine-visible paths ({} from FAF parts, {} retail-only): {} correct, {} wrong/missing, {} extra files in tree",
            self.version,
            self.checked,
            self.from_faf,
            self.checked - self.from_faf,
            self.checked - self.bad.len() - self.skipped.len(),
            self.bad.len(),
            self.extra.len()
        )?;
        for s in &self.skipped {
            write!(f, "\n  SKIPPED {s}")?;
        }
        for b in self.bad.iter().take(10) {
            write!(f, "\n  {b}")?;
        }
        for x in self.extra.iter().take(5) {
            write!(f, "\n  EXTRA   {x}")?;
        }
        if let Some((name, good)) = &self.exe {
            write!(f, "\n  exe {name}: {}", if *good { "identical" } else { "MISMATCH" })?;
        }
        Ok(())
    }
}

impl VerifyReport {
    /// Whether the tree's exe is identical (None: the version has no exe build).
    pub fn exe_ok(&self) -> Option<bool> {
        self.exe.as_ref().map(|e| e.1)
    }

    pub fn ok(&self) -> bool {
        self.bad.is_empty() && self.extra.is_empty() && !matches!(self.exe, Some((_, false)))
    }
}

pub fn verify(inp: &Inputs, retail_root: &Path, work: &Path, channel: &str, version: u32) -> Result<VerifyReport> {
    let dir = &inp.legacy_dir;
    let model = inp.model(false)?;
    let state = retail_state::load(retail_root, work, false)?;
    let retail = &state.index;
    let pl = plan(&model, dir, version, &retail.archive_names())?;
    // the same choice as install: the player's own language archives instead of those the init names
    let mounted = state.mounted(&[&pl.scds[..], &pl.languages].concat());
    state.check_mounted(&mounted)?;
    let tree = work.join("trees").join(channel).join(version.to_string());

    // reference: hash of every winning FAF item, read straight from the zips
    let mut per_part: HashMap<usize, Vec<(String, u32)>> = HashMap::new();
    for (path, it, ri) in winners(&model, &pl) {
        per_part.entry(ri).or_default().push((path, it.zidx));
    }
    let faf_ref: HashMap<String, String> = per_part
        .par_iter()
        .map(|(ri, list)| -> Result<Vec<(String, String)>> {
            let mut z = model.open_part(dir, *ri)?;
            let mut out = vec![];
            for (p, idx) in list {
                out.push((p.clone(), content_hash(&z.read(*idx)?)));
            }
            Ok(out)
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();
    let visible = retail.visible(&mounted);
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
    let (mut bad, mut skipped) = (vec![], vec![]);
    for (p, exp) in &expected {
        match tree_hash.get(p.as_str()).or_else(|| visible.get(p.as_str())) {
            Some(g) if g == *exp => {}
            None if retail.may_lack(p) => skipped.push(p.to_string()),
            Some(_) => bad.push(format!("WRONG   {p}")),
            None => bad.push(format!("MISSING {p}")),
        }
    }
    bad.sort();
    skipped.sort();
    let mut extra: Vec<String> = tree_files.iter().filter(|p| !expected.contains_key(p) && p.as_str() != EXE_PATH).cloned().collect();
    extra.sort();
    let exe = match pl.exe_row() {
        Some(ri) => Some((tree_hash.get(EXE_PATH) == Some(&content_hash(&std::fs::read(dir.join(&model.rows[ri].name))?)), model.rows[ri].name.clone())),
        None => None,
    };
    Ok(VerifyReport { version, checked: expected.len(), from_faf: faf_ref.len(), bad, skipped, extra, exe: exe.map(|(good, name)| (name, good)) })
}

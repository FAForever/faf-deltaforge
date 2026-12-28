//! What the engine sees in a FAF version: which rows are current, which FAF parts and retail archives
//! are mounted (whitelists in the version's init file), and which part wins each path.
//!
//! Engine rule (checked by `mount-check`): FAF `.nx2` parts are mounted in sorted name order, the first
//! mounted part wins a path, only whitelisted parts and retail archives are mounted.
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use super::history::{Item, Model};

/// fileId of the game executable in `updates_faf_files.csv`.
pub const FILE_ID_EXE: u32 = 1;
/// fileId of the init file (`init_faf.lua`) that holds the mount whitelists.
pub const FILE_ID_INIT: u32 = 2;

/// Quoted strings of a Lua line, lowercased.
fn quoted(l: &str) -> Vec<String> {
    l.split('"').skip(1).step_by(2).map(|s| s.to_lowercase()).collect()
}

/// Generic `whitelist = { "a", "b", ... }` block (older init files list parts and archives together).
fn whitelist_block(text: &str) -> Option<HashSet<String>> {
    let rest = &text[text.find("whitelist =")?..];
    let end = rest.find('}')?;
    Some(rest[..end].lines().flat_map(quoted).collect())
}

/// Retail `.scd` archives the init allows (None = no whitelist, everything is mounted).
pub fn scd_whitelist(text: &str) -> Option<HashSet<String>> {
    if text.contains("allowedAssetsScd") {
        return Some(text.lines().map(str::trim_start).filter(|t| t.starts_with("allowedAssetsScd[") && t.contains("= true")).flat_map(quoted).collect());
    }
    whitelist_block(text)
}

/// FAF `.nx2` parts the init allows (None = no whitelist, everything is mounted).
pub fn nx2_whitelist(text: &str) -> Option<HashSet<String>> {
    if text.contains("allowedAssetsNxy") {
        return Some(text.lines().map(str::trim_start).filter(|t| t.starts_with("allowedAssetsNxy[") && t.contains("= true")).flat_map(quoted).collect());
    }
    whitelist_block(text)
}

/// Version resolution: for each fileId the row with the highest version <= `v` (row index into
/// `model.rows`). `history::read_rows` guarantees one row per (fileId, version), so there are no ties.
pub fn current_rows(model: &Model, v: u32) -> BTreeMap<u32, usize> {
    let mut cur: BTreeMap<u32, usize> = BTreeMap::new();
    for (i, r) in model.rows.iter().enumerate() {
        if r.version <= v && cur.get(&r.file_id).is_none_or(|&j| model.rows[j].version < r.version) {
            cur.insert(r.file_id, i);
        }
    }
    cur
}

/// Mount plan of one version.
pub struct Plan {
    pub version: u32,
    /// current row per fileId
    pub rows: BTreeMap<u32, usize>,
    /// mounted FAF nx2 parts: (logical name, row index), engine order (first wins)
    pub faf: Vec<(String, usize)>,
    /// mounted retail archives (lowercase name under gamedata/), engine order
    pub scds: Vec<String>,
    /// language archives (`loc_*.scd`) the init names, whether or not the retail editions have them
    pub languages: Vec<String>,
}

impl Plan {
    /// Row of the exe build of this version, if any.
    pub fn exe_row(&self) -> Option<usize> {
        self.rows.get(&FILE_ID_EXE).copied()
    }
}

/// `retail_scds`: all archive names the retail editions have (the whitelist filters them).
pub fn plan(model: &Model, dir: &Path, v: u32, retail_scds: &[String]) -> Result<Plan> {
    let rows = current_rows(model, v);
    // a version without an init mounts everything, but an init that cannot be read must not
    // silently become "mount everything"
    let text = match rows.get(&FILE_ID_INIT) {
        Some(&ri) => String::from_utf8(model.read_loose(dir, ri).with_context(|| format!("version {v}: init file"))?).with_context(|| format!("version {v}: init file is not UTF-8"))?,
        None => String::new(),
    };
    let (swl, nwl) = (scd_whitelist(&text), nx2_whitelist(&text));
    let mut faf: Vec<(String, usize)> = vec![];
    for (fid, &ri) in &rows {
        let Some(n) = model.logical.get(fid).map(|n| n.to_lowercase()) else { continue };
        if !n.ends_with(".nx2") || nwl.as_ref().is_some_and(|s| !s.contains(&n)) {
            continue;
        }
        let part = &model.parts[ri];
        // a mounted part that is missing or unreadable would silently vanish from the version
        if !part.on_disk || !part.readable() {
            bail!("version {v}: mounted part {n} = {} is {}", model.rows[ri].name, if part.on_disk { "not a readable zip" } else { "missing" });
        }
        if !part.items.is_empty() {
            faf.push((n, ri));
        }
    }
    faf.sort();
    let mut scds: Vec<String> = retail_scds.iter().filter(|a| swl.as_ref().is_none_or(|s| s.contains(*a))).cloned().collect();
    scds.sort();
    let mut languages: Vec<String> = swl.into_iter().flatten().filter(|a| a.starts_with("loc_") && a.ends_with(".scd")).collect();
    languages.sort();
    Ok(Plan { version: v, rows, faf, scds, languages })
}

/// The FAF item that wins each path (first mounted part), sorted by path: (path, item, part row).
pub fn winners(model: &Model, plan: &Plan) -> Vec<(String, Item, usize)> {
    let mut win: HashMap<u32, (Item, usize)> = HashMap::new();
    for (_, ri) in &plan.faf {
        for it in &model.parts[*ri].items {
            win.entry(it.path).or_insert((*it, *ri));
        }
    }
    let mut v: Vec<(String, Item, usize)> = win.into_iter().map(|(p, (it, ri))| (model.id_names[p as usize].clone(), it, ri)).collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitelists_both_init_styles() {
        let new_style = "allowedAssetsScd = {}\nallowedAssetsScd[\"units.scd\"] = true\nallowedAssetsScd[\"lua.scd\"] = false\nallowedAssetsNxy[\"lua.nx2\"] = true\n";
        assert_eq!(scd_whitelist(new_style).unwrap(), HashSet::from(["units.scd".to_string()]));
        assert_eq!(nx2_whitelist(new_style).unwrap(), HashSet::from(["lua.nx2".to_string()]));
        let old_style = "local whitelist = {\n  \"effects.nx2\",\n  \"Units.scd\",\n}\n";
        assert_eq!(scd_whitelist(old_style).unwrap(), HashSet::from(["effects.nx2".to_string(), "units.scd".to_string()]));
        assert!(scd_whitelist("-- no whitelist").is_none());
    }
}

//! The player's retail install as the client knows it: a cached inventory, kept honest by file stamps.
//!
//! The game reads everything the overlay does not contain straight from the retail archives, so a tree
//! can be perfect and the game still broken. Every install therefore compares size and modification time
//! of each retail file with the last scan and reads only the files that differ:
//!
//! - loose files, new files and archives whose content is the same after all: the inventory is updated;
//! - an archive under `gamedata/` that is gone, unreadable or has other content: the inventory keeps what
//!   it knew and the archive is reported as a [`Problem`], again on every install until the file is
//!   repaired or the user accepts the install as it is with `--rescan`.
//!
//! [`RetailState::check_mounted`] turns problems of archives the version mounts into an error. Limits: a
//! change that keeps size and modification time is only found by `--rescan`, and an archive that was
//! readable but already altered at the first scan is not recognised, because manifests name the mounted
//! archives without saying what is in them.
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use crate::legacy::retail::{archive_name, list_files, read_inventory, scan_files, write_inventory, Entry, GameFiles, RetailIndex, RETAIL_EXE};
use crate::util::write_atomic;

/// Size and modification time (seconds, nanoseconds since 1970) of a file when it was scanned. For times
/// before 1970 the seconds are `-1 - s`, `s` and the nanoseconds counting back from 1970.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
struct Stamp(u64, i64, u32);

type Stamps = BTreeMap<String, Stamp>;

/// What is wrong with an archive that was fine when it was indexed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Problem {
    Missing,
    Unreadable,
    Changed,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Problem::Missing => "is missing",
            Problem::Unreadable => "is damaged or cannot be read",
            Problem::Changed => "changed since it was indexed",
        })
    }
}

pub struct RetailState {
    pub index: RetailIndex,
    /// archive name (lowercase, under gamedata/) -> what is wrong with it
    pub problems: BTreeMap<String, Problem>,
}

fn stamp(m: &std::fs::Metadata) -> Option<Stamp> {
    Some(match m.modified().ok()?.duration_since(std::time::UNIX_EPOCH) {
        Ok(t) => Stamp(m.len(), t.as_secs() as i64, t.subsec_nanos()),
        Err(e) => Stamp(m.len(), -1 - e.duration().as_secs() as i64, e.duration().subsec_nanos()),
    })
}

/// Stamps of all files under `root`. Asked per file, not from the directory listing: Windows does not
/// keep the listing current for files with several hard links.
fn stamps(root: &Path) -> Stamps {
    list_files(root)
        .into_iter()
        .filter_map(|rel| {
            let s = stamp(&std::fs::metadata(root.join(&rel)).ok()?)?;
            Some((rel, s))
        })
        .collect()
}

/// Whether two scans of one file found the same content. Entries whose names differ only in case all
/// count, in scan order: the first one is what [`RetailIndex`] sees.
fn same_content(a: &[Entry], b: &[Entry]) -> bool {
    let key = |v: &[Entry]| -> Vec<(String, String)> {
        let mut k: Vec<_> = v.iter().map(|e| (e.entry.as_deref().unwrap_or("").to_lowercase(), e.hash.clone())).collect();
        k.sort_by(|a, b| a.0.cmp(&b.0)); // stable
        k
    };
    key(a) == key(b)
}

/// Inventory of the retail install, cached in the work dir and brought up to date (see the module docs).
/// A work dir reused with another install (or `rescan`) is scanned from scratch.
pub fn load(root: &Path, work: &Path, rescan: bool) -> Result<RetailState> {
    std::fs::create_dir_all(work)?;
    let (idx, stamp_file, root_file) = (work.join("retail_index.jsonl"), work.join("retail_index.stamps.json"), work.join("retail_index.root"));
    let root_s = std::fs::canonicalize(root).with_context(|| GameFiles(format!("retail root {}", root.display())))?.to_string_lossy().into_owned();
    let same_root = std::fs::read_to_string(&root_file).is_ok_and(|r| r == root_s);
    let old_stamps = std::fs::read(&stamp_file).ok().and_then(|b| serde_json::from_slice::<Stamps>(&b).ok());
    // taken before anything is read: a file changed during the scan differs again next time
    let now = stamps(root);

    let (entries, new_stamps, problems) = match old_stamps {
        Some(old) if !rescan && same_root && idx.exists() => {
            let entries = read_inventory(&idx)?;
            if old == now {
                return Ok(RetailState { index: RetailIndex::new(entries), problems: BTreeMap::new() });
            }
            update(root, entries, old, now)
        }
        _ => {
            log::info!("indexing retail install {} ...", root.display());
            let (entries, failed) = scan_files(root, now.keys().cloned().collect());
            (entries, without(now, &failed), BTreeMap::new())
        }
    };
    if !entries.iter().any(|e| e.entry.is_none() && e.file.eq_ignore_ascii_case(RETAIL_EXE)) {
        return Err(GameFiles(format!("{} does not look like a Forged Alliance install (no {RETAIL_EXE})", root.display())).into());
    }
    write_inventory(&entries, &idx)?;
    write_atomic(&stamp_file, &serde_json::to_vec(&new_stamps)?)?;
    write_atomic(&root_file, root_s.as_bytes())?;
    Ok(RetailState { index: RetailIndex::new(entries), problems })
}

/// Files that could not be read get no stamp, so they are tried again next time.
fn without(mut s: Stamps, failed: &HashSet<String>) -> Stamps {
    s.retain(|f, _| !failed.contains(f));
    s
}

/// An archive that is only spelled differently now (`Units.scd`) is still the same one: take over the
/// spelling, so that the comparison finds it.
fn rename(entries: &mut [Entry], old: &mut Stamps, now: &Stamps) {
    let known: HashSet<String> = entries.iter().map(|e| e.file.clone()).collect();
    let added: HashMap<String, &String> = now.keys().filter(|f| !known.contains(*f)).filter_map(|f| Some((archive_name(f)?, f))).collect();
    let renamed: HashMap<String, &String> = known.into_iter().filter(|f| !now.contains_key(f)).filter_map(|f| Some((*added.get(&archive_name(&f)?)?, f))).map(|(new, f)| (f, new)).collect();
    for e in entries {
        if let Some(new) = renamed.get(&e.file) {
            e.file = new.to_string();
        }
    }
    for (f, new) in renamed {
        if let Some(s) = old.remove(&f) {
            old.insert(new.clone(), s);
        }
    }
}

fn update(root: &Path, mut entries: Vec<Entry>, mut old: Stamps, now: Stamps) -> (Vec<Entry>, Stamps, BTreeMap<String, Problem>) {
    rename(&mut entries, &mut old, &now);
    let differ: Vec<String> = now.iter().filter(|(f, s)| old.get(*f) != Some(s)).map(|(f, _)| f.clone()).collect();
    log::info!("{} retail files changed since the last scan, reading them ...", differ.len() + old.keys().filter(|f| !now.contains_key(*f)).count());
    let (scanned, failed) = scan_files(root, differ.clone());
    let mut fresh: HashMap<String, Vec<Entry>> = HashMap::new();
    for e in scanned {
        fresh.entry(e.file.clone()).or_default().push(e);
    }
    let mut known: BTreeMap<String, Vec<Entry>> = BTreeMap::new();
    for e in entries {
        known.entry(e.file.clone()).or_default().push(e);
    }
    let mut new_stamps = without(now.clone(), &failed);
    let mut problems = BTreeMap::new();
    let gone: Vec<String> = known.keys().filter(|f| !now.contains_key(*f)).cloned().collect();
    for f in gone.into_iter().chain(differ) {
        let new = fresh.remove(&f);
        // only archives with known content can have a problem; anything else just takes its new state
        if let (Some(name), Some(k)) = (archive_name(&f), known.get(&f)) {
            let problem = match &new {
                _ if !now.contains_key(&f) => Some(Problem::Missing),
                _ if failed.contains(&f) => Some(Problem::Unreadable),
                n if !same_content(k, n.as_deref().unwrap_or_default()) => Some(Problem::Changed),
                _ => None,
            };
            if let Some(p) = problem {
                log::warn!("retail gamedata/{name} {p}");
                problems.insert(name, p);
                // keep the known state, stamp included, so that the next install reports it again
                match old.get(&f) {
                    Some(s) => new_stamps.insert(f, *s),
                    None => new_stamps.remove(&f),
                };
                continue;
            }
        }
        match new {
            Some(n) => known.insert(f, n),
            None => known.remove(&f),
        };
    }
    (known.into_values().flatten().collect(), new_stamps, problems)
}

impl RetailState {
    /// The archives to mount for this player, in mount order. A manifest names the language archives
    /// (`loc_*.scd`) of the publisher's editions; a player has those of their own edition, so these take
    /// their place, at the first one's position. A player without any keeps the manifest's list, which [`Self::check_mounted`] refuses.
    pub fn mounted(&self, manifest: &[String]) -> Vec<String> {
        let is_loc = |a: &&String| a.starts_with("loc_");
        let mut own: Vec<String> = self.index.archives.keys().filter(is_loc).cloned().collect();
        let Some(at) = manifest.iter().position(|a| is_loc(&a)).filter(|_| !own.is_empty()) else { return manifest.to_vec() };
        own.sort();
        let mut v = manifest[..at].to_vec();
        v.extend(own);
        v.extend(manifest[at..].iter().filter(|a| !is_loc(a)).cloned());
        v
    }

    /// Fail if one of these archives ([`Self::mounted`]) is not there or not what it was.
    pub fn check_mounted(&self, mounted: &[String]) -> Result<()> {
        let mut bad = vec![];
        for a in mounted {
            match self.problems.get(a) {
                Some(p) => bad.push(format!("gamedata/{a} {p}")),
                None if !self.index.archives.contains_key(a) => bad.push(format!("gamedata/{a} is missing or cannot be read")),
                None => {}
            }
        }
        if !bad.is_empty() {
            return Err(GameFiles(format!("the original game is not intact: {}. Verify your game files (Steam: Properties, Installed Files), then try again; if you changed them on purpose, use --rescan", bad.join("; "))).into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn stamps_tell_times_before_1970_apart() {
        let p = std::env::temp_dir().join(format!("faf-deltaforge-stamp-{}", std::process::id()));
        let f = std::fs::File::create(&p).unwrap();
        let ms = Duration::from_millis;
        let times = [UNIX_EPOCH - ms(5_500), UNIX_EPOCH - ms(5_000), UNIX_EPOCH - ms(500), UNIX_EPOCH, UNIX_EPOCH + ms(500)];
        let s: Vec<Stamp> = times.iter().map(|t| {
            f.set_modified(*t).unwrap();
            stamp(&std::fs::metadata(&p).unwrap()).unwrap()
        }).collect();
        std::fs::remove_file(&p).unwrap();
        for (i, a) in s.iter().enumerate() {
            assert!(!s[..i].contains(a), "{s:?}");
        }
    }
}

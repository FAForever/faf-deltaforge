//! Retail installs: inventories (every loose file and every archive entry with its content hash) and the
//! per-edition lookup index that publish and the client use.
use anyhow::{anyhow, bail, Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

use crate::util::{content_hash, content_hash_reader, describe_loc, read_file_or_entry};

/// The retail game executable, relative to the install root.
pub const RETAIL_EXE: &str = "bin/SupremeCommander.exe";

/// One loose file or archive entry of a retail install (one JSONL line of an inventory).
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Entry {
    /// Loose file path relative to root (forward slashes)
    pub file: String,
    /// Entry path inside the archive, None for loose files
    pub entry: Option<String>,
    pub size: u64,
    pub crc32: Option<u32>,
    pub hash: String,
}

impl Entry {
    /// Identity key: lowercase virtual path (the engine is case-insensitive).
    fn key(&self) -> String {
        match &self.entry {
            Some(e) => format!("{}::{}", self.file.to_lowercase(), e.to_lowercase()),
            None => self.file.to_lowercase(),
        }
    }
}

fn is_archive(p: &Path) -> bool {
    matches!(p.extension().and_then(|e| e.to_str()).map(|e| e.to_lowercase()).as_deref(), Some("scd" | "zip" | "nxt" | "nx2"))
}

fn scan_file(root: &Path, p: &Path) -> Result<Vec<Entry>> {
    let rel = p.strip_prefix(root)?.to_string_lossy().replace('\\', "/");
    if is_archive(p) {
        let mut z = zip::ZipArchive::new(BufReader::new(File::open(p)?)).with_context(|| format!("opening {}", p.display()))?;
        let mut out = vec![];
        for i in 0..z.len() {
            let mut f = z.by_index(i)?;
            if f.is_dir() {
                continue;
            }
            let (size, hash) = content_hash_reader(&mut f)?;
            out.push(Entry { file: rel.clone(), entry: Some(String::from_utf8_lossy(f.name_raw()).into_owned()), size, crc32: Some(f.crc32()), hash });
        }
        Ok(out)
    } else {
        let (size, hash) = content_hash_reader(File::open(p)?)?;
        Ok(vec![Entry { file: rel, entry: None, size, crc32: None, hash }])
    }
}

/// Every loose file and archive entry under `root`, sorted. Unreadable files are reported and skipped.
pub fn scan_entries(root: &Path) -> Result<Vec<Entry>> {
    let files: Vec<PathBuf> = WalkDir::new(root).into_iter().filter_map(|e| e.ok()).filter(|e| e.file_type().is_file()).map(|e| e.into_path()).collect();
    let results: Vec<_> = files.par_iter().map(|p| scan_file(root, p).map_err(|e| (p, e))).collect();
    let mut all = vec![];
    for r in results {
        match r {
            Ok(v) => all.extend(v),
            // an unreadable file is left out (its content cannot be a patch source), but say so
            Err((p, e)) => eprintln!("warning: skipping {}: {e:#}", p.display()),
        }
    }
    all.sort_by(|a, b| (&a.file, &a.entry).cmp(&(&b.file, &b.entry)));
    Ok(all)
}

pub fn write_inventory(entries: &[Entry], out: &Path) -> Result<()> {
    let mut buf = vec![];
    for e in entries {
        writeln!(buf, "{}", serde_json::to_string(e)?)?;
    }
    crate::util::write_atomic(out, &buf)
}

pub fn read_inventory(p: &Path) -> Result<Vec<Entry>> {
    let mut v = vec![];
    for (n, l) in BufReader::new(File::open(p).with_context(|| p.display().to_string())?).lines().enumerate() {
        v.push(serde_json::from_str::<Entry>(&l?).with_context(|| format!("{}:{}", p.display(), n + 1))?);
    }
    Ok(v)
}

/// `scan-retail`: write the inventory of `root` to `out`.
pub fn scan(root: &Path, out: &Path) -> Result<()> {
    let all = scan_entries(root)?;
    write_inventory(&all, out)?;
    eprintln!("{} entries -> {}", all.len(), out.display());
    Ok(())
}

/// `diff-retail`: compare two inventories by content hash.
pub fn diff(a: &Path, b: &Path, limit: usize) -> Result<()> {
    let load = |p: &Path| -> Result<BTreeMap<String, Entry>> { Ok(read_inventory(p)?.into_iter().map(|e| (e.key(), e)).collect()) };
    let (ma, mb) = (load(a)?, load(b)?);
    let (mut same, mut differ, mut only_a) = (0, vec![], vec![]);
    for (k, ea) in &ma {
        match mb.get(k) {
            Some(eb) if eb.hash == ea.hash => same += 1,
            Some(eb) => differ.push((k, ea, eb)),
            None => only_a.push(k),
        }
    }
    let only_b: Vec<&String> = mb.keys().filter(|k| !ma.contains_key(*k)).collect();
    println!("identical: {same}\ndiffering: {}\nonly in A: {}\nonly in B: {}", differ.len(), only_a.len(), only_b.len());
    for (k, ea, eb) in differ.iter().take(limit) {
        println!("  DIFF {k}  {} -> {} bytes", ea.size, eb.size);
    }
    for k in only_a.iter().take(limit) {
        println!("  ONLY-A {k}");
    }
    for k in only_b.iter().take(limit) {
        println!("  ONLY-B {k}");
    }
    Ok(())
}

/// Lookup index over one edition's inventory.
pub struct RetailIndex {
    pub entries: Vec<Entry>,
    /// content hash -> first entry with it
    pub by_hash: HashMap<String, usize>,
    /// lowercase entry path -> hash (first archive that has it)
    pub by_path: HashMap<String, String>,
    /// (file, entry) -> hash; loose files use entry "" (as in derived_sources.csv)
    pub by_loc: HashMap<(String, String), String>,
    /// (crc32, size) -> hash, for archive entries
    pub by_crc: HashMap<(u32, u64), String>,
    /// archive name (lowercase, under gamedata/) -> (lowercase entry path -> hash)
    pub archives: HashMap<String, HashMap<String, String>>,
}

impl RetailIndex {
    pub fn new(entries: Vec<Entry>) -> RetailIndex {
        let mut r = RetailIndex { entries: vec![], by_hash: HashMap::new(), by_path: HashMap::new(), by_loc: HashMap::new(), by_crc: HashMap::new(), archives: HashMap::new() };
        for (i, e) in entries.iter().enumerate() {
            r.by_hash.entry(e.hash.clone()).or_insert(i);
            match &e.entry {
                Some(en) => {
                    r.by_path.entry(en.to_lowercase()).or_insert(e.hash.clone());
                    r.by_loc.insert((e.file.clone(), en.clone()), e.hash.clone());
                    if let Some(c) = e.crc32 {
                        r.by_crc.entry((c, e.size)).or_insert(e.hash.clone());
                    }
                    if e.file.starts_with("gamedata/") && e.file.ends_with(".scd") {
                        let a = e.file.trim_start_matches("gamedata/").to_lowercase();
                        r.archives.entry(a).or_default().entry(en.to_lowercase()).or_insert(e.hash.clone());
                    }
                }
                None => {
                    r.by_loc.insert((e.file.clone(), String::new()), e.hash.clone());
                }
            }
        }
        r.entries = entries;
        r
    }

    pub fn load(inventory: &Path) -> Result<RetailIndex> {
        Ok(RetailIndex::new(read_inventory(inventory)?))
    }

    pub fn has(&self, hash: &str) -> bool {
        self.by_hash.contains_key(hash)
    }

    /// Names of the retail archives under gamedata/.
    pub fn archive_names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.archives.keys().cloned().collect();
        v.sort();
        v
    }

    /// What the engine sees from these mounted archives (first archive wins): lowercase path -> hash.
    pub fn visible(&self, mounted: &[String]) -> HashMap<String, String> {
        let mut m: HashMap<String, String> = HashMap::new();
        for a in mounted {
            for (p, h) in self.archives.get(a).into_iter().flatten() {
                m.entry(p.clone()).or_insert(h.clone());
            }
        }
        m
    }

    /// Hash of the retail exe.
    pub fn exe_hash(&self) -> Result<&str> {
        self.entries.iter().find(|x| x.entry.is_none() && x.file.eq_ignore_ascii_case(RETAIL_EXE)).map(|e| e.hash.as_str()).ok_or_else(|| anyhow!("retail inventory has no {RETAIL_EXE}"))
    }

    /// Content with hash `hash`, read from the install at `root` and checked against the hash (the install
    /// may have changed since it was indexed; unchecked bytes would end up stored under the wrong hash).
    pub fn read(&self, root: &Path, hash: &str) -> Result<Vec<u8>> {
        let e = &self.entries[*self.by_hash.get(hash).ok_or_else(|| anyhow!("retail content {hash} not found"))?];
        let loc = describe_loc(&e.file, e.entry.as_deref());
        let b = read_file_or_entry(root, &e.file, e.entry.as_deref()).with_context(|| format!("reading retail {loc}"))?;
        if content_hash(&b) != hash {
            bail!("retail {loc} changed since it was indexed (rescan the install, or verify your game files)");
        }
        Ok(b)
    }
}

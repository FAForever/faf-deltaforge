//! The legacy FAF history: rows of `updates_faf_files.csv`, the parts they name (zip central directories,
//! read without extracting), and every entry classified against the retail baseline by path and
//! CRC32/size (no decompression needed).
use anyhow::{Context, Result};
use md5::{Digest, Md5};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use super::release::Release;
use super::retail::Entry;

pub struct Row {
    pub file_id: u32,
    pub version: u32,
    pub name: String,
    pub md5: String,
}

#[derive(Clone, Copy, PartialEq)]
#[repr(u8)]
pub enum Class {
    Identical = 0, // same path, same content as a baseline entry
    Copy = 1,      // content exists in baseline, but at another path
    Modified = 2,  // path exists in baseline, content differs
    New = 3,       // neither
}

#[derive(Clone, Copy)]
pub struct Item {
    pub path: u32,
    pub crc: u32,
    pub size: u64,
    pub class: Class,
    pub zidx: u32,
}

pub struct Part {
    pub on_disk: bool,
    pub md5_ok: Option<bool>,
    pub file_size: u64,
    pub is_zip: bool,
    names: Vec<(String, u32, u64, u32)>, // lowercase path, crc, size, zip index
    pub items: Vec<Item>,
    /// a release folder instead of a zip: the file of each entry index ([`Release`])
    pub files: Option<Vec<PathBuf>>,
    /// a loose file (init) stored as this entry of the zip named by the row ([`Release`] from a zip)
    pub entry: Option<u32>,
}

impl Part {
    /// A part read from a release folder: (lowercase path, crc, size, index) and the file per index.
    pub(super) fn folder(file_size: u64, names: Vec<(String, u32, u64, u32)>, files: Vec<PathBuf>) -> Part {
        Part { on_disk: true, md5_ok: None, file_size, is_zip: false, names, items: vec![], files: Some(files), entry: None }
    }

    /// A part made of some entries of a release zip (the row names the zip).
    pub(super) fn zip_entries(names: Vec<(String, u32, u64, u32)>) -> Part {
        Part { on_disk: true, md5_ok: None, file_size: names.iter().map(|n| n.2).sum(), is_zip: true, names, items: vec![], files: None, entry: None }
    }

    /// A loose file of a release (init file, exe): no entries; `entry` if it is inside the release zip.
    pub(super) fn loose(entry: Option<u32>) -> Part {
        Part { on_disk: true, md5_ok: None, file_size: 0, is_zip: false, names: vec![], items: vec![], files: None, entry }
    }

    /// Whether the engine can mount it (a readable zip or a release folder).
    pub fn readable(&self) -> bool {
        self.is_zip || self.files.is_some()
    }
}

/// Reads entries of one part by index.
pub enum PartReader<'a> {
    Zip(zip::ZipArchive<BufReader<File>>),
    Files(&'a [PathBuf]),
}

impl PartReader<'_> {
    pub fn read(&mut self, idx: u32) -> Result<Vec<u8>> {
        match self {
            PartReader::Zip(z) => {
                let mut f = z.by_index(idx as usize)?;
                let mut b = Vec::with_capacity(f.size() as usize);
                f.read_to_end(&mut b)?;
                Ok(b)
            }
            PartReader::Files(f) => super::release::read_file(f.get(idx as usize).ok_or_else(|| anyhow::anyhow!("entry {idx} out of range"))?),
        }
    }
}

/// Rows of `updates_faf_files.csv`. Several rows for the same (fileId, version) are reduced to the one
/// with the highest row id (the later upload; e.g. fileId 18 / 3832 has a broken `projectiles_3832.nx2`,
/// row 2657, superseded by `projectiles.3832.nx2`, row 2658), so every resolver sees exactly one row per
/// (fileId, version) and the "highest version <= N" rule has no ties.
fn read_rows(p: &Path) -> Result<Vec<Row>> {
    let mut v: Vec<(u64, Row)> = vec![];
    for (n, l) in BufReader::new(File::open(p)?).lines().enumerate() {
        let l = l?;
        let c: Vec<&str> = l.trim().split(',').collect();
        if c.len() < 6 {
            continue;
        }
        let ctx = || format!("{}:{}", p.display(), n + 1);
        v.push((c[0].parse().with_context(ctx)?, Row { file_id: c[1].parse().with_context(ctx)?, version: c[2].parse().with_context(ctx)?, name: c[3].into(), md5: c[4].to_lowercase() }));
    }
    let mut best: HashMap<(u32, u32), usize> = HashMap::new();
    for (i, (id, r)) in v.iter().enumerate() {
        match best.get(&(r.file_id, r.version)) {
            Some(&j) => {
                let (jid, jr) = &v[j];
                if jr.name != r.name || jr.md5 != r.md5 {
                    let (keep, drop) = if id > jid { (r, jr) } else { (jr, r) };
                    log::debug!("fileId {} version {} has two rows; using {} (higher row id), ignoring {}", r.file_id, r.version, keep.name, drop.name);
                }
                if id > jid {
                    best.insert((r.file_id, r.version), i);
                }
            }
            None => {
                best.insert((r.file_id, r.version), i);
            }
        }
    }
    let keep: HashSet<usize> = best.into_values().collect();
    Ok(v.into_iter().enumerate().filter(|(i, _)| keep.contains(i)).map(|(_, (_, r))| r).collect())
}

fn load_baseline(paths: &[std::path::PathBuf]) -> Result<Vec<Entry>> {
    let mut v = vec![];
    for p in paths {
        for l in BufReader::new(File::open(p).with_context(|| p.display().to_string())?).lines() {
            let e: Entry = serde_json::from_str(&l?)?;
            if e.entry.is_some() && e.crc32.is_some() {
                v.push(e);
            }
        }
    }
    Ok(v)
}

fn load_part(dir: &Path, name: &str, want_md5: &str, check_md5: bool) -> Part {
    let p = dir.join(name);
    let mut part = Part { on_disk: false, md5_ok: None, file_size: 0, is_zip: false, names: vec![], items: vec![], files: None, entry: None };
    let Ok(f) = File::open(&p) else { return part };
    part.on_disk = true;
    part.file_size = f.metadata().map(|m| m.len()).unwrap_or(0);
    if check_md5 {
        let mut h = Md5::new();
        let mut r = BufReader::with_capacity(1 << 20, &f);
        let mut buf = vec![0u8; 1 << 20];
        let mut ok = true;
        loop {
            match r.read(&mut buf) {
                Ok(0) => break,
                Ok(k) => h.update(&buf[..k]),
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        let got = crate::util::hex(&h.finalize());
        part.md5_ok = Some(ok && got == want_md5);
    }
    let lower = name.to_lowercase();
    if lower.ends_with(".nxt") || lower.ends_with(".nx2") || lower.ends_with(".faf") {
        if let Ok(mut z) = zip::ZipArchive::new(BufReader::new(f)) {
            part.is_zip = true;
            for i in 0..z.len() {
                if let Ok(f) = z.by_index_raw(i) {
                    if f.is_dir() {
                        continue;
                    }
                    let n = String::from_utf8_lossy(f.name_raw()).to_lowercase().replace('\\', "/");
                    part.names.push((n, f.crc32(), f.size(), i as u32));
                }
            }
        }
    }
    part
}

pub struct Model {
    pub rows: Vec<Row>,
    pub logical: HashMap<u32, String>,
    pub parts: Vec<Part>,
    pub id_names: Vec<String>,
    pub id_in_base: Vec<bool>,
}

impl Model {
    /// The bytes of a loose file row (init file, exe), wherever it is stored.
    pub fn read_loose(&self, dir: &Path, row: usize) -> Result<Vec<u8>> {
        let p = dir.join(&self.rows[row].name);
        match self.parts[row].entry {
            Some(i) => PartReader::Zip(zip::ZipArchive::new(BufReader::new(File::open(&p).with_context(|| p.display().to_string())?))?).read(i),
            None => std::fs::read(&p).with_context(|| p.display().to_string()),
        }
    }

    /// Open the part of row `row` for reading entries (`dir`: the legacy directory; release rows carry
    /// absolute paths).
    pub fn open_part(&self, dir: &Path, row: usize) -> Result<PartReader<'_>> {
        match &self.parts[row].files {
            Some(f) => Ok(PartReader::Files(f)),
            None => {
                let p = dir.join(&self.rows[row].name);
                Ok(PartReader::Zip(zip::ZipArchive::new(BufReader::new(File::open(&p).with_context(|| p.display().to_string())?))?))
            }
        }
    }
}

/// `releases` (source trees) replace the legacy rows of their versions for the files they supply.
pub fn build(dir: &Path, files_csv: &Path, logical_csv: &Path, baselines: &[std::path::PathBuf], releases: &[Release], check_md5: bool) -> Result<Model> {
    let mut rows = read_rows(files_csv)?;
    let logical: HashMap<u32, String> = BufReader::new(File::open(logical_csv)?)
        .lines()
        .collect::<std::io::Result<Vec<_>>>()?
        .into_iter()
        .filter_map(|l| {
            let c: Vec<_> = l.split(',').map(str::to_string).collect();
            Some((c.get(1)?.parse().ok()?, c.get(2)?.clone()))
        })
        .collect();

    // --- baseline index
    let base = load_baseline(baselines)?;
    let mut base_path: HashMap<String, Vec<(u32, u64)>> = HashMap::new();
    let mut base_content: HashSet<(u32, u64)> = HashSet::new();
    for e in &base {
        let k = (e.crc32.unwrap(), e.size);
        base_path.entry(e.entry.as_ref().unwrap().to_lowercase()).or_default().push(k);
        base_content.insert(k);
    }
    log::debug!("baseline: {} paths, {} distinct contents", base_path.len(), base_content.len());

    // --- load all parts in parallel (md5 + central directory)
    log::info!("reading {} rows (md5 check: {check_md5}) ...", rows.len());
    let mut parts: Vec<Part> = rows.par_iter().map(|r| load_part(dir, &r.name, &r.md5, check_md5)).collect();
    for rel in releases {
        let add = rel.rows(&logical)?;
        let replaced: HashSet<u32> = add.iter().map(|(r, _)| r.file_id).collect();
        let keep: Vec<bool> = rows.iter().map(|r| !(r.version == rel.version && replaced.contains(&r.file_id))).collect();
        let mut k = keep.iter();
        rows.retain(|_| *k.next().unwrap());
        let mut k = keep.iter();
        parts.retain(|_| *k.next().unwrap());
        log::info!("release {} from {}: {} files", rel.version, rel.source.display(), add.iter().map(|(_, p)| p.names.len()).sum::<usize>());
        for (r, p) in add {
            rows.push(r);
            parts.push(p);
        }
    }

    // intern paths, classify
    let mut ids: HashMap<String, u32> = HashMap::new();
    let mut id_names: Vec<String> = vec![];
    let mut id_in_base: Vec<bool> = vec![];
    for part in parts.iter_mut() {
        let names = std::mem::take(&mut part.names);
        for (n, crc, size, zidx) in names {
            let id = *ids.entry(n.clone()).or_insert_with(|| {
                id_in_base.push(base_path.contains_key(&n));
                id_names.push(n.clone());
                (id_names.len() - 1) as u32
            });
            let class = match base_path.get(&n) {
                Some(v) if v.contains(&(crc, size)) => Class::Identical,
                Some(_) => Class::Modified,
                None if base_content.contains(&(crc, size)) && size > 0 => Class::Copy,
                None => Class::New,
            };
            part.items.push(Item { path: id, crc, size, class, zidx });
        }
    }

    Ok(Model { rows, logical, parts, id_names, id_in_base })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::legacy::mount::current_rows;
    use std::io::Write as _;

    fn zip_with(p: &Path, files: &[(&str, &[u8])]) {
        let mut z = zip::ZipWriter::new(File::create(p).unwrap());
        for (n, b) in files {
            z.start_file(*n, zip::write::SimpleFileOptions::default()).unwrap();
            z.write_all(b).unwrap();
        }
        z.finish().unwrap();
    }

    #[test]
    fn rows_resolution_and_classification() {
        let d = std::env::temp_dir().join(format!("faf-deltaforge-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // fileId 18 at 3832 twice: the later row (higher id) wins, whatever the line order
        std::fs::write(d.join("files.csv"), "11,18,3830,p.3830.nx2,x,0\n13,18,3832,p.3832.nx2,x,0\n12,18,3832,p_3832.nx2,x,0\n20,1,3831,exe,x,0\n").unwrap();
        std::fs::write(d.join("logical.csv"), "1,18,projectiles.nx2,gamedata\n1,1,ForgedAlliance.exe,bin\n").unwrap();
        let rows = read_rows(&d.join("files.csv")).unwrap();
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().any(|r| r.name == "p.3832.nx2") && !rows.iter().any(|r| r.name == "p_3832.nx2"));

        // retail baseline: one entry; FAF parts: identical, modified, copy (other path), new
        let base = d.join("base.jsonl");
        let e = |entry: &str, data: &[u8]| crate::legacy::retail::Entry { file: "gamedata/x.scd".into(), entry: Some(entry.into()), size: data.len() as u64, crc32: Some(crc32(data)), hash: crate::util::content_hash(data) };
        crate::legacy::retail::write_inventory(&[e("a.lua", b"retail a"), e("b.lua", b"retail b")], &base).unwrap();
        zip_with(&d.join("p.3830.nx2"), &[("a.lua", b"retail a"), ("b.lua", b"faf b"), ("c.lua", b"retail b"), ("d.lua", b"faf d")]);
        zip_with(&d.join("p.3832.nx2"), &[("a.lua", b"faf a")]);
        std::fs::write(d.join("p_3832.nx2"), b"not a zip").unwrap();
        let m = build(&d, &d.join("files.csv"), &d.join("logical.csv"), &[base], &[], false).unwrap();
        let ri = m.rows.iter().position(|r| r.name == "p.3830.nx2").unwrap();
        let class: HashMap<&str, Class> = m.parts[ri].items.iter().map(|it| (m.id_names[it.path as usize].as_str(), it.class)).collect();
        assert!(class["a.lua"] == Class::Identical && class["b.lua"] == Class::Modified && class["c.lua"] == Class::Copy && class["d.lua"] == Class::New);
        // version resolution: highest version <= N per fileId
        let name = |v: u32, fid: u32| current_rows(&m, v).get(&fid).map(|&i| m.rows[i].name.clone());
        assert_eq!(name(3829, 18), None);
        assert_eq!(name(3831, 18).as_deref(), Some("p.3830.nx2"));
        assert_eq!(name(3840, 18).as_deref(), Some("p.3832.nx2"));
        assert_eq!(name(3830, 1), None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    fn crc32(b: &[u8]) -> u32 {
        let mut c = !0u32;
        for &x in b {
            c ^= x as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
            }
        }
        !c
    }
}

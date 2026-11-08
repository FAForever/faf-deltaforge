use anyhow::{Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::Path;
use walkdir::WalkDir;

#[derive(Serialize, Deserialize, Clone)]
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

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hash_reader(mut r: impl Read) -> Result<(u64, String)> {
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut n = 0u64;
    loop {
        let k = r.read(&mut buf)?;
        if k == 0 {
            break;
        }
        h.update(&buf[..k]);
        n += k as u64;
    }
    Ok((n, format!("sha256:{}", hex(&h.finalize()))))
}

fn is_archive(p: &Path) -> bool {
    matches!(
        p.extension().and_then(|e| e.to_str()).map(|e| e.to_lowercase()).as_deref(),
        Some("scd" | "zip" | "nxt" | "nx2")
    )
}

fn scan_file(root: &Path, p: &Path) -> Result<Vec<Entry>> {
    let rel = p.strip_prefix(root)?.to_string_lossy().replace('\\', "/");
    if is_archive(p) {
        let mut z = zip::ZipArchive::new(BufReader::new(File::open(p)?))
            .with_context(|| format!("opening {}", p.display()))?;
        let mut out = vec![];
        for i in 0..z.len() {
            let mut f = z.by_index(i)?;
            if f.is_dir() {
                continue;
            }
            let (size, hash) = hash_reader(&mut f)?;
            out.push(Entry {
                file: rel.clone(),
                entry: Some(String::from_utf8_lossy(f.name_raw()).into_owned()),
                size,
                crc32: Some(f.crc32()),
                hash,
            });
        }
        Ok(out)
    } else {
        let (size, hash) = hash_reader(File::open(p)?)?;
        Ok(vec![Entry { file: rel, entry: None, size, crc32: None, hash }])
    }
}

pub fn scan_entries(root: &Path) -> Result<Vec<Entry>> {
    let files: Vec<_> = WalkDir::new(root).into_iter().filter_map(|e| e.ok()).filter(|e| e.file_type().is_file()).map(|e| e.into_path()).collect();
    let results: Vec<_> = files.par_iter().map(|p| scan_file(root, p).map_err(|e| (p, e))).collect();
    let mut all = vec![];
    for r in results {
        match r {
            Ok(v) => all.extend(v),
            // an unreadable file is left out of the index (its content cannot be a patch source), but say so
            Err((p, e)) => eprintln!("warning: skipping {}: {e:#}", p.display()),
        }
    }
    all.sort_by(|a, b| (&a.file, &a.entry).cmp(&(&b.file, &b.entry)));
    Ok(all)
}

pub fn scan(root: &Path, out: &Path) -> Result<()> {
    let files: Vec<_> = WalkDir::new(root)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .map(|e| e.into_path())
        .collect();
    let results: Vec<_> = files
        .par_iter()
        .map(|p| scan_file(root, p).map_err(|e| (p.clone(), e)))
        .collect();
    let mut w = BufWriter::new(File::create(out)?);
    let (mut n, mut errs) = (0usize, 0usize);
    let mut all: Vec<Entry> = vec![];
    for r in results {
        match r {
            Ok(v) => all.extend(v),
            Err((p, e)) => {
                errs += 1;
                eprintln!("skip {}: {e:#}", p.display());
            }
        }
    }
    all.sort_by(|a, b| (&a.file, &a.entry).cmp(&(&b.file, &b.entry)));
    for e in &all {
        writeln!(w, "{}", serde_json::to_string(e)?)?;
        n += 1;
    }
    eprintln!("{n} entries from {} files ({errs} errors) -> {}", files.len(), out.display());
    Ok(())
}

fn load(p: &Path) -> Result<BTreeMap<String, Entry>> {
    let mut m = BTreeMap::new();
    for l in BufReader::new(File::open(p)?).lines() {
        let e: Entry = serde_json::from_str(&l?)?;
        m.insert(e.key(), e);
    }
    Ok(m)
}

pub fn diff(a: &Path, b: &Path, limit: usize) -> Result<()> {
    let (ma, mb) = (load(a)?, load(b)?);
    let (mut same, mut differ, mut only_a, mut only_b) = (0, vec![], vec![], vec![]);
    for (k, ea) in &ma {
        match mb.get(k) {
            Some(eb) if eb.hash == ea.hash => same += 1,
            Some(eb) => differ.push((k, ea, eb)),
            None => only_a.push(k),
        }
    }
    for k in mb.keys() {
        if !ma.contains_key(k) {
            only_b.push(k);
        }
    }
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

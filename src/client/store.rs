//! The client's work directory:
//!
//! ```text
//! <work>/.lock                     held while an install runs
//! <work>/retail_index.jsonl        inventory of the retail install (+ retail_index.root: which one)
//! <work>/trust.json                highest index sequence seen per repo id (rollback protection)
//! <work>/store/<sha256 hex>        content store: every built content, named by its hash
//! <work>/trees/<version>/...       one tree per version: hard links into the store + mounts.json
//! ```
use anyhow::{Context, Result};
use std::collections::HashSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::util::{content_hash, hash_hex, write_atomic};

/// Whether another directory entry (a tree) links the same file. Without hard links (other platforms, or
/// the copy fallback) trees hold copies, and evicting the store file does free its space.
#[cfg(unix)]
fn linked_from_a_tree(md: &std::fs::Metadata) -> bool {
    std::os::unix::fs::MetadataExt::nlink(md) > 1
}

#[cfg(not(unix))]
fn linked_from_a_tree(_md: &std::fs::Metadata) -> bool {
    false
}

/// Exclusive lock on a work directory (released on drop).
pub struct WorkLock(#[allow(dead_code)] File);

impl WorkLock {
    pub fn acquire(work: &Path) -> Result<WorkLock> {
        std::fs::create_dir_all(work)?;
        let f = File::create(work.join(".lock"))?;
        if f.try_lock().is_err() {
            eprintln!("waiting for another install using {} ...", work.display());
            f.lock()?;
        }
        Ok(WorkLock(f))
    }
}

/// Content-addressed store. Callers must hold the [`WorkLock`].
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn open(work: &Path) -> Result<Store> {
        let dir = work.join("store");
        std::fs::create_dir_all(&dir)?;
        // leftovers of an interrupted install (we hold the lock, so nobody else is writing)
        for f in std::fs::read_dir(&dir)? {
            let f = f?;
            if f.file_name().to_string_lossy().ends_with(".tmp") {
                std::fs::remove_file(f.path())?;
            }
        }
        Ok(Store { dir })
    }

    pub fn path(&self, hash: &str) -> PathBuf {
        self.dir.join(hash_hex(hash))
    }

    pub fn exists(&self, hash: &str) -> bool {
        self.path(hash).exists()
    }

    /// Content `hash` if stored and intact. A damaged file (tree files are hard links into the store, so
    /// anything that writes to a tree writes here too) is removed so it gets rebuilt.
    pub fn get(&self, hash: &str) -> Result<Option<Vec<u8>>> {
        let p = self.path(hash);
        match std::fs::read(&p) {
            Ok(b) if content_hash(&b) == hash => Ok(Some(b)),
            Ok(_) => {
                eprintln!("warning: store content {hash} is damaged, rebuilding it");
                let _ = std::fs::remove_file(&p);
                Ok(None)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| p.display().to_string()),
        }
    }

    /// Whether `hash` is stored intact; marks it as recently used.
    pub fn check_and_touch(&self, hash: &str, size: u64) -> Result<bool> {
        let p = self.path(hash);
        if !p.metadata().is_ok_and(|m| m.len() == size) || self.get(hash)?.is_none() {
            let _ = std::fs::remove_file(&p);
            return Ok(false);
        }
        File::options().write(true).open(&p)?.set_modified(SystemTime::now())?;
        Ok(true)
    }

    pub fn put(&self, hash: &str, data: &[u8]) -> Result<()> {
        write_atomic(&self.path(hash), data)
    }

    /// Evict least recently used contents not in `keep` until the store is at most `limit` bytes.
    /// Contents still hard-linked from a remaining tree are not evicted: removing them would free no disk
    /// space and would force a download when switching back to that version. Returns (files, bytes).
    pub fn evict(&self, keep: &HashSet<&str>, limit: u64) -> Result<(usize, u64)> {
        let mut files: Vec<(SystemTime, u64, PathBuf, bool)> = vec![];
        for f in std::fs::read_dir(&self.dir)? {
            let f = f?;
            let md = f.metadata()?;
            let name = f.file_name().to_string_lossy().into_owned();
            files.push((md.modified()?, md.len(), f.path(), keep.contains(name.as_str()) || linked_from_a_tree(&md)));
        }
        let mut cur: u64 = files.iter().map(|f| f.1).sum();
        let mut evicted = (0usize, 0u64);
        files.sort_by_key(|f| f.0);
        for (_, sz, p, used) in &files {
            if cur <= limit {
                break;
            }
            if !used {
                std::fs::remove_file(p)?;
                cur -= sz;
                evicted.0 += 1;
                evicted.1 += sz;
            }
        }
        Ok(evicted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_detects_damage_and_evicts_lru() {
        let w = std::env::temp_dir().join(format!("dfnx-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&w);
        let _lock = WorkLock::acquire(&w).unwrap();
        let s = Store::open(&w).unwrap();
        let (a, b) = (b"aaaa".to_vec(), b"bbbbbbbb".to_vec());
        let (ha, hb) = (content_hash(&a), content_hash(&b));
        s.put(&ha, &a).unwrap();
        s.put(&hb, &b).unwrap();
        assert!(s.check_and_touch(&ha, 4).unwrap());
        assert!(!s.check_and_touch(&ha, 5).unwrap(), "wrong size");
        assert!(!s.exists(&ha), "removed after a failed check");
        s.put(&ha, &a).unwrap();
        std::fs::write(s.path(&hb), b"BBBBBBBB").unwrap(); // same size, different content
        assert!(s.get(&hb).unwrap().is_none());
        assert!(!s.exists(&hb));
        s.put(&hb, &b).unwrap();
        // limit 4 bytes, keep b: a is evicted although it is newer
        let keep: HashSet<&str> = HashSet::from([hash_hex(&hb)]);
        #[cfg(unix)]
        {
            // ... unless a tree still links it: evicting would free nothing
            let tree = w.join("tree-a");
            std::fs::hard_link(s.path(&ha), &tree).unwrap();
            assert_eq!(s.evict(&keep, 4).unwrap(), (0, 0));
            std::fs::remove_file(tree).unwrap();
        }
        assert_eq!(s.evict(&keep, 4).unwrap(), (1, 4));
        assert!(s.exists(&hb) && !s.exists(&ha));
        std::fs::remove_dir_all(&w).unwrap();
    }
}

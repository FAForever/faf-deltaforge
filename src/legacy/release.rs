//! Releases from a source tree: a version built from a checkout of the fa repo (e.g. `git archive <tag>`)
//! instead of the legacy zips and version tables.
//!
//! The FAF deployment zips each top-level folder of the fa repo into the part of the same name
//! (`lua/` -> `lua.nx2`, entries `lua/...`) and ships `init_faf.lua`; at 3719 the shipped parts equal the
//! git tag file for file. A release supplies, for version V, one part per `.nx2` file of
//! `updates_faf.csv` whose folder the tree has, the init file if the tree has one, and optionally an exe
//! build. These replace the legacy rows of the same version; everything else (version resolution, mount
//! plan, recipes, gate) is unchanged.
//!
//! A part whose folder the tree lacks is *not* supplied, so the previous row stays current, as with
//! the deployment: `modules` left the fa repo long ago, yet every release up to 3840 still mounts
//! `modules.3677.nxt` (14 files the engine sees). Likewise a release without an exe uses the newest
//! legacy exe build <= V.
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use super::history::{Part, Row};
use super::mount::{FILE_ID_EXE, FILE_ID_INIT};

/// The init file of a tree (the one the `faf` featured mod ships).
pub const INIT_FILE: &str = "init_faf.lua";

#[derive(Clone, Debug)]
pub struct Release {
    pub version: u32,
    /// source tree (folders = parts, plus init_faf.lua)
    pub dir: PathBuf,
    /// exe build for this version (the fa repo does not contain it)
    pub exe: Option<PathBuf>,
}

impl Release {
    /// `<version>=<dir>[:<exe file>]`
    pub fn parse(spec: &str) -> Result<Release> {
        let (v, rest) = spec.split_once('=').with_context(|| format!("release {spec:?}: expected <version>=<dir>[:<exe>]"))?;
        let version = v.trim().parse().with_context(|| format!("release {spec:?}: bad version"))?;
        let (dir, exe) = match rest.rsplit_once(':') {
            Some((d, e)) if !d.is_empty() && !e.is_empty() => (d, Some(PathBuf::from(e))),
            _ => (rest, None),
        };
        Ok(Release { version, dir: dir.into(), exe })
    }

    /// The rows and parts this release contributes (fileIds from `updates_faf.csv`).
    pub(super) fn rows(&self, logical: &HashMap<u32, String>) -> Result<Vec<(Row, Part)>> {
        if !self.dir.is_dir() {
            bail!("release {}: {} is not a directory", self.version, self.dir.display());
        }
        let abs = |p: &Path| std::fs::canonicalize(p).with_context(|| format!("release {}: {}", self.version, p.display()));
        let row = |file_id: u32, name: String| Row { file_id, version: self.version, name, md5: String::new() };
        let mut out = vec![];
        let mut ids: Vec<(&u32, &String)> = logical.iter().collect();
        ids.sort();
        for (&fid, name) in ids {
            let Some(folder) = name.to_lowercase().strip_suffix(".nx2").map(String::from) else { continue };
            let src = self.dir.join(&folder);
            if !src.is_dir() {
                continue; // not built by this release: the previous part stays current
            }
            let mut files: Vec<(String, PathBuf)> = vec![];
            for e in walkdir::WalkDir::new(&src).sort_by_file_name() {
                let e = e?;
                if e.file_type().is_file() {
                    let rel = e.path().strip_prefix(&self.dir)?.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
                    files.push((rel.to_lowercase(), e.path().to_path_buf()));
                }
            }
            let mut names = vec![];
            let mut size = 0;
            for (i, (n, p)) in files.iter().enumerate() {
                let b = std::fs::read(p)?;
                size += b.len() as u64;
                names.push((n.clone(), crc32(&b), b.len() as u64, i as u32));
            }
            out.push((row(fid, abs(&src)?.display().to_string()), Part::folder(size, names, files.into_iter().map(|f| f.1).collect())));
        }
        let init = self.dir.join(INIT_FILE);
        if init.is_file() {
            out.push((row(FILE_ID_INIT, abs(&init)?.display().to_string()), Part::loose()));
        }
        if let Some(exe) = &self.exe {
            out.push((row(FILE_ID_EXE, abs(exe)?.display().to_string()), Part::loose()));
        }
        Ok(out)
    }
}

/// CRC-32 (IEEE), as zip central directories store it.
pub fn crc32(b: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let t = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
            }
            *e = c;
        }
        t
    });
    !b.iter().fold(!0u32, |c, &x| t[((c ^ x as u32) & 0xff) as usize] ^ (c >> 8))
}

/// Read a whole file (helper for release parts).
pub(super) fn read_file(p: &Path) -> Result<Vec<u8>> {
    let mut b = vec![];
    std::fs::File::open(p).with_context(|| p.display().to_string())?.read_to_end(&mut b)?;
    Ok(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_and_crc() {
        let r = Release::parse("3719=work/fa-3719").unwrap();
        assert_eq!((r.version, r.dir.as_path(), r.exe), (3719, Path::new("work/fa-3719"), None));
        let r = Release::parse("20001=/t/dev:/x/ForgedAlliance.exe").unwrap();
        assert_eq!(r.exe.as_deref(), Some(Path::new("/x/ForgedAlliance.exe")));
        assert!(Release::parse("work/fa").is_err());
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }
}

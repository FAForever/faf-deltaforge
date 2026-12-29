//! Releases from a source tree: a version built from the fa repo instead of the legacy zips and version
//! tables. The source is a directory (a checkout) or, better, a zip of it
//! (`git archive --format=zip <tag>`): parts are then read from its central directory like the legacy
//! zips, and an export costs one file instead of thousands (inodes add up over many releases).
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
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

use super::history::{Part, Row};
use super::mount::{FILE_ID_EXE, FILE_ID_INIT};

/// The init file of a tree (the one the `faf` featured mod ships).
pub const INIT_FILE: &str = "init_faf.lua";

#[derive(Clone, Debug)]
pub struct Release {
    pub version: u32,
    /// source tree: a directory or a `.zip` of it (folders = parts, plus init_faf.lua)
    pub source: PathBuf,
    /// exe build for this version (the fa repo does not contain it)
    pub exe: Option<PathBuf>,
}

impl Release {
    /// `<version>=<dir or zip>[:<exe file>]`
    pub fn parse(spec: &str) -> Result<Release> {
        let (v, rest) = spec.split_once('=').with_context(|| format!("release {spec:?}: expected <version>=<dir|zip>[:<exe>]"))?;
        let version = v.trim().parse().with_context(|| format!("release {spec:?}: bad version"))?;
        // the colon of a drive letter (`G:/fa.zip`) does not separate anything
        let b = rest.as_bytes();
        let is_drive = |i: usize| {
            cfg!(windows) && i > 0 && b[i - 1].is_ascii_alphabetic() && (i == 1 || b[i - 2] == b':') && matches!(b.get(i + 1), Some(b'/' | b'\\'))
        };
        let colon = rest.rmatch_indices(':').map(|(i, _)| i).find(|&i| !is_drive(i));
        let (dir, exe) = match colon.map(|i| (&rest[..i], &rest[i + 1..])) {
            Some((d, e)) if !d.is_empty() && !e.is_empty() => (d, Some(PathBuf::from(e))),
            _ => (rest, None),
        };
        Ok(Release { version, source: dir.into(), exe })
    }

    /// The rows and parts this release contributes (fileIds from `updates_faf.csv`).
    pub(super) fn rows(&self, logical: &HashMap<u32, String>) -> Result<Vec<(Row, Part)>> {
        let abs = |p: &Path| std::fs::canonicalize(p).with_context(|| format!("release {}: {}", self.version, p.display()));
        let row = |file_id: u32, name: String| Row { file_id, version: self.version, name, md5: String::new() };
        let mut ids: Vec<(u32, String)> = logical.iter().filter_map(|(&f, n)| Some((f, n.to_lowercase().strip_suffix(".nx2")?.to_string()))).collect();
        ids.sort();
        let mut out = if self.source.is_file() {
            self.zip_rows(&ids, &abs(&self.source)?.display().to_string())?
        } else if self.source.is_dir() {
            self.dir_rows(&ids, &abs, &row)?
        } else {
            bail!("release {}: {} is neither a directory nor a zip", self.version, self.source.display());
        };
        if let Some(exe) = &self.exe {
            out.push((row(FILE_ID_EXE, abs(exe)?.display().to_string()), Part::loose(None)));
        }
        Ok(out)
    }

    /// Parts and init from a zip of the tree: entries are referenced in place (central directory).
    fn zip_rows(&self, ids: &[(u32, String)], zip_path: &str) -> Result<Vec<(Row, Part)>> {
        let row = |file_id: u32| Row { file_id, version: self.version, name: zip_path.to_string(), md5: String::new() };
        let mut z = zip::ZipArchive::new(BufReader::new(File::open(zip_path)?)).with_context(|| format!("release {}: {zip_path} is not a zip", self.version))?;
        let (mut by_folder, mut init): (HashMap<String, Vec<(String, u32, u64, u32)>>, Option<u32>) = (HashMap::new(), None);
        for i in 0..z.len() {
            let f = z.by_index_raw(i)?;
            if f.is_dir() {
                continue;
            }
            let n = String::from_utf8_lossy(f.name_raw()).to_lowercase().replace('\\', "/");
            if n == INIT_FILE {
                init = Some(i as u32);
            } else if let Some((top, _)) = n.split_once('/') {
                by_folder.entry(top.to_string()).or_default().push((n.clone(), f.crc32(), f.size(), i as u32));
            }
        }
        let mut out = vec![];
        for (fid, folder) in ids {
            // a folder the tree lacks is not built by this release: the previous part stays current
            if let Some(names) = by_folder.remove(folder) {
                out.push((row(*fid), Part::zip_entries(names)));
            }
        }
        if let Some(i) = init {
            out.push((row(FILE_ID_INIT), Part::loose(Some(i))));
        }
        Ok(out)
    }

    /// Parts and init from a directory: every file is read once (CRC).
    fn dir_rows(&self, ids: &[(u32, String)], abs: &dyn Fn(&Path) -> Result<PathBuf>, row: &dyn Fn(u32, String) -> Row) -> Result<Vec<(Row, Part)>> {
        let mut out = vec![];
        for (fid, folder) in ids {
            let fid = *fid;
            let src = self.source.join(folder);
            if !src.is_dir() {
                continue; // not built by this release: the previous part stays current
            }
            let mut files: Vec<(String, PathBuf)> = vec![];
            for e in walkdir::WalkDir::new(&src).sort_by_file_name() {
                let e = e?;
                if e.file_type().is_file() {
                    let rel = e.path().strip_prefix(&self.source)?.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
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
        let init = self.source.join(INIT_FILE);
        if init.is_file() {
            out.push((row(FILE_ID_INIT, abs(&init)?.display().to_string()), Part::loose(None)));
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
        assert_eq!((r.version, r.source.as_path(), r.exe), (3719, Path::new("work/fa-3719"), None));
        let r = Release::parse("20001=/t/dev:/x/ForgedAlliance.exe").unwrap();
        assert_eq!(r.exe.as_deref(), Some(Path::new("/x/ForgedAlliance.exe")));
        assert!(Release::parse("work/fa").is_err());
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[cfg(windows)]
    #[test]
    fn spec_with_drive_letters() {
        for (spec, source, exe) in [
            ("3841=G:/fa-3841.zip", "G:/fa-3841.zip", None),
            (r"3841=G:\fa-3841.zip", r"G:\fa-3841.zip", None),
            ("3841=G:/fa.zip:bin/fa.exe", "G:/fa.zip", Some("bin/fa.exe")),
            ("3841=work/fa.zip:C:/fa.exe", "work/fa.zip", Some("C:/fa.exe")),
            ("3841=G:/fa.zip:C:/fa.exe", "G:/fa.zip", Some("C:/fa.exe")),
        ] {
            let r = Release::parse(spec).unwrap();
            assert_eq!((r.source.as_path(), r.exe.as_deref()), (Path::new(source), exe.map(Path::new)), "{spec}");
        }
    }
}

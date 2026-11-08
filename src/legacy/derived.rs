//! `derived_sources.csv` (written by the `compliance` analysis): FAF contents that contain retail bytes
//! from files other than the retail file at the same path, and which retail files those are. Publish
//! adds them to the patch dictionary so the bytes come from the client's own install.
//!
//! Format: `path,crc,size,class,sources` with `sources` = `edition|file|entry|windows;...`
//! (`entry` empty for a loose file).
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

/// (path, crc32, size) -> [(edition, file, entry)]
pub type DerivedSources = HashMap<(String, u32, u64), Vec<(usize, String, String)>>;

/// Empty if the file does not exist (then publish uses same-path sources only).
pub fn load(p: &Path) -> Result<DerivedSources> {
    let mut out: DerivedSources = HashMap::new();
    if !p.exists() {
        return Ok(out);
    }
    for (n, l) in BufReader::new(File::open(p)?).lines().enumerate().skip(1) {
        let l = l?;
        let ctx = || format!("{}:{}", p.display(), n + 1);
        let c: Vec<&str> = l.splitn(5, ',').collect();
        if c.len() < 5 {
            bail!("{}: expected 5 columns", ctx());
        }
        let mut srcs = vec![];
        for x in c[4].split(';').filter(|x| !x.is_empty()) {
            let f: Vec<&str> = x.split('|').collect();
            if f.len() < 3 {
                bail!("{}: bad source {x:?}", ctx());
            }
            srcs.push((f[0].parse().with_context(ctx)?, f[1].to_string(), f[2].to_string()));
        }
        out.insert((c[0].to_string(), u32::from_str_radix(c[1], 16).with_context(ctx)?, c[2].parse().with_context(ctx)?), srcs);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_rejects() {
        let d = std::env::temp_dir().join(format!("faf-deltaforge-derived-{}.csv", std::process::id()));
        std::fs::write(&d, "path,crc,size,class,sources\nunits/a.dds,0000002a,10,new,0|gamedata/units.scd|units/b.dds|9;1|bin/x.dll||3\n").unwrap();
        let m = load(&d).unwrap();
        assert_eq!(m[&("units/a.dds".to_string(), 42, 10)], vec![(0, "gamedata/units.scd".into(), "units/b.dds".into()), (1, "bin/x.dll".into(), String::new())]);
        std::fs::write(&d, "h\nunits/a.dds,zz,10,new,\n").unwrap();
        assert!(load(&d).is_err());
        std::fs::remove_file(&d).unwrap();
        assert!(load(&d).unwrap().is_empty());
    }
}

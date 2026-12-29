//! Persisted client settings, so players do not repeat a dozen flags on every run.
//!
//! One TOML file (default `<config dir>/faf-deltaforge/config.toml`, e.g. `~/.config/...` on Linux,
//! `%APPDATA%` on Windows; `--config` / `$FAF_DELTAFORGE_CONFIG` name another). Every key is optional and
//! is the default of the same-named flag of `install` / `verify`; precedence is flag > environment
//! variable > config file > built-in default. Deliberately not configurable: `--insecure` (a
//! development switch must be typed on purpose, never persist).
//!
//! The file is managed with `faf-deltaforge config set|unset|show|path` or edited by hand; unknown keys
//! are an error (a typo must not silently fall back to a default). Relative paths in a hand-edited file
//! are relative to the file's directory, `~/` is the home directory; `config set` stores absolute paths.
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::repo::sign;
use crate::util::write_atomic;

pub const ENV_CONFIG: &str = "FAF_DELTAFORGE_CONFIG";

/// Built-in defaults of the optional keys (`channel` is `repo::format::DEFAULT_CHANNEL`).
pub const DEFAULT_CACHE_MB: u64 = 3072;
pub const DEFAULT_KEEP_TREES: usize = 3;

/// The keys, in the order `show` prints them.
pub const KEYS: &[&str] = &["repo", "pubkey", "retail", "work", "channel", "cache_mb", "keep_trees", "s3_endpoint", "s3_region"];

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Repository: directory, http(s)://host/base or s3://bucket/prefix
    pub repo: Option<String>,
    /// Trusted root public key (hex or path of a key file)
    pub pubkey: Option<String>,
    /// Retail install root (read only)
    pub retail: Option<PathBuf>,
    /// Work directory (retail index, content store, trees)
    pub work: Option<PathBuf>,
    pub channel: Option<String>,
    pub cache_mb: Option<u64>,
    pub keep_trees: Option<usize>,
    pub s3_endpoint: Option<String>,
    pub s3_region: Option<String>,
}

/// Default location of the config file; `None` if the platform has no config directory.
pub fn default_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("faf-deltaforge").join("config.toml"))
}

/// Default work directory when neither flag, variable nor config names one.
pub fn default_work() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("faf-deltaforge"))
}

/// Retail installs found in the usual places (Steam, GOG; Linux and Windows), best guess first.
pub fn detect_retail() -> Vec<PathBuf> {
    const NAME: &str = "Supreme Commander Forged Alliance";
    let mut c: Vec<PathBuf> = vec![];
    if let Some(h) = dirs::home_dir() {
        for steam in [".local/share/Steam", ".steam/steam", ".steam/root", ".var/app/com.valvesoftware.Steam/.local/share/Steam"] {
            c.push(h.join(steam).join("steamapps/common").join(NAME));
        }
        c.push(h.join("GOG Games/Supreme Commander - Forged Alliance"));
    }
    for pf in ["C:\\Program Files (x86)\\Steam", "C:\\Program Files\\Steam", "D:\\SteamLibrary"] {
        c.push(Path::new(pf).join("steamapps/common").join(NAME));
    }
    c.push(PathBuf::from("C:\\GOG Games\\Supreme Commander - Forged Alliance"));
    let mut seen = std::collections::HashSet::new();
    // symlinked Steam roots point at the same install: keep the first spelling of each
    c.into_iter().filter(|p| is_retail(p) && seen.insert(std::fs::canonicalize(p).unwrap_or(p.clone()))).collect()
}

/// Does the directory look like a Forged Alliance install?
pub fn is_retail(p: &Path) -> bool {
    p.join("bin/SupremeCommander.exe").is_file()
}

/// The file to use: the explicit path, else the default.
pub fn resolve_path(explicit: Option<&Path>) -> Result<PathBuf> {
    match explicit {
        Some(p) => Ok(p.to_path_buf()),
        None => default_path().ok_or_else(|| anyhow!("no config directory on this platform; give --config <file>")),
    }
}

fn expand(p: &Path, base: &Path) -> PathBuf {
    if let Ok(rest) = p.strip_prefix("~") {
        if let Some(h) = dirs::home_dir() {
            return h.join(rest);
        }
    }
    if p.is_relative() {
        base.join(p)
    } else {
        p.to_path_buf()
    }
}

impl Config {
    /// Load the config. An explicitly named file must exist; a missing default file is an empty config.
    pub fn load(explicit: Option<&Path>) -> Result<Config> {
        let path = resolve_path(explicit).or_else(|e| if explicit.is_none() { Ok(PathBuf::new()) } else { Err(e) })?;
        if path.as_os_str().is_empty() {
            return Ok(Config::default());
        }
        let txt = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && explicit.is_none() => return Ok(Config::default()),
            Err(e) => return Err(e).with_context(|| format!("reading config {}", path.display())),
        };
        let mut c: Config = toml::from_str(&txt).with_context(|| format!("config {}", path.display()))?;
        let base = path.parent().unwrap_or(Path::new("."));
        c.retail = c.retail.map(|p| expand(&p, base));
        c.work = c.work.map(|p| expand(&p, base));
        if let Some(k) = &c.pubkey {
            // a key file is a path; a hex key stays as it is
            if k.starts_with("~/") || k.starts_with("./") || k.starts_with("../") {
                c.pubkey = Some(expand(Path::new(k), base).to_string_lossy().into_owned());
            }
        }
        Ok(c)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
        }
        write_atomic(path, toml::to_string_pretty(self)?.as_bytes())
    }

    /// The value of a key as text (`None` = not set).
    pub fn get(&self, key: &str) -> Result<Option<String>> {
        Ok(match key {
            "repo" => self.repo.clone(),
            "pubkey" => self.pubkey.clone(),
            "retail" => self.retail.as_ref().map(|p| p.display().to_string()),
            "work" => self.work.as_ref().map(|p| p.display().to_string()),
            "channel" => self.channel.clone(),
            "cache_mb" => self.cache_mb.map(|v| v.to_string()),
            "keep_trees" => self.keep_trees.map(|v| v.to_string()),
            "s3_endpoint" => self.s3_endpoint.clone(),
            "s3_region" => self.s3_region.clone(),
            _ => bail!("unknown key {key:?}; keys: {}", KEYS.join(", ")),
        })
    }

    /// Set a key from text, validating it. Paths are made absolute (relative to the current directory
    /// now, so the setting does not change meaning when run from elsewhere later).
    pub fn set(&mut self, key: &str, value: &str) -> Result<()> {
        let abs = |v: &str| std::path::absolute(v).with_context(|| format!("path {v:?}"));
        match key {
            "repo" => self.repo = Some(normalize_repo(value)?),
            "pubkey" => {
                sign::load_public_key(value).context("pubkey must be 64 hex digits or the path of a key file")?;
                self.pubkey = Some(if Path::new(value).is_file() { abs(value)?.to_string_lossy().into_owned() } else { value.trim().to_string() });
            }
            "retail" => {
                if !Path::new(value).is_dir() {
                    bail!("retail: {value:?} is not a directory");
                }
                if !is_retail(Path::new(value)) {
                    log::warn!("retail: {value:?} has no bin/SupremeCommander.exe; is it the Forged Alliance install folder?");
                }
                self.retail = Some(abs(value)?);
            }
            "work" => self.work = Some(abs(value)?),
            "channel" => self.channel = Some(value.to_string()),
            "cache_mb" => self.cache_mb = Some(value.parse().context("cache_mb: whole number of MB (0 = unlimited)")?),
            "keep_trees" => self.keep_trees = Some(value.parse().context("keep_trees: whole number (0 = all)")?),
            "s3_endpoint" => self.s3_endpoint = Some(value.to_string()),
            "s3_region" => self.s3_region = Some(value.to_string()),
            _ => bail!("unknown key {key:?}; keys: {}", KEYS.join(", ")),
        }
        Ok(())
    }

    /// Remove a key (back to its default).
    pub fn unset(&mut self, key: &str) -> Result<()> {
        self.get(key)?;
        *self = {
            let mut c = self.clone();
            match key {
                "repo" => c.repo = None,
                "pubkey" => c.pubkey = None,
                "retail" => c.retail = None,
                "work" => c.work = None,
                "channel" => c.channel = None,
                "cache_mb" => c.cache_mb = None,
                "keep_trees" => c.keep_trees = None,
                "s3_endpoint" => c.s3_endpoint = None,
                _ => c.s3_region = None,
            }
            c
        };
        Ok(())
    }
}

/// URLs stay as they are; anything else is a directory and becomes absolute.
fn normalize_repo(v: &str) -> Result<String> {
    if v.starts_with("http://") || v.starts_with("https://") || v.starts_with("s3://") {
        return Ok(v.to_string());
    }
    Ok(std::path::absolute(v)?.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fdf-config-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn roundtrip_set_unset() {
        let d = tmp("rt");
        let f = d.join("sub/config.toml");
        let mut c = Config::default();
        c.set("retail", d.to_str().unwrap()).unwrap();
        c.set("cache_mb", "512").unwrap();
        c.set("repo", "https://cdn.example/faf").unwrap();
        c.set("channel", "develop").unwrap();
        c.save(&f).unwrap();
        let mut l = Config::load(Some(&f)).unwrap();
        assert_eq!(l, c);
        assert_eq!(l.get("cache_mb").unwrap().as_deref(), Some("512"));
        l.unset("cache_mb").unwrap();
        assert_eq!(l.get("cache_mb").unwrap(), None);
        assert_eq!(l.channel.as_deref(), Some("develop"));
    }

    #[test]
    fn missing_file_rules() {
        let d = tmp("missing");
        assert!(Config::load(Some(&d.join("nope.toml"))).is_err(), "an explicit file must exist");
    }

    #[test]
    fn strict_parsing_and_validation() {
        let d = tmp("strict");
        let f = d.join("c.toml");
        std::fs::write(&f, "retial = \"/x\"\n").unwrap();
        assert!(Config::load(Some(&f)).is_err(), "unknown key is an error");
        let mut c = Config::default();
        assert!(c.set("cache_mb", "lots").is_err());
        assert!(c.set("retail", "/definitely/not/here").is_err());
        assert!(c.set("pubkey", "abcd").is_err());
        assert!(c.set("nope", "1").is_err());
        assert!(c.unset("nope").is_err());
    }

    #[test]
    fn relative_paths_are_relative_to_the_file() {
        let d = tmp("rel");
        let f = d.join("c.toml");
        let abs = std::path::absolute(d.join("it's elsewhere")).unwrap(); // absolute on every platform ("/abs" is not on Windows)
        std::fs::write(&f, format!("work = \"w\"\nretail = {}\n", toml::Value::from(abs.to_str().unwrap()))).unwrap();
        let c = Config::load(Some(&f)).unwrap();
        assert_eq!(c.work, Some(d.join("w")));
        assert_eq!(c.retail, Some(abs));
    }
}

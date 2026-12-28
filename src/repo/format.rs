//! The repository's data format: what `publish` writes and `install` reads.
//!
//! ```text
//! keys.json                              root-signed list of release keys and their channels (repo::sign)
//! channels/<channel>/index.json          release-signed list of the channel's manifests (repo::sign)
//! channels/<channel>/manifests/<v>.json  Manifest (this file)
//! blobs/<sha256 hex>                     recipe payloads, named by their content hash (all channels)
//! gc-state.json                          publisher-side gc bookkeeping (publish::gc), never read by clients
//! ```
//!
//! A channel is a named line of versions (`stable`, `develop`, ...) with its own index. Versions never
//! change content; a channel moves forward by adding versions, and retention drops old ones.
//!
//! A manifest describes one FAF version as an *overlay* on top of the player's own retail install:
//! the entries the engine sees that retail does not already provide, each with the recipes that can
//! build it, and the retail archives the engine still mounts. Contents are nodes of a graph: a recipe
//! builds a node from source nodes (retail content or other nodes) plus an optional blob.
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

use crate::util::{is_content_hash, is_safe_rel_path, path_collision_key};

pub const MANIFEST_FORMAT: u32 = 1;

/// Path of the game executable in the tree a client builds.
pub const EXE_PATH: &str = "bin/forgedalliance.exe";

/// File the client writes next to the overlay entries; no entry may use this path.
pub const MOUNTS_FILE: &str = "mounts.json";

/// Channel used when none is given.
pub const DEFAULT_CHANNEL: &str = "stable";

/// Publisher-side gc bookkeeping at the repository root.
pub const GC_STATE: &str = "gc-state.json";

/// `[a-z][a-z0-9-]{0,31}`: safe as a path component and as an object key part, and never numeric (so a
/// channel directory cannot be confused with a version directory).
pub fn valid_channel(c: &str) -> bool {
    c.len() <= 32 && c.starts_with(|ch: char| ch.is_ascii_lowercase()) && c.chars().all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
}

pub fn check_channel(c: &str) -> Result<()> {
    if !valid_channel(c) {
        bail!("bad channel name {c:?} (lowercase letters, digits and '-', starting with a letter, at most 32)");
    }
    Ok(())
}

/// `channels/<c>`
pub fn channel_dir(c: &str) -> String {
    format!("channels/{c}")
}

/// `channels/<c>/index.json`
pub fn index_key(c: &str) -> String {
    format!("channels/{c}/index.json")
}

/// `channels/<c>/manifests/<v>.json`
pub fn manifest_key(c: &str, v: &str) -> String {
    format!("channels/{c}/manifests/{v}.json")
}

/// The retail archive with the base game's files of a language, for a path below `loc/<language>/`. Only
/// installs in that language have it, so a file made from it cannot be built everywhere.
pub fn language_archive(path: &str) -> Option<String> {
    let (language, _) = path.strip_prefix("loc/")?.split_once('/')?;
    Some(format!("loc_{language}.scd"))
}

/// Upper bound for one content (the largest real one is the ~13 MB exe); keeps a manifest from driving
/// absurd allocations in the client.
pub const MAX_CONTENT: u64 = 1 << 30;

/// How a recipe turns its sources and blob into the target content.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Codec {
    /// target = the single source (content the client holds under another path)
    Copy,
    /// target = zstd-decoded blob (FAF-authored content)
    Zstd,
    /// target = zstd-decoded blob with the concatenated sources as prefix
    ZstdPatch,
    /// target = bspatch(single source, blob)
    Bsdiff,
    /// a codec from a newer publisher; this client skips such recipes
    #[serde(other)]
    Unknown,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Recipe {
    pub codec: Codec,
    /// ordered content hashes the recipe needs (retail entries or other nodes)
    pub sources: Vec<String>,
    /// content hash of the payload in `blobs/` (None for `copy`)
    pub blob: Option<String>,
    pub blob_size: u64,
}

impl Recipe {
    /// Whether sources and blob fit the codec.
    pub fn well_formed(&self) -> bool {
        match self.codec {
            Codec::Copy => self.sources.len() == 1 && self.blob.is_none(),
            Codec::Zstd => self.sources.is_empty() && self.blob.is_some(),
            Codec::ZstdPatch => !self.sources.is_empty() && self.blob.is_some(),
            Codec::Bsdiff => self.sources.len() == 1 && self.blob.is_some(),
            Codec::Unknown => true, // skipped by the client
        }
    }
}

/// One content node: a file of the version (`entries`) or an intermediate content (`aux`).
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Node {
    pub path: String,
    pub hash: String,
    pub size: u64,
    pub recipes: Vec<Recipe>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Manifest {
    pub format: u32,
    pub version: u32,
    /// retail archives (`gamedata/<name>`) the engine mounts in this version, in mount order
    pub mounted_retail: Vec<String>,
    /// overlay files of this version (paths the engine sees with content retail does not provide)
    pub entries: Vec<Node>,
    /// intermediate nodes that recipe chains need but that are not part of this version (earlier exe builds)
    #[serde(default)]
    pub aux: Vec<Node>,
}

impl Manifest {
    /// Structural checks before a client acts on a manifest: hashes, paths that stay inside the tree,
    /// archive names that stay inside gamedata/, recipes whose shape fits their codec, sane sizes.
    pub fn validate(&self) -> Result<()> {
        if self.format != MANIFEST_FORMAT {
            bail!("manifest format {} is not supported by this client", self.format);
        }
        for a in &self.mounted_retail {
            if !is_safe_rel_path(a) || a.contains('/') {
                bail!("manifest: bad retail archive name {a:?}");
            }
        }
        // unique as a case-insensitive filesystem sees them: two entries must never land on one file, and
        // a file must not be where another entry needs a directory
        let mut paths: HashSet<String> = HashSet::new();
        let mut dirs: HashSet<String> = HashSet::new();
        for e in &self.entries {
            let key = path_collision_key(&e.path);
            if !is_safe_rel_path(&e.path) || key == MOUNTS_FILE {
                bail!("manifest: bad entry path {:?}", e.path);
            }
            if !paths.insert(key.clone()) {
                bail!("manifest: duplicate entry path {:?} (paths may differ only in case)", e.path);
            }
            dirs.extend(key.match_indices('/').map(|(i, _)| key[..i].to_string()));
        }
        if let Some(p) = paths.iter().find(|p| dirs.contains(*p)) {
            bail!("manifest: entry path {p:?} is also a directory of another entry");
        }
        for e in self.entries.iter().chain(&self.aux) {
            if !is_content_hash(&e.hash) {
                bail!("manifest: bad hash {:?} for {}", e.hash, e.path);
            }
            if e.size > MAX_CONTENT {
                bail!("manifest: {} is {} bytes, over the {} limit", e.path, e.size, MAX_CONTENT);
            }
            for r in &e.recipes {
                if let Some(s) = r.sources.iter().find(|s| !is_content_hash(s)) {
                    bail!("manifest: bad source hash {s:?} for {}", e.path);
                }
                if let Some(b) = r.blob.as_ref().filter(|b| !is_content_hash(b)) {
                    bail!("manifest: bad blob hash {b:?} for {}", e.path);
                }
                if !r.well_formed() {
                    bail!("manifest: malformed {:?} recipe for {}", r.codec, e.path);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::hex;

    fn h(n: u8) -> String {
        format!("sha256:{}", hex(&[n; 32]))
    }

    fn recipe(codec: Codec, sources: Vec<String>) -> Recipe {
        Recipe { codec, sources, blob: (codec != Codec::Copy).then(|| h(0xbb)), blob_size: 1 }
    }

    fn node(path: &str, hash: String, recipes: Vec<Recipe>) -> Node {
        Node { path: path.into(), hash, size: 1, recipes }
    }

    fn manifest(entries: Vec<Node>, mounted: Vec<&str>) -> Manifest {
        Manifest { format: MANIFEST_FORMAT, version: 1, mounted_retail: mounted.into_iter().map(String::from).collect(), entries, aux: vec![] }
    }

    #[test]
    fn channel_names() {
        for ok in ["stable", "develop", "beta-2", "a"] {
            assert!(valid_channel(ok), "{ok}");
        }
        for bad in ["", "3840", "Stable", "dev/x", "../x", "-x", ".del-x", &"a".repeat(33)] {
            assert!(!valid_channel(bad), "{bad}");
        }
        assert_eq!(manifest_key("develop", "7"), "channels/develop/manifests/7.json");
    }

    #[test]
    fn language_archives() {
        assert_eq!(language_archive("loc/de/strings_db.lua").as_deref(), Some("loc_de.scd"));
        for other in ["loc/readme.txt", "lua/loc/de/x.lua", "loc_de.scd"] {
            assert_eq!(language_archive(other), None, "{other}");
        }
    }

    #[test]
    fn codec_wire_names_are_stable() {
        let names: Vec<String> = [Codec::Copy, Codec::Zstd, Codec::ZstdPatch, Codec::Bsdiff].iter().map(|c| serde_json::to_string(c).unwrap()).collect();
        assert_eq!(names, ["\"copy\"", "\"zstd\"", "\"zstd-patch\"", "\"bsdiff\""]);
        assert_eq!(serde_json::from_str::<Codec>("\"xdelta\"").unwrap(), Codec::Unknown);
    }

    #[test]
    fn validate_rejects_hostile_manifests() {
        let ok = || node("lua/a.lua", h(1), vec![recipe(Codec::Zstd, vec![])]);
        assert!(manifest(vec![ok()], vec!["lua.scd"]).validate().is_ok());
        assert!(manifest(vec![node("../../.bashrc", h(1), vec![])], vec![]).validate().is_err());
        assert!(manifest(vec![node(MOUNTS_FILE, h(1), vec![])], vec![]).validate().is_err());
        assert!(manifest(vec![ok()], vec!["../../x.scd"]).validate().is_err());
        assert!(manifest(vec![ok(), ok()], vec![]).validate().is_err(), "duplicate path");
        let upper = node("LUA/A.lua", h(2), vec![recipe(Codec::Zstd, vec![])]);
        assert!(manifest(vec![ok(), upper], vec![]).validate().is_err(), "paths differing only in case");
        assert!(manifest(vec![node("Mounts.JSON", h(1), vec![])], vec![]).validate().is_err());
        let file_and_dir = node("lua", h(2), vec![recipe(Codec::Zstd, vec![])]);
        assert!(manifest(vec![ok(), file_and_dir], vec![]).validate().is_err(), "a file where a directory is needed");
        assert!(manifest(vec![node("lua/con.lua", h(1), vec![])], vec![]).validate().is_err(), "device name");
        assert!(manifest(vec![node("a", "sha256:../x".into(), vec![])], vec![]).validate().is_err());
        assert!(manifest(vec![node("a", h(1), vec![recipe(Codec::Copy, vec![])])], vec![]).validate().is_err(), "copy without source");
        assert!(manifest(vec![node("a", h(1), vec![recipe(Codec::Bsdiff, vec![h(2), h(3)])])], vec![]).validate().is_err());
        let mut big = ok();
        big.size = MAX_CONTENT + 1;
        assert!(manifest(vec![big], vec![]).validate().is_err());
        let mut m = manifest(vec![ok()], vec![]);
        m.format = 2;
        assert!(m.validate().is_err());
    }
}

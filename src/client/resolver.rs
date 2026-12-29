//! Client-side recipe graph. Contents are nodes; a recipe builds a node from source nodes plus a blob. A
//! source is free if the client holds it (retail install or content store), otherwise it has to be built
//! by its own recipe first. The resolver picks, per node, the recipe with the smallest total download
//! over all chains, builds intermediate contents in memory and verifies every result by its hash.
use anyhow::{anyhow, bail, Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

use super::store::Store;
use crate::codec::{bsdiff_apply, zstd_decode};
use crate::legacy::retail::{GameFiles, RetailIndex};
use crate::repo::format::{Codec, Node, Recipe, MAX_CONTENT};
use crate::repo::Repo;
use crate::util::{content_hash, hash_hex};

/// Counters for the install report.
#[derive(Default)]
pub struct Stats {
    pub copied: AtomicUsize,
    pub downloaded: AtomicUsize,
    pub download_bytes: AtomicU64,
    /// intermediate contents built on the way (not stored)
    pub hops: AtomicUsize,
}

/// Cheapest download per node; None = unreachable.
type Memo = HashMap<String, Option<u64>>;

pub struct Resolver<'a> {
    pub repo: &'a Repo,
    pub retail: &'a RetailIndex,
    pub retail_root: &'a Path,
    pub store: &'a Store,
    /// all nodes of the manifest (entries and aux) by hash
    pub nodes: HashMap<&'a str, &'a Node>,
    pub stats: &'a Stats,
}

impl Resolver<'_> {
    fn have(&self, h: &str) -> bool {
        self.retail.has(h) || self.store.exists(h)
    }

    /// Download size of the cheapest way to get `h` (0 if held); None if no chain reaches held content.
    /// The bool is true if the result was cut short by a cycle back to a node on the current path; such
    /// a result depends on the path and must not be memoised (it may be wrong for other callers).
    pub fn cost(&self, h: &str, memo: &mut Memo, visiting: &mut HashSet<String>) -> (Option<u64>, bool) {
        if self.have(h) {
            return (Some(0), false);
        }
        if let Some(c) = memo.get(h) {
            return (*c, false);
        }
        if !visiting.insert(h.to_string()) {
            return (None, true);
        }
        let (mut best, mut cut): (Option<u64>, bool) = (None, false);
        for r in self.nodes.get(h).map(|n| n.recipes.as_slice()).unwrap_or(&[]) {
            let (c, k) = self.recipe_cost(r, memo, visiting);
            cut |= k;
            if let Some(c) = c {
                best = Some(best.map_or(c, |b| b.min(c)));
            }
        }
        visiting.remove(h);
        if !cut {
            memo.insert(h.to_string(), best);
        }
        (best, cut)
    }

    fn recipe_cost(&self, r: &Recipe, memo: &mut Memo, visiting: &mut HashSet<String>) -> (Option<u64>, bool) {
        if r.codec == Codec::Unknown {
            return (None, false);
        }
        let (mut c, mut cut) = (r.blob_size, false);
        for s in &r.sources {
            let (x, k) = self.cost(s, memo, visiting);
            cut |= k;
            match x {
                Some(x) => c = c.saturating_add(x),
                None => return (None, cut),
            }
        }
        (Some(c), cut)
    }

    /// Whether a usable recipe on the way to `h` needs content that neither the manifest nor the player
    /// has, so that it can only come from the original game. If not, repairing the game does not help.
    fn lacks_game_file<'b>(&'b self, h: &'b str, seen: &mut HashSet<&'b str>) -> bool {
        if self.have(h) || !seen.insert(h) {
            return false;
        }
        let Some(node) = self.nodes.get(h) else { return true };
        node.recipes.iter().filter(|r| r.codec != Codec::Unknown).flat_map(|r| &r.sources).any(|s| self.lacks_game_file(s, seen))
    }

    /// Build the content of `h` (verified). `path` is for messages.
    pub fn produce(&self, h: &str, path: &str) -> Result<Vec<u8>> {
        self.produce_inner(h, path, &mut HashMap::new(), true)
    }

    fn produce_inner(&self, h: &str, path: &str, memo: &mut Memo, top: bool) -> Result<Vec<u8>> {
        if let Some(b) = self.store.get(h)? {
            return Ok(b);
        }
        if self.retail.has(h) {
            if top {
                self.stats.copied.fetch_add(1, Relaxed); // an entry the install holds at another path
            }
            return self.retail.read(self.retail_root, h); // hash-checked
        }
        let node = self.nodes.get(h).ok_or_else(|| GameFiles(format!("{path}: no usable recipe (content {h} unknown; verify your game files)")))?;
        let r = node
            .recipes
            .iter()
            .filter_map(|r| self.recipe_cost(r, memo, &mut HashSet::from([h.to_string()])).0.map(|c| (c, r)))
            .min_by_key(|x| x.0)
            .map(|x| x.1)
            .ok_or_else(|| match self.lacks_game_file(h, &mut HashSet::new()) {
                true => GameFiles(format!("{path}: no usable recipe (missing source content; verify your game files)")).into(),
                false => anyhow!("{path}: no usable recipe (the repository has none that this version of the program can use)"),
            })?;
        let mut srcs: Vec<Vec<u8>> = vec![];
        for sh in &r.sources {
            srcs.push(self.produce_inner(sh, path, memo, false)?);
        }
        let out = self.apply(r, node, srcs, path)?;
        if out.len() as u64 != node.size || content_hash(&out) != h {
            bail!("{path}: result hash mismatch (codec {:?})", r.codec);
        }
        if !top {
            self.stats.hops.fetch_add(1, Relaxed);
        }
        Ok(out)
    }

    /// Run one recipe on its (already built) sources.
    fn apply(&self, r: &Recipe, node: &Node, mut srcs: Vec<Vec<u8>>, path: &str) -> Result<Vec<u8>> {
        if node.size > MAX_CONTENT {
            bail!("{path}: content size {} over the limit", node.size);
        }
        if r.codec == Codec::Copy {
            return Ok(srcs.swap_remove(0)); // Manifest::validate guarantees exactly one source
        }
        let bh = r.blob.as_ref().ok_or_else(|| anyhow!("recipe without blob"))?;
        // at most the size the signed manifest promises: a hostile mirror cannot make us read more
        let blob = self.repo.get(&format!("blobs/{}", hash_hex(bh)), r.blob_size).with_context(|| format!("blob {bh}"))?;
        if &content_hash(&blob) != bh {
            bail!("{path}: blob {bh} corrupt");
        }
        self.stats.downloaded.fetch_add(1, Relaxed);
        self.stats.download_bytes.fetch_add(blob.len() as u64, Relaxed);
        let size = node.size as usize;
        match r.codec {
            Codec::Zstd => zstd_decode(&blob, None, size),
            Codec::ZstdPatch => zstd_decode(&blob, Some(&srcs.concat()), size),
            Codec::Bsdiff => bsdiff_apply(&srcs[0], &blob, size),
            Codec::Copy | Codec::Unknown => unreachable!("handled above / never chosen"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::events::ErrorKind;
    use crate::legacy::retail::Entry;
    use crate::util::hex;
    use std::path::PathBuf;

    fn h(n: u8) -> String {
        format!("sha256:{}", hex(&[n; 32]))
    }

    fn node(path: &str, hash: &str, recipes: Vec<(Vec<String>, u64)>) -> Node {
        Node { path: path.into(), hash: hash.into(), size: 1, recipes: recipes.into_iter().map(|(sources, blob_size)| Recipe { codec: Codec::ZstdPatch, sources, blob: Some(h(0xbb)), blob_size }).collect() }
    }

    #[test]
    fn only_missing_game_files_are_reported_as_such() {
        let (retail, x, y, z) = (h(0x20), h(0x21), h(0x22), h(0x23));
        let nx = node("x", &x, vec![(vec![retail], 1)]);
        let mut ny = node("y", &y, vec![(vec![x.clone()], 1)]);
        let nz = node("z", &z, vec![]);
        let index = RetailIndex::new(vec![]);
        let w = std::env::temp_dir().join(format!("faf-deltaforge-kinds-{}", std::process::id()));
        let (store, repo, stats) = (Store::open(&w).unwrap(), Repo::Local(w.clone()), Stats::default());
        let kind = |ny: &Node, h: &str| {
            let r = Resolver { repo: &repo, retail: &index, retail_root: &w, store: &store, nodes: [&nx, ny, &nz].map(|n| (n.hash.as_str(), n)).into(), stats: &stats };
            ErrorKind::of(&r.produce(h, "p").unwrap_err())
        };
        assert_eq!(kind(&ny, &x), ErrorKind::GameFiles);
        assert_eq!(kind(&ny, &y), ErrorKind::GameFiles, "through a chain");
        assert_eq!(kind(&ny, &z), ErrorKind::Other, "no recipe at all");
        ny.recipes[0].codec = Codec::Unknown;
        assert_eq!(kind(&ny, &y), ErrorKind::Other, "only a codec from the future");
        std::fs::remove_dir_all(&w).unwrap();
    }

    /// X can be built from Y (cheap) or from retail R; Y only from X. Evaluating X first used to memoise
    /// Y as unreachable (cut by the cycle back to X), so Y later looked unbuildable.
    #[test]
    fn cycle_cuts_are_not_memoised() {
        let (r, x, y) = (h(0x10), h(0x11), h(0x12));
        let retail = RetailIndex::new(vec![Entry { file: "r.bin".into(), entry: None, size: 1, crc32: None, hash: r.clone() }]);
        let nx = node("x", &x, vec![(vec![y.clone()], 1), (vec![r.clone()], 100)]);
        let ny = node("y", &y, vec![(vec![x.clone()], 1)]);
        let w = std::env::temp_dir().join(format!("faf-deltaforge-resolver-{}", std::process::id()));
        let store = Store::open(&w).unwrap();
        let repo = Repo::Local(PathBuf::from("/nonexistent"));
        let stats = Stats::default();
        let res = Resolver { repo: &repo, retail: &retail, retail_root: Path::new("/nonexistent"), store: &store, nodes: [(x.as_str(), &nx), (y.as_str(), &ny)].into(), stats: &stats };
        let mut memo = HashMap::new();
        assert_eq!(res.cost(&x, &mut memo, &mut HashSet::new()).0, Some(100));
        assert_eq!(res.cost(&y, &mut memo, &mut HashSet::new()).0, Some(101));
        std::fs::remove_dir_all(&w).unwrap();
    }
}

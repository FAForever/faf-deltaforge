//! The inputs: the legacy FAF history (version tables + zips + exe builds) and the retail installs.
//!
//! - [`history`]: rows of `updates_faf_files.csv`, the parts (zip central directories), and every entry
//!   classified against the retail baseline (identical / copy / modified / new).
//! - [`retail`]: inventories of retail installs (`scan-retail`) and the per-edition [`retail::RetailIndex`].
//! - [`mount`]: version resolution and the engine's mount rule (what a version looks like in game).
//! - [`derived`]: extra retail sources per derived content (`derived_sources.csv`).
//! - [`release`]: versions from a source tree (a checkout of the fa repo) instead of the legacy files.
use anyhow::Result;
use std::path::PathBuf;

pub mod derived;
pub mod history;
pub mod mount;
pub mod release;
pub mod retail;

/// Where the inputs live. The CLI fills this from shared arguments; tests point it at a fixture.
#[derive(Clone, Debug)]
pub struct Inputs {
    /// directory with the legacy FAF files (zips, exe builds, init files)
    pub legacy_dir: PathBuf,
    /// `updates_faf_files.csv`: row,fileId,version,name,md5,obsolete
    pub files_csv: PathBuf,
    /// `updates_faf.csv`: ?,fileId,logical name,path
    pub logical_csv: PathBuf,
    /// retail inventories (JSONL from `scan-retail`), one per edition
    pub baselines: Vec<PathBuf>,
    /// retail install roots, same order as `baselines`
    pub roots: Vec<PathBuf>,
    /// `derived_sources.csv` from `compliance` (optional file)
    pub derived_csv: PathBuf,
    /// versions built from source trees; they replace the legacy files of their version
    pub releases: Vec<release::Release>,
}

impl Inputs {
    /// Parse the history and classify it against the baselines.
    pub fn model(&self, check_md5: bool) -> Result<history::Model> {
        history::build(&self.legacy_dir, &self.files_csv, &self.logical_csv, &self.baselines, &self.releases, check_md5)
    }

    /// One root per baseline (commands that read retail content need both lists aligned).
    pub fn check_roots(&self) -> Result<()> {
        if self.roots.len() != self.baselines.len() {
            anyhow::bail!("{} retail roots for {} baselines; give one root per baseline, same order", self.roots.len(), self.baselines.len());
        }
        Ok(())
    }
}

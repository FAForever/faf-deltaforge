//! Compliance gate: we must not distribute retail content. For every candidate recipe the gate measures
//! the retail bytes in the target that the recipe's own sources do not contain (they would have to be
//! carried by the blob as literals) and drops recipes over budget. Measured with the sampled windows of
//! [`crate::leak`], so it is a lower bound (runs of about 200 B or more).
//!
//! Before a recipe is judged, [`Gate::repair_dictionary`] adds the edition's retail files that contain
//! the uncovered windows to its sources, so derived files patch against everything they came from.
use anyhow::Result;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::leak::{self, check_mdiv, covered, uncovered_bytes, window_set};
use crate::legacy::retail::RetailIndex;
use crate::legacy::Inputs;
use crate::repo::format::Codec;
use crate::util::mb;

/// Up to this many retail bytes the percentage limit does not apply: in a small file a few hundred bytes
/// are already a large share.
const PERCENT_FLOOR: u64 = 4096;

#[derive(Clone, Debug)]
pub struct GateConfig {
    pub enabled: bool,
    /// window sampling divisor (power of two)
    pub mdiv: u64,
    /// budget per overlay recipe (bytes)
    pub max_leak: u64,
    /// budget per overlay recipe in percent of the file, above [`PERCENT_FLOOR`]; `max_leak` still applies
    pub max_leak_percent: u64,
    /// budget per exe recipe (bytes); bsdiff anchors need literals, see DESIGN-NEXT.md 3.12
    pub max_leak_exe: u64,
    /// publish even if dropped recipes leave an edition without a usable recipe
    pub allow_violations: bool,
    /// CSV with one line per recipe that carries retail bytes
    pub report: PathBuf,
}

impl Default for GateConfig {
    fn default() -> Self {
        GateConfig { enabled: true, mdiv: 32, max_leak: 65536, max_leak_percent: 5, max_leak_exe: 1 << 20, allow_violations: false, report: PathBuf::from("out/leak_gate.csv") }
    }
}

impl GateConfig {
    /// Retail bytes a recipe for this target may carry. The absolute limit alone cannot tell a large
    /// texture with some retail data from a strings file that is mostly retail.
    fn budget(&self, t: &Target) -> u64 {
        if t.exe {
            return self.max_leak_exe;
        }
        self.max_leak.min(PERCENT_FLOOR.max(t.size * self.max_leak_percent / 100))
    }
}

/// One judged recipe that carries retail bytes.
pub struct LeakRecord {
    pub path: String,
    pub hash: String,
    pub codec: Codec,
    pub size: u64,
    pub leak: u64,
    pub budget: u64,
    pub exe: bool,
}

/// What the gate judges: the target (path, hash, size, exe or overlay) and its retail hits.
pub struct Target<'a> {
    pub path: &'a str,
    pub hash: &'a str,
    pub size: u64,
    pub exe: bool,
    pub hits: &'a [(u64, u64)],
}

pub struct Gate {
    cfg: GateConfig,
    index: leak::Index,
    mask: u64,
    log: Mutex<Vec<LeakRecord>>,
}

impl Gate {
    /// None if the gate is disabled.
    pub fn new(inp: &Inputs, cfg: &GateConfig) -> Result<Option<Gate>> {
        if !cfg.enabled {
            return Ok(None);
        }
        check_mdiv(cfg.mdiv)?;
        log::info!("building retail window index for the compliance gate (1/{}) ...", cfg.mdiv);
        let index = leak::build_index(&inp.baselines, &inp.roots, cfg.mdiv)?;
        Ok(Some(Gate { cfg: cfg.clone(), index, mask: cfg.mdiv - 1, log: Mutex::new(vec![]) }))
    }

    /// Retail windows found in a target (computed once per target).
    pub fn hits(&self, content: &[u8]) -> Result<Vec<(u64, u64)>> {
        leak::hits(&self.index, content, self.mask)
    }

    /// Judge one recipe whose decoder has `dict` available: records its leak and returns whether it may be
    /// published.
    pub fn admit(&self, t: &Target, codec: Codec, dict: &[u8]) -> Result<bool> {
        if t.hits.is_empty() {
            return Ok(true);
        }
        let leak = uncovered_bytes(t.hits, &window_set(dict, self.mask)?);
        if leak == 0 {
            return Ok(true);
        }
        let budget = self.cfg.budget(t);
        self.log.lock().unwrap().push(LeakRecord { path: t.path.into(), hash: t.hash.into(), codec, size: t.size, leak, budget, exe: t.exe });
        Ok(leak <= budget)
    }

    /// While a dictionary for edition `e` would leave more than the overlay budget uncovered, add the
    /// retail files of that edition that contain the most uncovered windows (2 per round, 8 rounds).
    pub fn repair_dictionary(&self, t: &Target, e: usize, retail: &[RetailIndex], root: &Path, sources: &mut Vec<String>) -> Result<()> {
        let hits = t.hits;
        if hits.is_empty() {
            return Ok(());
        }
        let budget = self.cfg.budget(t);
        let r = &retail[e];
        for _round in 0..8 {
            let mut dict = vec![];
            for h in sources.iter() {
                dict.extend(r.read(root, h)?);
            }
            let have = window_set(&dict, self.mask)?;
            let unmatched: Vec<u64> = hits.iter().filter(|(_, m)| !have.contains(m)).map(|h| h.1).collect();
            let pos: Vec<u64> = hits.iter().filter(|(_, m)| !have.contains(m)).map(|h| h.0).collect();
            if covered(&pos) <= budget {
                return Ok(());
            }
            let mut tally: HashMap<&String, usize> = HashMap::new();
            for m in unmatched {
                let Some((ed, f, en)) = self.index.source(m, e) else { continue };
                if let Some(h) = retail[*ed].by_loc.get(&(f.clone(), en.clone().unwrap_or_default())) {
                    if r.has(h) && !sources.contains(h) {
                        *tally.entry(h).or_default() += 1;
                    }
                }
            }
            let mut t: Vec<(&String, usize)> = tally.into_iter().collect();
            t.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
            if t.is_empty() {
                return Ok(());
            }
            let add: Vec<String> = t.into_iter().take(2).map(|x| x.0.clone()).collect();
            sources.extend(add);
        }
        Ok(())
    }

    /// Write the report and print a summary. Returns the number of recipes dropped.
    pub fn finish(self) -> Result<usize> {
        let log = self.log.into_inner().unwrap();
        if let Some(d) = self.cfg.report.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(d)?;
        }
        let mut w = std::io::BufWriter::new(std::fs::File::create(&self.cfg.report)?);
        writeln!(w, "path,hash,codec,size,leak_bytes,budget,over_budget")?;
        for l in &log {
            writeln!(w, "{},{},{},{},{},{},{}", l.path, l.hash, serde_json::to_string(&l.codec)?.trim_matches('"'), l.size, l.leak, l.budget, l.leak > l.budget)?;
        }
        drop(w);
        let stat = |exe: bool| {
            let v: Vec<&LeakRecord> = log.iter().filter(|l| l.exe == exe).collect();
            let max = v.iter().map(|l| l.leak).max().unwrap_or(0);
            let total: u64 = v.iter().map(|l| l.leak).sum();
            format!("{} recipes with leak > 0, {} >= 1 KB, {} >= 64 KB, max {max} B, total {:.2} MB", v.len(), v.iter().filter(|l| l.leak >= 1024).count(), v.iter().filter(|l| l.leak >= 65536).count(), mb(total))
        };
        let dropped = log.iter().filter(|l| l.leak > l.budget).count();
        log::info!("compliance gate (1/{} sampling, lower bound): overlay budget {} B and {} % of the file (from {PERCENT_FLOOR} B), exe budget {} B", self.cfg.mdiv, self.cfg.max_leak, self.cfg.max_leak_percent, self.cfg.max_leak_exe);
        log::info!("  overlay: {}", stat(false));
        log::info!("  exe:     {}", stat(true));
        log::info!("  recipes over budget (dropped): {dropped}, report {}", self.cfg.report.display());
        Ok(dropped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_budget_is_the_smaller_of_both_limits() {
        let cfg = GateConfig { max_leak: 131072, ..GateConfig::default() };
        let budget = |size, exe| cfg.budget(&Target { path: "", hash: "", size, exe, hits: &[] });
        assert_eq!(budget(5_592_532, false), 131072, "large texture: absolute limit");
        assert_eq!(budget(600_000, false), 30_000, "strings file: 5 %");
        assert_eq!(budget(2_432, false), PERCENT_FLOOR, "small icon: no percentage limit");
        assert_eq!(budget(600_000, true), cfg.max_leak_exe);
    }
}

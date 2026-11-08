//! Measurement commands (phases 1-3 of DESIGN-NEXT.md). They read the real inputs, print a report and
//! write CSVs to `out/`. None of them is needed to publish or install; they are how the design numbers
//! were produced. Most use [`manifest::resolve`], a measurement model of what each version contains.
pub mod compliance;
pub mod editiondiff;
pub mod exe;
pub mod exeleak;
pub mod faf_scan;
pub mod finalcheck;
pub mod hiding;
pub mod keyframes;
pub mod manifest;
pub mod mountcheck;
pub mod simulate;

/// Which versions the download reports of `simulate` and `keyframes` show. The CLI defaults are the
/// real FAF history's (3626..3840); tests pass the synthetic game's versions.
#[derive(Clone, Debug)]
pub struct ReportVersions {
    /// rows "fresh install of V" (the newest version is always added)
    pub targets: Vec<u32>,
    /// mean download over the last N versions
    pub last: usize,
    /// first version of the "all versions" means and the age curve (keyframes)
    pub since: u32,
}

/// Mean of `cost(b - back, b)` over `range`, skipping versions with fewer than `back` predecessors.
/// NaN if nothing is left (too few versions).
pub(crate) fn mean_cost(range: std::ops::Range<usize>, back: usize, cost: impl Fn(usize, usize) -> usize) -> f64 {
    let v: Vec<usize> = range.filter(|b| *b >= back).map(|b| cost(b - back, b)).collect();
    if v.is_empty() {
        f64::NAN
    } else {
        v.iter().sum::<usize>() as f64 / v.len() as f64
    }
}

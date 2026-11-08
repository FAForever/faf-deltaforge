//! The measurement commands on the synthetic game: they must run through (no panics, no wiring errors)
//! and write their reports. Their numbers are only meaningful on the real inputs.
mod common;

use common::World;
use faf_deltaforge::analysis;

#[test]
fn analyses_run_on_the_synthetic_game() {
    let w = World::new("analysis");
    let out = w.root.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let i = &w.inputs;
    analysis::faf_scan::run(i, &out, false).unwrap();
    analysis::mountcheck::run(i, &out).unwrap();
    analysis::hiding::run(i, &out).unwrap();
    analysis::compliance::run(i, &out, 8, 256, 2).unwrap();
    analysis::finalcheck::run(i, &out, 8).unwrap();
    analysis::manifest::run(i, &w.root.join("scratch"), &out, 3).unwrap();
    analysis::editiondiff::run(i, 3).unwrap();
    let rv = analysis::ReportVersions { targets: vec![100, 101], last: 2, since: 100 };
    analysis::simulate::run(i, &out, 3, &rv).unwrap();
    analysis::keyframes::run(i, &out, 3, &rv).unwrap();
    analysis::exe::run(i, &out, 3, 8).unwrap();
    analysis::exeleak::run(i, &out, 8).unwrap();
    analysis::faf_scan::run(i, &out, true).unwrap(); // with the md5 pass
    for f in ["faf_versions.csv", "mountcheck.csv", "hiding.csv", "compliance.csv", "derived_sources.csv", "final_leak.csv", "manifest_sizes.csv", "patch_sizes.csv", "age_curve.csv", "exe_sizes.csv"] {
        assert!(out.join(f).exists(), "{f} missing");
    }
    // compliance found the derived new-path texture and names its retail source
    let derived = std::fs::read_to_string(out.join("derived_sources.csv")).unwrap();
    assert!(derived.lines().any(|l| l.starts_with("units/new.dds,") && l.contains("units/t1.dds")), "{derived}");
}

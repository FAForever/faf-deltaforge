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
    let header = |out: &std::path::Path| std::fs::read_to_string(out.join("compliance.csv")).unwrap().lines().next().unwrap().to_string();
    assert_eq!(header(&out), "path,class,size,first_version,steam_windows,steam_bytes,gog_windows,gog_bytes");
}

/// `compliance` prepares a publish, which works with any number of editions.
#[test]
fn compliance_runs_with_one_edition() {
    let w = World::new("one-edition");
    let mut i = w.inputs.clone();
    i.baselines.truncate(1);
    i.roots.truncate(1);
    analysis::compliance::run(&i, &w.root, 8, 256, 2).unwrap();
    let csv = std::fs::read_to_string(w.root.join("compliance.csv")).unwrap();
    assert!(csv.starts_with("path,class,size,first_version,edition0_windows,edition0_bytes\n"), "{csv}");
    assert!(csv.lines().all(|l| l.split(',').count() == 6), "{csv}");
    let derived = std::fs::read_to_string(w.root.join("derived_sources.csv")).unwrap();
    assert!(derived.lines().any(|l| l.starts_with("units/new.dds,")), "{derived}");
}

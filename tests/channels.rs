//! Channels (stable / develop) in one repository, channel-scoped release keys, retention, and the
//! server-side gc (grace period, fail-closed mark, completeness check).
mod common;

use anyhow::Result;
use common::World;
use faf_deltaforge::client::{self, InstallOptions, InstallReport};
use faf_deltaforge::publish::gc::{gc, GcConfig, GcReport};
use faf_deltaforge::publish::{self, PublishConfig};
use faf_deltaforge::repo::{sign, Repo};
use faf_deltaforge::util::hash_hex;
use faf_deltaforge::verify::verify;
use std::path::Path;

fn cfg(w: &World, channel: &str, versions: &[u32], keep: usize, key: &str) -> PublishConfig {
    let mut c = w.publish_config(versions);
    c.channel = channel.into();
    c.keep = keep;
    c.sign.key = Some(w.keys.join(format!("{key}.key")));
    c
}

fn install(w: &World, repo: &Repo, work: &Path, channel: &str, version: Option<u32>, keep_trees: usize) -> Result<InstallReport> {
    let key = w.root_key();
    client::install(repo, &InstallOptions { retail_root: &w.steam, work, channel, version, cache_limit: 0, rescan: false, keep_trees, root_key: Some(&key) })
}

fn err_text<T: std::fmt::Debug>(r: Result<T>) -> String {
    format!("{:#}", r.expect_err("expected an error"))
}

/// Release key for every channel, CI key for develop only.
fn delegate_ci(w: &World) {
    sign::keygen(&w.keys.join("ci")).unwrap();
    let specs = [w.keys.join("release.pub").display().to_string(), format!("{}=develop", w.keys.join("ci.pub").display())];
    sign::delegate(&w.keys.join("root.key"), &specs, "faf", 365, &w.repo.join("keys.json")).unwrap();
}

fn run_gc(repo: &Repo, delete: bool, grace_secs: u64) -> GcReport {
    gc(repo, &GcConfig { delete, grace_secs }).unwrap()
}

#[test]
fn channels_share_blobs_and_keys_are_scoped() {
    let w = World::new("channels");
    delegate_ci(&w);
    let local = Repo::Local(w.repo.clone());
    let stable = publish::publish(&w.inputs, &w.repo, &cfg(&w, "stable", &[100, 101], 0, "release")).unwrap();
    let develop = publish::publish(&w.inputs, &w.repo, &cfg(&w, "develop", &[101, 102], 0, "ci")).unwrap();
    // the same content in both channels is one blob, stored once
    let manifest = |c: &str, v: u32| -> faf_deltaforge::repo::format::Manifest { serde_json::from_slice(&std::fs::read(w.repo.join(format!("channels/{c}/manifests/{v}.json"))).unwrap()).unwrap() };
    let blob_of = |m: &faf_deltaforge::repo::format::Manifest, p: &str| m.entries.iter().find(|e| e.path == p).unwrap().recipes.iter().find_map(|r| r.blob.clone()).unwrap();
    assert_eq!(blob_of(&manifest("stable", 101), "lua/new.lua"), blob_of(&manifest("develop", 101), "lua/new.lua"));
    assert!(develop.new_blob_bytes < stable.new_blob_bytes, "{} vs {}", develop.new_blob_bytes, stable.new_blob_bytes);

    // the CI key may sign develop only: publish refuses, and a hand-signed stable index is rejected
    let e = err_text(publish::publish(&w.inputs, &w.repo, &cfg(&w, "stable", &[102], 0, "ci")));
    assert!(e.contains("not delegated for channel 'stable'"), "{e}");
    let stable_index = std::fs::read(w.repo.join("channels/stable/index.json")).unwrap();
    let ci = sign::load_signing_key(&w.keys.join("ci.key")).unwrap();
    sign::make_index(&w.repo, "stable", &ci, "faf", 30, sign::manifest_entries(&w.repo, "stable").unwrap()).unwrap();
    let e = err_text(install(&w, &local, &w.work("forged"), "stable", Some(101), 0));
    assert!(e.contains("not delegated for channel 'stable'"), "{e}");
    // an index cannot be replayed into another channel (the channel is signed)
    let develop_index = std::fs::read(w.repo.join("channels/develop/index.json")).unwrap();
    std::fs::write(w.repo.join("channels/develop/index.json"), &stable_index).unwrap();
    let e = err_text(install(&w, &local, &w.work("replayed"), "develop", None, 0));
    assert!(e.contains("is the index of channel 'stable'"), "{e}");
    std::fs::write(w.repo.join("channels/stable/index.json"), &stable_index).unwrap();
    std::fs::write(w.repo.join("channels/develop/index.json"), &develop_index).unwrap();

    // one work dir follows both channels: shared store, separate trees, newest by default
    let work = w.work("both");
    install(&w, &local, &work, "stable", Some(100), 1).unwrap();
    install(&w, &local, &work, "stable", Some(101), 1).unwrap();
    let dev = install(&w, &local, &work, "develop", None, 1).unwrap();
    assert_eq!(dev.version, 102);
    let fresh = install(&w, &local, &w.work("dev-fresh"), "develop", Some(102), 1).unwrap();
    assert!(dev.download_bytes < fresh.download_bytes / 2, "switching channels downloads only what differs: {} vs fresh {}", dev.download_bytes, fresh.download_bytes);
    let r = install(&w, &local, &work, "develop", Some(101), 1).unwrap();
    assert_eq!(r.trees_pruned, ["develop/102"], "the count limit is per channel: stable/101 stays");
    for (c, v) in [("stable", 101), ("develop", 101)] {
        assert!(work.join(format!("trees/{c}/{v}/mounts.json")).exists());
        assert!(verify(&w.inputs, &w.steam, &work, c, v).unwrap().ok());
    }
    assert!(!work.join("trees/stable/100").exists());
    let trust: serde_json::Value = serde_json::from_slice(&std::fs::read(work.join("trust.json")).unwrap()).unwrap();
    assert!(trust["repos"]["faf/stable"].is_u64() && trust["repos"]["faf/develop"].is_u64(), "{trust}");
}

#[test]
fn retention_and_gc() {
    let w = World::new("retention");
    let local = Repo::Local(w.repo.clone());
    publish::publish(&w.inputs, &w.repo, &cfg(&w, "stable", &[100], 0, "release")).unwrap();
    publish::publish(&w.inputs, &w.repo, &cfg(&w, "develop", &[100, 101], 2, "release")).unwrap();
    let work = w.work("follower");
    install(&w, &local, &work, "develop", Some(100), 0).unwrap();

    // a third build with keep 2 drops 100 from the channel (not from stable)
    let e = err_text(publish::publish(&w.inputs, &w.repo, &cfg(&w, "develop", &[100, 101, 102], 2, "release")));
    assert!(e.contains("would drop version 100 of this run"), "{e}");
    let r = publish::publish(&w.inputs, &w.repo, &cfg(&w, "develop", &[101, 102], 2, "release")).unwrap();
    assert_eq!((r.retired.clone(), r.listed), (vec![100], 2));
    assert!(!w.repo.join("channels/develop/manifests/100.json").exists());
    let e = err_text(install(&w, &local, &w.work("late"), "develop", Some(100), 0));
    assert!(e.contains("dropped by retention"), "{e}");
    assert!(work.join("trees/develop/100/mounts.json").exists(), "an installed tree stays usable");

    // a foreign object and a stray blob
    std::fs::write(w.repo.join("README.txt"), b"not ours").unwrap();
    let stray = faf_deltaforge::util::content_hash(b"stray");
    std::fs::write(w.repo.join("blobs").join(hash_hex(&stray)), b"stray").unwrap();

    // dry run: reports, writes nothing
    let dry = run_gc(&local, false, 0);
    assert!(dry.complete(), "{dry:?}");
    assert!(dry.unreferenced >= 2 && dry.deleted == 0, "{dry:?}");
    assert_eq!(dry.foreign, ["README.txt"]);
    assert!(!w.repo.join("gc-state.json").exists());

    // within the grace period: recorded, nothing deleted
    let first = run_gc(&local, true, 3600);
    assert_eq!((first.deleted, first.waiting), (0, dry.unreferenced));
    let state: serde_json::Value = serde_json::from_slice(&std::fs::read(w.repo.join("gc-state.json")).unwrap()).unwrap();
    let since = &state["unreferenced_since"];
    assert!(since[format!("blobs/{}", hash_hex(&stray))].is_u64() && since["channels/develop/manifests/100.json"].is_null(), "{state}");

    // past the grace period: the stray blob goes, the rest of the timestamps are kept
    let mut st = state.clone();
    st["unreferenced_since"][format!("blobs/{}", hash_hex(&stray))] = serde_json::json!(0);
    std::fs::write(w.repo.join("gc-state.json"), serde_json::to_vec(&st).unwrap()).unwrap();
    let second = run_gc(&local, true, 3600);
    assert_eq!((second.deleted, second.waiting), (1, dry.unreferenced - 1));
    assert!(!w.repo.join("blobs").join(hash_hex(&stray)).exists());

    // grace 0: everything unreferenced goes; the foreign file stays; the repository is still complete
    let third = run_gc(&local, true, 0);
    assert_eq!(third.deleted, dry.unreferenced - 1);
    assert!(third.deleted_bytes > 0);
    let after = run_gc(&local, false, 0);
    assert!(after.complete() && after.unreferenced == 0, "{after:?}");
    assert!(w.repo.join("README.txt").exists());

    // every retained version of both channels still installs from scratch, and the follower updates
    for (c, v) in [("stable", 100), ("develop", 101), ("develop", 102)] {
        let wk = w.work(&format!("fresh-{c}-{v}"));
        install(&w, &local, &wk, c, Some(v), 0).unwrap();
        assert!(verify(&w.inputs, &w.steam, &wk, c, v).unwrap().ok(), "{c} {v}");
    }
    install(&w, &local, &work, "develop", None, 0).unwrap();
    assert!(verify(&w.inputs, &w.steam, &work, "develop", 102).unwrap().ok());
}

#[test]
fn gc_fails_closed() {
    let w = World::new("gc-closed");
    let local = Repo::Local(w.repo.clone());
    publish::publish(&w.inputs, &w.repo, &cfg(&w, "stable", &[100, 101], 0, "release")).unwrap();
    let stray = faf_deltaforge::util::content_hash(b"stray");
    let stray_path = w.repo.join("blobs").join(hash_hex(&stray));
    std::fs::write(&stray_path, b"stray").unwrap();

    // a referenced blob is missing: reported; --delete refuses and deletes nothing
    let idx = sign::read_index(&w.repo, "stable").unwrap();
    let m: faf_deltaforge::repo::format::Manifest = serde_json::from_slice(&std::fs::read(w.repo.join("channels/stable/manifests/101.json")).unwrap()).unwrap();
    let blob = m.entries.iter().flat_map(|e| &e.recipes).find_map(|r| r.blob.clone()).unwrap();
    let bp = w.repo.join("blobs").join(hash_hex(&blob));
    let good = std::fs::read(&bp).unwrap();
    std::fs::remove_file(&bp).unwrap();
    let r = run_gc(&local, false, 0);
    assert_eq!(r.missing, [format!("blobs/{}", hash_hex(&blob))]);
    assert!(err_text(gc(&local, &GcConfig { delete: true, grace_secs: 0 })).contains("repository incomplete"));
    assert!(stray_path.exists());
    std::fs::write(&bp, &good[..good.len() - 1]).unwrap();
    assert_eq!(run_gc(&local, false, 0).wrong_size.len(), 1, "a truncated blob has the wrong size");
    std::fs::write(&bp, &good).unwrap();

    // a listed manifest that cannot be read or does not match the index: the mark aborts
    let packed = w.repo.join("blobs").join(hash_hex(&idx.versions["100"].packed.as_ref().unwrap().blob));
    let packed_good = std::fs::read(&packed).unwrap();
    std::fs::remove_file(&packed).unwrap();
    assert!(run_gc(&local, false, 0).missing.len() == 1, "the plain manifest is enough to mark; the packed blob is reported missing");
    let mp = w.repo.join("channels/stable/manifests/100.json");
    let mut bad = std::fs::read(&mp).unwrap();
    bad[5] ^= 1;
    std::fs::write(&mp, &bad).unwrap();
    let e = err_text(gc(&local, &GcConfig { delete: true, grace_secs: 0 }));
    assert!(e.contains("cannot mark channel 'stable'") && e.contains("nothing was deleted"), "{e}");
    assert!(stray_path.exists());
    // with the packed manifest back the mark is complete again (gc reads the packed one; --check
    // compares sizes, not the content of every plain manifest), and the stray blob goes
    std::fs::write(&packed, packed_good).unwrap();
    let r = gc(&local, &GcConfig { delete: true, grace_secs: 0 }).unwrap();
    assert_eq!(r.deleted, 1);
    assert!(!stray_path.exists());
}

#[test]
fn gc_keeps_the_exe_chain_of_retained_builds() {
    // 102's exe is built through 101 and 100 (aux nodes). Drop 100 and 101 from the channel by hand
    // (re-sign an index listing only 102): their chain patches are referenced by 102's aux nodes alone.
    let w = World::new("gc-aux");
    let local = Repo::Local(w.repo.clone());
    publish::publish(&w.inputs, &w.repo, &cfg(&w, "stable", &[100, 101, 102], 0, "release")).unwrap();
    for v in [100, 101] {
        std::fs::remove_file(w.repo.join(format!("channels/stable/manifests/{v}.json"))).unwrap();
    }
    let mut only = sign::read_index(&w.repo, "stable").unwrap().versions;
    only.retain(|v, _| v == "102");
    only.get_mut("102").unwrap().delta = None;
    let rk = sign::load_signing_key(&w.keys.join("release.key")).unwrap();
    sign::make_index(&w.repo, "stable", &rk, "faf", 30, only).unwrap();
    let r = run_gc(&local, true, 0);
    assert!(r.deleted > 0 && r.complete(), "{r:?}");
    let work = w.work("fresh");
    let i = install(&w, &local, &work, "stable", Some(102), 0).unwrap();
    assert_eq!(i.hops, 2, "built through the chain");
    assert!(verify(&w.inputs, &w.steam, &work, "stable", 102).unwrap().ok());
}

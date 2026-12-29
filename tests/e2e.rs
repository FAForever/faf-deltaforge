//! End to end on a synthetic game (see `common/mod.rs`): publish -> (push / HTTP) -> install -> verify on
//! both editions, plus the attacks and failures the client and the gate must catch.
mod common;

use anyhow::Result;
use common::{World, VERSIONS};
use faf_deltaforge::client::{self, InstallOptions, InstallReport};
use faf_deltaforge::publish::{self, push::push};
use faf_deltaforge::repo::format::{Codec, Manifest, Node, EXE_PATH};
use faf_deltaforge::repo::{sign, Repo};
use faf_deltaforge::util::hash_hex;
use faf_deltaforge::verify::verify;
use std::path::{Path, PathBuf};

fn install(w: &World, repo: &Repo, retail: &Path, work: &Path, version: u32) -> Result<InstallReport> {
    let key = w.root_key();
    client::install(repo, &InstallOptions { retail_root: retail, work, channel: "stable", version: Some(version), cache_limit: 0, rescan: false, keep_trees: 0, root_key: Some(&key) })
}

fn assert_verified(w: &World, retail: &Path, work: &Path, version: u32) {
    let r = verify(&w.inputs, retail, work, "stable", version).unwrap();
    assert!(r.ok(), "version {version}: {r:?}");
    assert_eq!(r.exe_ok(), Some(true));
}

fn manifest(w: &World, v: u32) -> Manifest {
    serde_json::from_slice(&std::fs::read(w.repo.join(format!("channels/stable/manifests/{v}.json"))).unwrap()).unwrap()
}

fn entry<'a>(m: &'a Manifest, path: &str) -> Option<&'a Node> {
    m.entries.iter().find(|e| e.path == path)
}

fn err_text<T: std::fmt::Debug>(r: Result<T>) -> String {
    format!("{:#}", r.expect_err("expected an error"))
}

#[test]
fn publish_install_verify_both_editions() {
    let w = World::new("cycle");
    let rep = publish::publish(&w.inputs, &w.repo, &w.publish_config(&VERSIONS)).unwrap();
    assert_eq!(rep.written, VERSIONS);
    assert_eq!(rep.recipes_dropped, 0);
    assert!(rep.uncovered.is_empty());

    // what the manifests say
    let (m100, m102) = (manifest(&w, 100), manifest(&w, 102));
    assert!(entry(&m100, "units/u1.bp").is_none(), "identical to mounted retail: not in the overlay");
    assert!(entry(&m100, "mods/x.lua").is_none(), "modules.nx2 is not whitelisted");
    let b = entry(&m100, "lua/b.lua").expect("retail lua.scd is not mounted, so b.lua must be in the overlay");
    assert!(b.recipes.iter().all(|r| r.codec == Codec::Copy));
    assert!(entry(&m100, "lua/new.lua").unwrap().recipes.iter().any(|r| r.codec == Codec::Zstd));
    let derived = entry(&m100, "units/new.dds").unwrap();
    assert!(derived.recipes.iter().all(|r| r.codec == Codec::ZstdPatch && !r.sources.is_empty()), "dictionary repair must give the derived file retail sources");
    assert_eq!(entry(&m100, EXE_PATH).unwrap().recipes.len(), 2, "one bsdiff anchor per distinct retail exe");
    assert_eq!(m100.mounted_retail, ["old.scd", "units.scd"]);
    assert_eq!(m102.mounted_retail, ["units.scd"], "init 102 drops old.scd");
    assert_eq!(m102.aux.len(), 2, "exe 102 chains through 101 and 100");

    for (name, retail) in w.editions() {
        let work = w.work(name);
        let mut first: Option<InstallReport> = None;
        for v in VERSIONS {
            let r = install(&w, &Repo::Local(w.repo.clone()), retail, &work, v).unwrap();
            assert_verified(&w, retail, &work, v);
            match &first {
                None => {
                    assert!(r.copied >= 1, "{name}: lua/b.lua comes from retail");
                    assert_eq!(r.from_store, 0);
                    first = Some(r);
                }
                Some(f) => {
                    assert!(r.from_store > 0, "{name} {v}: unchanged contents come from the store");
                    assert!(r.download_bytes < f.download_bytes / 4, "{name} {v}: update {} B vs fresh {} B", r.download_bytes, f.download_bytes);
                }
            }
        }
        // a second install of the same version downloads nothing
        let again = install(&w, &Repo::Local(w.repo.clone()), retail, &work, 102).unwrap();
        assert_eq!((again.downloaded, again.from_store), (0, again.entries));
    }

    // fresh install of the newest version walks the exe chain from the anchor
    let r = install(&w, &Repo::Local(w.repo.clone()), &w.gog, &w.work("fresh"), 102).unwrap();
    assert_eq!(r.hops, 2, "exe 100 and 101 are built in memory on the way to 102");
    assert_verified(&w, &w.gog, &w.work("fresh"), 102);
}

#[test]
fn manifests_travel_as_deltas() {
    use faf_deltaforge::client::manifest::Via;
    let w = World::new("mdelta");
    let local = Repo::Local(w.repo.clone());
    publish::publish(&w.inputs, &w.repo, &w.publish_config(&VERSIONS)).unwrap();
    let idx = sign::read_index(&w.repo, "stable").unwrap();
    for v in ["100", "101", "102"] {
        let e = &idx.versions[v];
        assert!(e.packed.as_ref().unwrap().size < e.size, "{v}: packed smaller than plain");
    }
    assert!(idx.versions["100"].delta.is_none(), "first version has no predecessor");
    assert_eq!(idx.versions["102"].delta.as_ref().unwrap().from, "101");

    let work = w.work("a");
    let r = install(&w, &local, &w.steam, &work, 100).unwrap();
    assert_eq!((r.manifest_via, r.manifest_bytes), (Via::Packed, idx.versions["100"].packed.as_ref().unwrap().size));
    let r = install(&w, &local, &w.steam, &work, 101).unwrap();
    assert_eq!(r.manifest_via, Via::Delta { from: 100, steps: 1 });
    assert_eq!(r.manifest_bytes, idx.versions["101"].delta.as_ref().unwrap().size);
    assert_eq!(install(&w, &local, &w.steam, &work, 101).unwrap().manifest_via, Via::Cached);

    // two steps: hold only 100, install 102
    let work = w.work("b");
    install(&w, &local, &w.steam, &work, 100).unwrap();
    assert_eq!(install(&w, &local, &w.steam, &work, 102).unwrap().manifest_via, Via::Delta { from: 100, steps: 2 });
    assert_verified(&w, &w.steam, &work, 102);

    // a damaged held manifest is never used as a base
    let work = w.work("c");
    install(&w, &local, &w.steam, &work, 100).unwrap();
    let held = work.join("manifests/stable/100.json");
    let mut b = std::fs::read(&held).unwrap();
    b[20] ^= 1;
    std::fs::write(&held, b).unwrap();
    assert_eq!(install(&w, &local, &w.steam, &work, 101).unwrap().manifest_via, Via::Packed);
    assert_verified(&w, &w.steam, &work, 101);

    // a tampered delta blob is rejected
    let work = w.work("d");
    install(&w, &local, &w.steam, &work, 101).unwrap();
    let delta = w.repo.join("blobs").join(hash_hex(&idx.versions["102"].delta.as_ref().unwrap().blob));
    let good = std::fs::read(&delta).unwrap();
    std::fs::write(&delta, vec![0u8; good.len()]).unwrap();
    assert!(err_text(install(&w, &local, &w.steam, &work, 102)).contains("corrupt"));
    std::fs::write(&delta, good).unwrap();

    // republishing the same versions reproduces the same manifests and reuses every packed/delta blob
    let before = std::fs::read_dir(w.repo.join("blobs")).unwrap().count();
    publish::publish(&w.inputs, &w.repo, &w.publish_config(&VERSIONS)).unwrap();
    assert_eq!(sign::read_index(&w.repo, "stable").unwrap().versions, idx.versions);
    assert_eq!(std::fs::read_dir(w.repo.join("blobs")).unwrap().count(), before);
    // republishing 101 alone would change its manifest (its exe becomes an anchor): kept as published
    let r = publish::publish(&w.inputs, &w.repo, &w.publish_config(&[101])).unwrap();
    assert_eq!((r.written.clone(), r.kept.clone()), (vec![], vec![101]));
    assert_eq!(sign::read_index(&w.repo, "stable").unwrap().versions, idx.versions);
    // with --rewrite it is replaced: 101 and the delta 101 -> 102 are rebuilt, 100 is reused
    let mut rw = w.publish_config(&[101]);
    rw.rewrite = true;
    assert_eq!(publish::publish(&w.inputs, &w.repo, &rw).unwrap().written, [101]);
    let now = sign::read_index(&w.repo, "stable").unwrap().versions;
    assert_eq!(now["100"], idx.versions["100"]);
    assert_ne!(now["101"].sha256, idx.versions["101"].sha256);
    assert_eq!(now["102"].packed, idx.versions["102"].packed);
    assert_ne!(now["102"].delta, idx.versions["102"].delta);
    let work = w.work("e");
    install(&w, &local, &w.steam, &work, 101).unwrap();
    assert_eq!(install(&w, &local, &w.steam, &work, 102).unwrap().manifest_via, Via::Delta { from: 101, steps: 1 });
}

#[test]
fn old_trees_are_pruned_and_rebuilt_from_the_store() {
    use faf_deltaforge::client::manifest::Via;
    let w = World::new("trees");
    let local = Repo::Local(w.repo.clone());
    publish::publish(&w.inputs, &w.repo, &w.publish_config(&VERSIONS)).unwrap();
    let (work, key) = (w.work("a"), w.root_key());
    let inst = |v: u32| client::install(&local, &InstallOptions { retail_root: &w.steam, work: &work, channel: "stable", version: Some(v), cache_limit: 0, rescan: false, keep_trees: 2, root_key: Some(&key) }).unwrap();
    let trees = || -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(work.join("trees/stable")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    };
    assert!(inst(100).trees_pruned.is_empty());
    inst(101);
    assert_eq!(inst(102).trees_pruned, ["stable/100"]);
    assert_eq!(trees(), ["101", "102"]);
    // replay of the pruned version: tree rebuilt from the store, nothing downloaded; 101 is now the oldest
    let r = inst(100);
    assert_eq!((r.downloaded, r.manifest_via, r.trees_pruned.clone()), (0, Via::Cached, vec!["stable/101".to_string()]));
    assert_eq!(trees(), ["100", "102"]);
    assert_verified(&w, &w.steam, &work, 100);
    // reinstalling the current version keeps it (it is never pruned)
    assert!(inst(100).trees_pruned.is_empty());
    assert_eq!(trees(), ["100", "102"]);
}

#[test]
fn store_limit_removes_whole_trees_only() {
    use faf_deltaforge::client::trees::contents_of;
    use std::collections::HashSet;
    let w = World::new("limit");
    let local = Repo::Local(w.repo.clone());
    publish::publish(&w.inputs, &w.repo, &w.publish_config(&VERSIONS)).unwrap();
    let (work, key) = (w.work("a"), w.root_key());
    let inst = |v: u32, cache_limit: u64, keep_trees: usize| client::install(&local, &InstallOptions { retail_root: &w.steam, work: &work, channel: "stable", version: Some(v), cache_limit, rescan: false, keep_trees, root_key: Some(&key) }).unwrap();
    let size = |h: &String| std::fs::metadata(work.join("store").join(hash_hex(h))).unwrap().len();
    let sum = |s: &HashSet<String>| s.iter().map(size).sum::<u64>();
    let trees = || -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(work.join("trees/stable")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    };
    let intact = |v: u32| contents_of(&work, "stable", v).unwrap().iter().all(|h| work.join("store").join(hash_hex(h)).exists());

    for v in VERSIONS {
        inst(v, 0, 0);
    }
    let (c100, c101, c102) = (contents_of(&work, "stable", 100).unwrap(), contents_of(&work, "stable", 101).unwrap(), contents_of(&work, "stable", 102).unwrap());
    let all: HashSet<String> = c100.iter().chain(&c101).chain(&c102).cloned().collect();
    let newer: HashSet<String> = c101.union(&c102).cloned().collect();
    let (total, total_newer, total_102) = (sum(&all), sum(&newer), sum(&c102));

    // just below the total: the oldest tree goes as a whole; then only as much of what it alone used is
    // evicted as the limit requires (the rest stays cached)
    let r = inst(102, total - 1, 0);
    assert_eq!(r.trees_pruned, ["stable/100"]);
    assert!(r.evicted.0 >= 1 && r.store_bytes < total && r.store_bytes >= total_newer, "{r:?}");
    assert_eq!(trees(), ["101", "102"]);
    assert!(intact(101) && intact(102), "every remaining tree's contents stay in the store");

    // only the current version fits: every other tree goes, the current one stays complete
    let r = inst(102, total_102, 0);
    assert_eq!((r.trees_pruned.clone(), r.store_bytes), (vec!["stable/101".to_string()], total_102));
    assert_eq!(trees(), ["102"]);
    assert_verified(&w, &w.steam, &work, 102);

    // below what the current version needs: nothing of it is evicted (the limit is exceeded instead)
    let r = inst(102, 1, 0);
    assert_eq!((r.evicted.0, r.store_bytes), (0, total_102));
    assert_verified(&w, &w.steam, &work, 102);

    // a tree of plain copies (no hard links: other filesystems) keeps its contents referenced
    inst(100, 0, 0);
    inst(101, 0, 0);
    for e in walkdir::WalkDir::new(work.join("trees/stable/101")).into_iter().map(|e| e.unwrap()).filter(|e| e.file_type().is_file() && e.file_name() != "mounts.json") {
        let b = std::fs::read(e.path()).unwrap();
        std::fs::remove_file(e.path()).unwrap();
        std::fs::write(e.path(), b).unwrap();
    }
    let r = inst(102, total_newer, 2);
    assert_eq!(r.trees_pruned, ["stable/100"]);
    assert!(intact(101), "copied tree 101 still has its contents in the store");
    assert_eq!(inst(101, 0, 0).downloaded, 0);

    // incomplete trees (no mounts.json), leftovers of failed removals and trees of the layout before
    // channels are cleaned up
    std::fs::create_dir_all(work.join("trees/stable/99/lua")).unwrap();
    std::fs::write(work.join("trees/stable/99/lua/x.lua"), b"x").unwrap();
    std::fs::create_dir_all(work.join("trees/stable/.del-98-1-1")).unwrap();
    std::fs::create_dir_all(work.join("trees/97/lua")).unwrap();
    let r = inst(102, 0, 0);
    assert_eq!(r.trees_pruned, ["97", "stable/99"]);
    assert_eq!(trees(), ["101", "102"]);
    assert!(!work.join("trees/97").exists());
}

#[test]
fn signature_attacks_are_rejected() {
    let w = World::new("sig");
    let local = Repo::Local(w.repo.clone());
    publish::publish(&w.inputs, &w.repo, &w.publish_config(&[100])).unwrap();
    let work = w.work("a");
    let s1 = install(&w, &local, &w.steam, &work, 100).unwrap().sequence.unwrap();

    // tampered manifest (the plain file, for a client that has to fall back to it) and tampered packed blob
    let idx = sign::read_index(&w.repo, "stable").unwrap();
    let packed = w.repo.join("blobs").join(hash_hex(&idx.versions["100"].packed.as_ref().unwrap().blob));
    let (good_packed, mp) = (std::fs::read(&packed).unwrap(), w.repo.join("channels/stable/manifests/100.json"));
    let good = std::fs::read(&mp).unwrap();
    std::fs::write(&packed, &good_packed[..good_packed.len() - 1]).unwrap();
    assert!(err_text(install(&w, &local, &w.steam, &w.work("t1"), 100)).contains("corrupt"));
    std::fs::remove_file(&packed).unwrap(); // packed blob missing: no silent fallback either
    assert!(err_text(install(&w, &local, &w.steam, &w.work("t2"), 100)).contains("not found"));
    std::fs::write(&packed, &good_packed).unwrap();
    let mut bad = good.clone();
    bad[10] ^= 1;
    std::fs::write(&mp, &bad).unwrap();
    install(&w, &local, &w.steam, &w.work("t3"), 100).unwrap(); // the plain file is not used when packed exists
    std::fs::write(&mp, &good).unwrap();

    // rollback: an older index after the client has seen a newer one
    let old_index = std::fs::read(w.repo.join("channels/stable/index.json")).unwrap();
    publish::publish(&w.inputs, &w.repo, &w.publish_config(&[101])).unwrap();
    let s2 = install(&w, &local, &w.steam, &work, 101).unwrap().sequence.unwrap();
    assert!(s2 > s1);
    let new_index = std::fs::read(w.repo.join("channels/stable/index.json")).unwrap();
    std::fs::write(w.repo.join("channels/stable/index.json"), &old_index).unwrap();
    assert!(err_text(install(&w, &local, &w.steam, &work, 100)).contains("rollback"));
    std::fs::write(w.repo.join("channels/stable/index.json"), &new_index).unwrap();

    // keys.json rollback: the root re-delegates (e.g. to revoke a release key); once a client has seen the
    // new keys.json, a mirror serving the old one (still validly signed and unexpired) is refused
    let kp = w.repo.join("keys.json");
    let old_keys = std::fs::read(&kp).unwrap();
    let old_seq = serde_json::from_str::<sign::KeysPayload>(&serde_json::from_slice::<sign::Envelope>(&old_keys).unwrap().payload).unwrap().sequence;
    sign::delegate(&w.keys.join("root.key"), &[w.keys.join("release.pub").display().to_string()], "faf", 365, &kp).unwrap();
    let new_keys = std::fs::read(&kp).unwrap();
    let new_seq = serde_json::from_str::<sign::KeysPayload>(&serde_json::from_slice::<sign::Envelope>(&new_keys).unwrap().payload).unwrap().sequence;
    assert!(new_seq > old_seq, "delegation sequence must increase ({old_seq} -> {new_seq})");
    install(&w, &local, &w.steam, &work, 101).unwrap();
    std::fs::write(&kp, &old_keys).unwrap();
    assert!(err_text(install(&w, &local, &w.steam, &work, 101)).contains("keys.json sequence"));
    std::fs::write(&kp, &new_keys).unwrap();
    // delegate refuses to overwrite a keys.json of another root (it could not raise its sequence)
    assert!(err_text(sign::delegate(&w.keys.join("rogue.key"), &[w.keys.join("release.pub").display().to_string()], "faf", 365, &kp)).contains("not signed by this root key"));

    // a key the root has not delegated: publish refuses, and a hand-signed index is rejected
    let mut rogue_cfg = w.publish_config(&[100]);
    rogue_cfg.sign.key = Some(w.keys.join("rogue.key"));
    assert!(err_text(publish::publish(&w.inputs, &w.repo, &rogue_cfg)).contains("not delegated"));
    let rogue = sign::load_signing_key(&w.keys.join("rogue.key")).unwrap();
    sign::make_index(&w.repo, "stable", &rogue, "faf", 30, sign::manifest_entries(&w.repo, "stable").unwrap()).unwrap();
    assert!(err_text(install(&w, &local, &w.steam, &work, 101)).contains("not delegated"));
    std::fs::write(w.repo.join("channels/stable/index.json"), &new_index).unwrap();

    // a client that trusts another root
    let other = sign::load_public_key(&w.keys.join("rogue.pub").display().to_string()).unwrap();
    let o = InstallOptions { retail_root: &w.steam, work: &work, channel: "stable", version: Some(101), cache_limit: 0, rescan: false, keep_trees: 0, root_key: Some(&other) };
    assert!(err_text(client::install(&local, &o)).contains("not signed by the trusted root key"));

    // an expired index
    let mut short = w.publish_config(&[101]);
    short.sign.valid_days = 0;
    publish::publish(&w.inputs, &w.repo, &short).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert!(err_text(install(&w, &local, &w.steam, &work, 101)).contains("expired"));
}

#[test]
fn client_handles_damage_and_hostile_input() {
    let w = World::new("damage");
    let local = Repo::Local(w.repo.clone());
    publish::publish(&w.inputs, &w.repo, &w.publish_config(&[100, 101])).unwrap();
    let m100 = manifest(&w, 100);
    let new_lua = entry(&m100, "lua/new.lua").unwrap();

    // corrupt blob in the repository
    let blob = w.repo.join("blobs").join(hash_hex(new_lua.recipes[0].blob.as_ref().unwrap()));
    let good = std::fs::read(&blob).unwrap();
    std::fs::write(&blob, b"junk").unwrap();
    assert!(err_text(install(&w, &local, &w.steam, &w.work("corrupt"), 100)).contains("corrupt"));
    // larger than the signed manifest says: refused before it is read (HTTP: by Content-Length / limit)
    std::fs::write(&blob, vec![0u8; good.len() + 1]).unwrap();
    assert!(err_text(install(&w, &local, &w.steam, &w.work("big"), 100)).contains("larger than"));
    let base = common::http::serve(common::http::static_files(w.repo.clone()));
    let http = Repo::parse(&base, &faf_deltaforge::repo::transport::Opts::default()).unwrap();
    let t = std::time::Instant::now();
    assert!(err_text(install(&w, &http, &w.steam, &w.work("big-http"), 100)).contains("larger than"));
    assert!(t.elapsed().as_secs() < 2, "an oversized body is not retried");
    std::fs::write(&blob, &good).unwrap();

    // a tree file written to (hard-linked into the store) is detected and rebuilt
    let work = w.work("store");
    install(&w, &local, &w.steam, &work, 100).unwrap();
    let stored = work.join("store").join(hash_hex(&new_lua.hash));
    let len = std::fs::metadata(&stored).unwrap().len() as usize;
    std::fs::write(work.join("trees/stable/100/lua/new.lua"), vec![0u8; len]).unwrap();
    install(&w, &local, &w.steam, &work, 101).unwrap();
    assert_verified(&w, &w.steam, &work, 101);

    // retail changed after it was indexed
    let copy = w.root.join("steam-copy");
    copy_dir(&w.steam, &copy);
    let work = w.work("retail-changed");
    install(&w, &local, &copy, &work, 100).unwrap();
    common::write_zip(&copy.join("gamedata/units.scd"), &[("units/t1.dds", common::noise(99, 120_000)), ("units/u1.bp", common::noise(7, 3_000))]);
    std::fs::remove_dir_all(work.join("store")).unwrap();
    assert!(err_text(install(&w, &local, &copy, &work, 101)).contains("changed since it was indexed"));

    // a hostile manifest cannot write outside the tree, even with --insecure
    let evil = w.root.join("evil-repo");
    std::fs::create_dir_all(evil.join("channels/stable/manifests")).unwrap();
    let mut m = manifest(&w, 100);
    m.entries[0].path = "../../../escaped.txt".into();
    std::fs::write(evil.join("channels/stable/manifests/100.json"), serde_json::to_vec(&m).unwrap()).unwrap();
    let o = InstallOptions { retail_root: &w.steam, work: &w.work("evil"), channel: "stable", version: Some(100), cache_limit: 0, rescan: false, keep_trees: 0, root_key: None };
    assert!(err_text(client::install(&Repo::Local(evil), &o)).contains("bad entry path"));
    assert!(!w.root.join("escaped.txt").exists());
}

/// The game reads the mounted retail archives itself, so an install must not succeed when one of them is
/// not intact, even if every overlay file is already in the store.
#[test]
fn broken_retail_archives_stop_the_install() {
    let w = World::new("retail");
    let local = Repo::Local(w.repo.clone());
    publish::publish(&w.inputs, &w.repo, &w.publish_config(&VERSIONS)).unwrap();
    let copy = w.root.join("steam-copy");
    copy_dir(&w.steam, &copy);
    let (work, key) = (w.work("a"), w.root_key());
    let inst = |v: u32, rescan: bool| client::install(&local, &InstallOptions { retail_root: &copy, work: &work, channel: "stable", version: Some(v), cache_limit: 0, rescan, keep_trees: 0, root_key: Some(&key) });
    let (units, old) = (copy.join("gamedata/units.scd"), copy.join("gamedata/old.scd"));
    let (good_units, good_old) = (std::fs::read(&units).unwrap(), std::fs::read(&old).unwrap());
    let restore = || {
        std::fs::write(&units, &good_units).unwrap();
        let r = inst(100, false).unwrap(); // same content, new modification time: fine without --rescan
        assert_eq!((r.downloaded, r.copied), (0, 0));
    };
    let r = inst(100, false).unwrap();
    let mounts: client::trees::Mounts = serde_json::from_slice(&std::fs::read(r.tree.join("mounts.json")).unwrap()).unwrap();
    assert!(mounts.retail_archives.len() == 2 && mounts.retail_archives.iter().all(|a| a.exists()), "{:?}", mounts.retail_archives);

    // deleted: refused every time, not only the first time after the change, and --rescan does not help
    std::fs::remove_file(&units).unwrap();
    for rescan in [false, false, true, false] {
        let e = err_text(inst(100, rescan));
        assert!(e.contains("gamedata/units.scd is missing") && e.contains("Verify your game files"), "{e}");
    }
    restore();

    // one damaged byte in a file only retail has (units/u1.bp is not in the overlay)
    let mut bad = good_units.clone();
    let n = bad.len();
    let at = n - n / 100; // inside u1.bp, the last and small entry
    bad[at - 500] ^= 1;
    std::fs::write(&units, &bad).unwrap();
    for rescan in [false, false, true, false] {
        let e = err_text(inst(100, rescan));
        assert!(e.contains("gamedata/units.scd") && e.contains("cannot be read"), "{e}");
    }
    restore();

    // readable, but other content: refused until the user accepts it
    common::write_zip(&units, &[("units/t1.dds", common::noise(6, 120_000)), ("units/u1.bp", common::noise(70, 3_000))]);
    for _ in 0..2 {
        let e = err_text(inst(100, false));
        assert!(e.contains("gamedata/units.scd changed since it was indexed") && e.contains("--rescan"), "{e}");
    }
    inst(100, true).unwrap();
    inst(100, false).unwrap();
    // an added entry that differs only in case counts too, it hides the other one
    common::write_zip(&units, &[("units/t1.dds", common::noise(6, 120_000)), ("units/u1.bp", common::noise(70, 3_000)), ("Units/u1.bp", common::noise(71, 3_000))]);
    assert!(err_text(inst(100, false)).contains("gamedata/units.scd changed since it was indexed"));
    std::fs::write(&units, &good_units).unwrap();
    inst(100, true).unwrap();

    // an archive this version does not mount is no obstacle, but it stays known for versions that do
    std::fs::remove_file(&old).unwrap();
    inst(102, false).unwrap();
    assert!(err_text(inst(100, false)).contains("gamedata/old.scd is missing"));
    std::fs::write(&old, &good_old).unwrap();
    inst(100, false).unwrap();

    // loose files may come, change and go (e.g. maps)
    let map = copy.join("maps/x/x.scmap");
    std::fs::create_dir_all(map.parent().unwrap()).unwrap();
    for content in [&b"one"[..], b"other"] {
        std::fs::write(&map, content).unwrap();
        inst(100, false).unwrap();
    }
    std::fs::remove_file(&map).unwrap();
    inst(100, false).unwrap();

    // a work dir from before the stamps is scanned again and then works
    std::fs::remove_file(work.join("retail_index.stamps.json")).unwrap();
    inst(100, false).unwrap();
    assert!(work.join("retail_index.stamps.json").exists());
}

/// The init names the publisher's language and lowercase archives; the player has another language and other
/// spellings. Install, mounts.json and verify all have to use the player's files.
#[test]
fn mounts_and_verify_use_the_players_archives() {
    let w = World::new("spelling");
    common::write_zip(&w.steam.join("gamedata/loc_us.scd"), &[("loc/us/strings_db.lua", common::noise(80, 500))]);
    faf_deltaforge::legacy::retail::scan(&w.steam, &w.inputs.baselines[0]).unwrap();
    let init = w.inputs.legacy_dir.join("init_faf.100.lua");
    std::fs::write(&init, std::fs::read_to_string(&init).unwrap() + "allowedAssetsScd[\"loc_us.scd\"] = true\n").unwrap();
    publish::publish(&w.inputs, &w.repo, &w.publish_config(&[100])).unwrap();

    let root = w.root.join("german");
    copy_dir(&w.steam, &root);
    let dir = root.join("gamedata");
    std::fs::remove_file(dir.join("loc_us.scd")).unwrap();
    common::write_zip(&dir.join("loc_DE.scd"), &[("loc/de/strings_db.lua", common::noise(81, 500))]);
    std::fs::rename(dir.join("units.scd"), dir.join("UNITS.SCD")).unwrap();
    let work = w.work("german");
    let r = install(&w, &Repo::Local(w.repo.clone()), &root, &work, 100).unwrap();
    let mounts: client::trees::Mounts = serde_json::from_slice(&std::fs::read(r.tree.join("mounts.json")).unwrap()).unwrap();
    let names: Vec<_> = mounts.retail_archives.iter().map(|a| a.file_name().unwrap().to_str().unwrap()).collect();
    assert_eq!(names, ["loc_DE.scd", "old.scd", "UNITS.SCD"]);
    assert!(mounts.retail_archives.iter().all(|a| a.is_file()));
    assert_verified(&w, &root, &work, 100);

    std::fs::write(dir.join("loc_DE.scd"), b"broken").unwrap();
    assert!(err_text(verify(&w.inputs, &root, &work, "stable", 100)).contains("loc_de.scd is damaged"));
    std::fs::remove_file(dir.join("loc_DE.scd")).unwrap();
    assert!(err_text(verify(&w.inputs, &root, &work, "stable", 100)).contains("loc_de.scd is missing"));
}

/// Manifests list the language archives of the publisher's editions; a player has those of their own.
#[test]
fn any_language_archive_is_enough() {
    let w = World::new("lang");
    let (work, root) = (w.work("a"), w.root.join("steam-copy"));
    copy_dir(&w.steam, &root);
    let loc = |l: &str| root.join(format!("gamedata/loc_{l}.scd"));
    let mounted = ["loc_de.scd".to_string(), "units.scd".to_string()];
    let list = |rescan: bool| client::retail_state::load(&root, &work, rescan).unwrap().mounted(&mounted);
    let check = |rescan: bool| {
        let s = client::retail_state::load(&root, &work, rescan).unwrap();
        s.check_mounted(&s.mounted(&mounted))
    };
    assert!(err_text(check(false)).contains("loc_de.scd"), "no language at all");
    common::write_zip(&loc("us"), &[("loc/us/strings_db.lua", common::noise(80, 500))]);
    check(false).unwrap();
    assert_eq!(list(false), ["loc_us.scd", "units.scd"], "the player's language, not the publisher's");
    common::write_zip(&loc("de"), &[("loc/de/strings_db.lua", common::noise(81, 500))]);
    check(false).unwrap();
    assert_eq!(list(false), ["loc_de.scd", "loc_us.scd", "units.scd"]);
    std::fs::remove_file(loc("de")).unwrap();
    assert!(err_text(check(false)).contains("loc_de.scd is missing"), "it was there before");
    check(true).unwrap();
    // the player's own language archive is watched although the manifest does not name it
    std::fs::write(loc("us"), b"broken").unwrap();
    assert!(err_text(check(false)).contains("loc_us.scd is damaged"));
    // a version that mounts no language archive gets none
    let s = client::retail_state::load(&root, &work, false).unwrap();
    assert_eq!(s.mounted(&mounted[1..]), ["units.scd"]);
}

/// Give the editions different languages (Steam: English, GOG: German) and version 100 changed strings
/// for both, plus a language only FAF has.
fn add_languages(w: &World) {
    let strings = |l: &str, seed: u64| (format!("loc/{l}/strings_db.lua"), common::noise(seed, 200_000));
    let (us, de) = (strings("us", 80), strings("de", 81));
    common::write_zip(&w.steam.join("gamedata/loc_us.scd"), &[(&us.0, us.1.clone())]);
    common::write_zip(&w.gog.join("gamedata/loc_de.scd"), &[(&de.0, de.1.clone())]);
    for (root, list) in w.inputs.roots.iter().zip(&w.inputs.baselines) {
        faf_deltaforge::legacy::retail::scan(root, list).unwrap();
    }
    let legacy = &w.inputs.legacy_dir;
    let init = legacy.join("init_faf.100.lua");
    let allow = "allowedAssetsScd[\"loc_us.scd\"] = true\nallowedAssetsScd[\"loc_de.scd\"] = true\n";
    std::fs::write(&init, std::fs::read_to_string(&init).unwrap() + allow).unwrap();
    let files = [(&us.0[..], common::edit(&us.1, 9_000, 100, 82)), (&de.0[..], common::edit(&de.1, 9_000, 100, 83)), ("loc/tzm/strings_db.lua", common::noise(84, 5_000))];
    common::write_zip(&legacy.join("lua.100.nx2"), &files);
}

#[test]
fn files_of_other_languages_are_optional() {
    let w = World::new("optional-loc");
    add_languages(&w);
    let rep = publish::publish(&w.inputs, &w.repo, &w.publish_config(&[100])).unwrap();
    assert!(rep.uncovered.is_empty() && rep.recipes_dropped > 0, "the gate keeps the full files out: {rep:?}");
    let repo = Repo::Local(w.repo.clone());
    for (name, retail, own, other) in [("steam", &w.steam, "us", "de"), ("gog", &w.gog, "de", "us")] {
        let (work, file) = (w.work(name), |l: &str| format!("loc/{l}/strings_db.lua"));
        for _ in 0..2 {
            let r = install(&w, &repo, retail, &work, 100).unwrap();
            assert_eq!(r.skipped, [file(other)], "{name}");
            assert!(r.to_string().contains(&file(other)));
            assert!(r.tree.join(file(own)).is_file() && r.tree.join(file("tzm")).is_file() && !r.tree.join(file(other)).exists());
            assert_verified(&w, retail, &work, 100);
        }
        assert_eq!(verify(&w.inputs, retail, &work, "stable", 100).unwrap().skipped, [file(other)]);
        // the player's own language is not optional
        std::fs::remove_file(w.work(name).join("trees/stable/100").join(file(own))).unwrap();
        assert!(!verify(&w.inputs, retail, &work, "stable", 100).unwrap().ok(), "{name}");
    }

    // an archive that is there but has other content is a broken game, not a missing language
    let root = w.root.join("other-us");
    copy_dir(&w.steam, &root);
    common::write_zip(&root.join("gamedata/loc_us.scd"), &[("loc/us/strings_db.lua", common::noise(85, 200_000))]);
    let e = err_text(install(&w, &repo, &root, &w.work("other"), 100));
    assert!(e.contains("loc/us/strings_db.lua: no usable recipe"), "{e}");
}

#[test]
fn a_mostly_retail_file_is_blocked_below_the_absolute_limit() {
    let w = World::new("leak-percent");
    add_languages(&w);
    let mut cfg = w.publish_config(&[100]);
    cfg.gate.max_leak = 1 << 20; // more than the whole language files
    let rep = publish::publish(&w.inputs, &w.repo, &cfg).unwrap();
    assert!(rep.uncovered.is_empty() && rep.recipes_dropped > 0, "{rep:?}");
    let report = std::fs::read_to_string(&cfg.gate.report).unwrap();
    for l in ["us", "de"] {
        let start = format!("loc/{l}/strings_db.lua,");
        assert!(report.lines().any(|x| x.starts_with(&start) && x.ends_with(",true")), "{report}");
    }

    cfg.gate.max_leak_percent = 100;
    assert_eq!(publish::publish(&w.inputs, &w.root.join("repo-off"), &cfg).unwrap().recipes_dropped, 0);
}

#[test]
fn a_language_no_edition_can_build_fails_the_publish() {
    let w = World::new("unbuildable-loc");
    add_languages(&w);
    // neither edition has French, and each would have to be sent the other's half
    let mixed = [&common::noise(80, 200_000)[..100_000], &common::noise(81, 200_000)[..100_000]].concat();
    common::write_zip(&w.inputs.legacy_dir.join("lua.100.nx2"), &[("loc/fr/strings_db.lua", mixed)]);
    assert!(err_text(publish::publish(&w.inputs, &w.repo, &w.publish_config(&[100]))).contains("compliance gate failed"));
}

#[test]
fn compliance_gate_blocks_leaking_recipes() {
    let w = World::new("gate");
    // the GOG recipe of lua/ui/lobby.lua must carry ~1 KB of Steam-only bytes
    let mut strict = w.publish_config(&[100]);
    strict.gate.max_leak = 256;
    assert!(err_text(publish::publish(&w.inputs, &w.repo, &strict)).contains("compliance gate failed"));
    let report = std::fs::read_to_string(&strict.gate.report).unwrap();
    assert!(report.lines().any(|l| l.starts_with("lua/ui/lobby.lua,") && l.ends_with(",true")), "{report}");

    strict.gate.allow_violations = true;
    let r = publish::publish(&w.inputs, &w.repo, &strict).unwrap();
    assert!(r.recipes_dropped >= 1);
    assert!(r.uncovered.iter().any(|u| u.starts_with("lua/ui/lobby.lua") && u.ends_with("(edition 1)")), "{:?}", r.uncovered);
    // GOG then has no recipe for the lobby and must fail with a clear message instead of leaking
    let e = err_text(install(&w, &Repo::Local(w.repo.clone()), &w.gog, &w.work("gog"), 100));
    assert!(e.contains("no usable recipe"), "{e}");
    install(&w, &Repo::Local(w.repo.clone()), &w.steam, &w.work("steam"), 100).unwrap();

    let mut off = w.publish_config(&[100]);
    off.gate.enabled = false;
    assert_eq!(publish::publish(&w.inputs, &w.repo, &off).unwrap().recipes_dropped, 0);
}

#[test]
fn push_and_http_transports() {
    let w = World::new("transport");
    publish::publish(&w.inputs, &w.repo, &w.publish_config(&[100, 101])).unwrap();
    let mirror = w.root.join("mirror");
    let first = push(&w.repo, &Repo::Local(mirror.clone())).unwrap();
    assert!(first.uploaded > 0);
    let second = push(&w.repo, &Repo::Local(mirror.clone())).unwrap();
    assert_eq!((second.uploaded, second.skipped), (0, first.uploaded));

    let base = common::http::serve(common::http::static_files(mirror));
    let repo = Repo::parse(&base, &faf_deltaforge::repo::transport::Opts::default()).unwrap();
    for (name, retail) in w.editions() {
        let work = w.work(name);
        install(&w, &repo, retail, &work, 100).unwrap();
        install(&w, &repo, retail, &work, 101).unwrap();
        assert_verified(&w, retail, &work, 101);
    }
    assert!(err_text(install(&w, &repo, &w.steam, &w.work("x"), 999)).contains("not listed in the signed index"));
    // no version: the channel's newest
    let key = w.root_key();
    let r = client::install(&repo, &InstallOptions { retail_root: &w.gog, work: &w.work("gog"), channel: "stable", version: None, cache_limit: 0, rescan: false, keep_trees: 0, root_key: Some(&key) }).unwrap();
    assert_eq!((r.channel.as_str(), r.version), ("stable", 101));
    let e = err_text(client::install(&repo, &InstallOptions { retail_root: &w.gog, work: &w.work("gog"), channel: "develop", version: None, cache_limit: 0, rescan: false, keep_trees: 0, root_key: Some(&key) }));
    assert!(e.contains("channel 'develop' does not exist"), "{e}");
}

#[test]
fn command_line_end_to_end() {
    let w = World::new("cli");
    let i = &w.inputs;
    let input_args = |v: &mut Vec<String>| {
        for (k, p) in [("--dir", &i.legacy_dir), ("--files-csv", &i.files_csv), ("--logical-csv", &i.logical_csv), ("--derived", &i.derived_csv)] {
            v.extend([k.to_string(), p.display().to_string()]);
        }
        for (b, r) in i.baselines.iter().zip(&i.roots) {
            v.extend(["--baseline".into(), b.display().to_string(), "--roots".into(), r.display().to_string()]);
        }
    };
    let s = |p: &PathBuf| p.display().to_string();
    let mut publish = vec!["publish".into(), "--repo".into(), s(&w.repo), "--versions".into(), "100,101".into(), "--level".into(), "3".into(), "--sign-key".into(), s(&w.keys.join("release.key")), "--leak-report".into(), s(&w.root.join("gate.csv"))];
    input_args(&mut publish);
    run_cli(&publish, true);
    let work = s(&w.work("cli"));
    run_cli(&["install", "--repo", &s(&w.repo), "--retail", &s(&w.gog), "--work", &work, "--version", "101"].map(String::from), false); // no --pubkey
    run_cli(&["install", "--repo", &s(&w.repo), "--pubkey", &s(&w.keys.join("root.pub")), "--retail", &s(&w.gog), "--work", &work, "--version", "101"].map(String::from), true);
    let mut verify = ["verify", "--retail", &s(&w.gog), "--work", &work, "--version", "101"].map(String::from).to_vec();
    input_args(&mut verify);
    run_cli(&verify, true);
    run_cli(&["gc", "--repo", &s(&w.repo), "--check"].map(String::from), true);
    std::fs::remove_file(w.repo.join("channels/stable/manifests/100.json")).unwrap();
    run_cli(&["gc", "--repo", &s(&w.repo), "--check"].map(String::from), false);
}

fn run_cli(args: &[String], expect_ok: bool) {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_faf-deltaforge")).args(args).env_remove("FAF_DELTAFORGE_LEGACY_DIR").env_remove("FAF_DELTAFORGE_BASELINES").env_remove("FAF_DELTAFORGE_ROOTS").output().unwrap();
    assert_eq!(out.status.success(), expect_ok, "{args:?}\nstdout: {}\nstderr: {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
}

fn copy_dir(from: &Path, to: &Path) {
    for e in walkdir::WalkDir::new(from).into_iter().map(|e| e.unwrap()).filter(|e| e.file_type().is_file()) {
        let dst = to.join(e.path().strip_prefix(from).unwrap());
        std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
        std::fs::copy(e.path(), dst).unwrap();
    }
}

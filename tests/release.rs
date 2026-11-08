//! Versions from a source tree (like a checkout of the fa repo) instead of the legacy files.
mod common;

use common::World;
use deltaforge_nx::client::{self, InstallOptions};
use deltaforge_nx::legacy::release::Release;
use deltaforge_nx::publish;
use deltaforge_nx::repo::Repo;
use deltaforge_nx::verify::verify;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Unpack zips into a tree laid out like the fa repo (`lua/...`, `units/...`, `init_faf.lua`).
fn tree(w: &World, name: &str, parts: &[&str], init: &str) -> PathBuf {
    let d = w.root.join(name);
    for p in parts {
        let mut z = zip::ZipArchive::new(std::fs::File::open(w.inputs.legacy_dir.join(p)).unwrap()).unwrap();
        for i in 0..z.len() {
            let mut f = z.by_index(i).unwrap();
            let mut b = vec![];
            f.read_to_end(&mut b).unwrap();
            let dst = d.join(String::from_utf8_lossy(f.name_raw()).into_owned());
            std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
            std::fs::write(dst, b).unwrap();
        }
    }
    std::fs::copy(w.inputs.legacy_dir.join(init), d.join("init_faf.lua")).unwrap();
    d
}

fn install(w: &World, repo: &Path, work: &Path, v: u32) {
    let key = w.root_key();
    client::install(&Repo::Local(repo.into()), &InstallOptions { retail_root: &w.gog, work, channel: "stable", version: Some(v), cache_limit: 0, rescan: false, keep_trees: 0, root_key: Some(&key) }).unwrap();
}

#[test]
fn a_tree_equal_to_the_shipped_files_gives_the_same_manifest() {
    let w = World::new("release-same");
    publish::publish(&w.inputs, &w.repo, &w.publish_config(&[100, 101, 102])).unwrap();
    let legacy102 = std::fs::read(w.repo.join("channels/stable/manifests/102.json")).unwrap();

    // 102 as the deployment would have built it from the repo: the current lua and units parts + init
    let t = tree(&w, "tree-102", &["lua.101.nx2", "units.102.nx2"], "init_faf.102.lua");
    let mut inp = w.inputs.clone();
    inp.releases = vec![Release { version: 102, dir: t, exe: None }];
    let repo2 = w.root.join("repo-tree");
    std::fs::create_dir_all(&repo2).unwrap();
    std::fs::copy(w.repo.join("keys.json"), repo2.join("keys.json")).unwrap();
    publish::publish(&inp, &repo2, &w.publish_config(&[100, 101, 102])).unwrap();
    assert_eq!(std::fs::read(repo2.join("channels/stable/manifests/102.json")).unwrap(), legacy102, "same content, same manifest");
}

#[test]
fn a_new_version_from_a_tree() {
    let w = World::new("release-new");
    // 103: lua with one file changed and one added; no units folder (the units part of 102 stays
    // current, as with the deployment) and no exe (102's stays current)
    let t = tree(&w, "tree-103", &["lua.101.nx2"], "init_faf.102.lua");
    std::fs::write(t.join("lua/new.lua"), common::noise(77, 5_000)).unwrap();
    std::fs::write(t.join("lua/added.lua"), b"-- added in 103").unwrap();
    std::fs::create_dir_all(t.join("props")).unwrap(); // a folder without a part: not shipped
    std::fs::write(t.join("props/p.bp"), b"x").unwrap();
    let mut inp = w.inputs.clone();
    inp.releases = vec![Release { version: 103, dir: t, exe: None }];
    publish::publish(&inp, &w.repo, &w.publish_config(&[101, 102, 103])).unwrap();

    let work = w.work("gog");
    for v in [101, 102, 103] {
        install(&w, &w.repo, &work, v);
        let r = verify(&inp, &w.gog, &work, "stable", v).unwrap();
        assert!(r.ok() && r.exe_ok == Some(true), "{v}: {r:?}");
    }
    let tr = work.join("trees/stable/103");
    assert_eq!(std::fs::read(tr.join("lua/added.lua")).unwrap(), b"-- added in 103");
    assert!(!tr.join("props").exists());
    assert!(tr.join("units/new.dds").exists(), "units inherited from 102");
    // the legacy-only view of 103 is 102: the release really changed it
    assert!(!verify(&w.inputs, &w.gog, &work, "stable", 103).unwrap().ok());
}

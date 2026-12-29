//! The config file through the real binary: a player sets retail / repo / pubkey once, then `install`
//! needs no flags; precedence is flag > environment > config file.
mod common;

use common::{World, VERSIONS};
use faf_deltaforge::publish;
use std::process::{Command, Output};

fn cli(w: &World, config: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_faf-deltaforge"))
        .args(["--config", config.to_str().unwrap()])
        .args(args)
        .env_remove("FAF_DELTAFORGE_RETAIL")
        .env_remove("FAF_DELTAFORGE_WORK")
        .env_remove("FAF_DELTAFORGE_REPO")
        .env_remove("FAF_DELTAFORGE_PUBKEY")
        .current_dir(&w.root)
        .output()
        .unwrap()
}

fn ok(o: &Output) -> String {
    assert!(o.status.success(), "failed: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    assert!(!o.status.success(), "expected failure");
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn install_from_config_only() {
    let w = World::new("config-cli");
    publish::publish(&w.inputs, &w.repo, &w.publish_config(&VERSIONS)).unwrap();
    let cfg = w.root.join("cfg/config.toml");
    let work = w.work("cfg");

    // nothing configured: clear errors that name the fix
    std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
    std::fs::write(&cfg, "").unwrap();
    assert!(err(&cli(&w, &cfg, &["install"])).contains("config set repo"));

    for (k, v) in [("repo", w.repo.to_str().unwrap()), ("pubkey", w.keys.join("root.pub").to_str().unwrap()), ("retail", w.steam.to_str().unwrap()), ("work", work.to_str().unwrap()), ("keep_trees", "0")] {
        ok(&cli(&w, &cfg, &["config", "set", k, v]));
    }
    let shown = ok(&cli(&w, &cfg, &["config", "show"]));
    assert!(shown.contains("keep_trees = 0") && shown.contains(&format!("retail = {}", w.steam.display())), "{shown}");

    // no flags at all
    ok(&cli(&w, &cfg, &["install", "--version", "101"]));
    assert!(work.join("manifests/stable/101.json").exists(), "installed into the configured work dir");

    // an environment variable beats the file, a flag beats both
    let other = w.work("env");
    let o = Command::new(env!("CARGO_BIN_EXE_faf-deltaforge"))
        .args(["--config", cfg.to_str().unwrap(), "install", "--version", "100"])
        .env("FAF_DELTAFORGE_WORK", &other)
        .output()
        .unwrap();
    ok(&o);
    assert!(other.join("manifests/stable/100.json").exists());
    let flagged = w.work("flag");
    let o = Command::new(env!("CARGO_BIN_EXE_faf-deltaforge"))
        .args(["--config", cfg.to_str().unwrap(), "install", "--version", "100", "--work", flagged.to_str().unwrap()])
        .env("FAF_DELTAFORGE_WORK", &other)
        .output()
        .unwrap();
    ok(&o);
    assert!(flagged.join("manifests/stable/100.json").exists());

    // --insecure typed on the command line overrides the configured key, but is never configurable
    ok(&cli(&w, &cfg, &["install", "--version", "100", "--insecure", "--work", w.work("insecure").to_str().unwrap()]));
    assert!(err(&cli(&w, &cfg, &["config", "set", "insecure", "true"])).contains("unknown key"));

    // unset goes back to the default (and the error that names the fix)
    ok(&cli(&w, &cfg, &["config", "unset", "pubkey"]));
    assert!(err(&cli(&w, &cfg, &["install"])).contains("config set pubkey"));
}

/// `install --json`: what a FAF client reads from stdout, and the exit code.
#[test]
fn json_events_for_other_programs() {
    let w = World::new("json-cli");
    publish::publish(&w.inputs, &w.repo, &w.publish_config(&VERSIONS)).unwrap();
    let cfg = w.root.join("config.toml");
    std::fs::write(&cfg, "").unwrap();
    let (repo, key, work) = (w.repo.display().to_string(), w.keys.join("root.pub").display().to_string(), w.work("json").display().to_string());
    let run = |retail: &std::path::Path| {
        let o = cli(&w, &cfg, &["install", "--json", "--version", "101", "--repo", &repo, "--pubkey", &key, "--work", &work, "--retail", retail.to_str().unwrap()]);
        let events: Vec<serde_json::Value> = String::from_utf8(o.stdout).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        (o.status.code(), events)
    };

    let (code, events) = run(&w.steam);
    assert_eq!(code, Some(0));
    let phases: Vec<&str> = events.iter().filter_map(|e| e["phase"].as_str()).collect();
    assert_eq!(phases, ["check_game", "fetch_manifest", "build_files", "finish"]);
    let progress: Vec<_> = events.iter().filter(|e| e["event"] == "progress").collect();
    let (first, last) = (progress[0], progress[progress.len() - 1]);
    assert_eq!((&first["files"], &first["download_bytes"]), (&0.into(), &0.into()));
    assert!(last["files_total"].as_u64().unwrap() > 0);
    assert_eq!(last["files"], last["files_total"]);
    assert_eq!(first["download_bytes_total"], last["download_bytes"], "the expected download is what a fresh install needs");
    let done = events.last().unwrap();
    assert_eq!((&done["event"], &done["version"], &done["channel"]), (&"done".into(), &101.into(), &"stable".into()));
    assert_eq!(done["download_bytes"], last["download_bytes"]);
    assert!(std::path::Path::new(done["tree"].as_str().unwrap()).join("mounts.json").exists());

    // installed already: nothing to download
    let (_, events) = run(&w.steam);
    assert_eq!(events.last().unwrap()["download_bytes"], 0);

    // not a game directory: the player has to act
    let (code, events) = run(&w.root.join("nowhere"));
    assert_eq!((code, &events.last().unwrap()["kind"]), (Some(4), &"game_files".into()));

    // errors before the install starts are events too
    let o = cli(&w, &cfg, &["install", "--json"]);
    let e: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!((o.status.code(), &e["event"], &e["kind"]), (Some(1), &"error".into(), &"other".into()));
    assert!(e["message"].as_str().unwrap().contains("--repo"));
}

#[test]
fn explicit_missing_config_is_an_error_but_show_and_set_create() {
    let w = World::new("config-cli-missing");
    std::fs::create_dir_all(&w.root).unwrap();
    let cfg = w.root.join("new/config.toml");
    assert!(err(&cli(&w, &cfg, &["install", "--insecure"])).contains("reading config"));
    assert!(ok(&cli(&w, &cfg, &["config", "show"])).contains("not created yet"));
    ok(&cli(&w, &cfg, &["config", "set", "channel", "develop"]));
    assert!(cfg.exists());
}

#[test]
fn init_from_flags_and_rerun() {
    let w = World::new("config-cli-init");
    std::fs::create_dir_all(&w.root).unwrap();
    let cfg = w.root.join("new/config.toml");
    let (steam, root_pub) = (w.steam.to_str().unwrap(), w.keys.join("root.pub"));

    // no terminal: missing values are an error and nothing is written
    let e = err(&cli(&w, &cfg, &["init", "--retail", steam]));
    assert!(e.contains("repo is missing"), "{e}");
    assert!(!cfg.exists());

    let out = ok(&cli(&w, &cfg, &["init", "--retail", steam, "--repo", "https://cdn.example/faf", "--pubkey", root_pub.to_str().unwrap()]));
    assert!(out.contains("next: faf-deltaforge install") && out.contains("repo = https://cdn.example/faf"), "{out}");

    // an invalid value is rejected, the existing file stays as it was
    let before = std::fs::read_to_string(&cfg).unwrap();
    assert!(err(&cli(&w, &cfg, &["init", "--pubkey", "abcd"])).contains("pubkey"));
    assert_eq!(std::fs::read_to_string(&cfg).unwrap(), before);

    // rerun with one flag keeps the rest (and needs no others)
    ok(&cli(&w, &cfg, &["init", "--repo", "https://other.example/faf"]));
    let shown = ok(&cli(&w, &cfg, &["config", "show"]));
    assert!(shown.contains("repo = https://other.example/faf") && shown.contains(&format!("retail = {steam}")), "{shown}");
}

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

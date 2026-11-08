//! Push to and install from an S3-compatible bucket (path-style, SigV4) against a mock that checks every
//! signature independently (`common/s3.rs`).
mod common;

use common::s3::MockS3;
use common::World;
use faf_deltaforge::client::{self, InstallOptions};
use faf_deltaforge::publish::{self, push::push};
use faf_deltaforge::repo::transport::{Credentials, Opts, S3Credentials};
use faf_deltaforge::repo::Repo;
use faf_deltaforge::verify::verify;
use std::sync::atomic::Ordering::SeqCst;

const REGION: &str = "eu-test";

fn creds(secret: &str, token: Option<&str>) -> Credentials {
    Credentials::Given(S3Credentials { access_key: "AKIDTEST".into(), secret_key: secret.into(), session_token: token.map(String::from) })
}

fn bucket(endpoint: &str, c: Credentials) -> Repo {
    Repo::parse("s3://faf/releases/main", &Opts { s3_endpoint: Some(endpoint.into()), s3_region: Some(REGION.into()), s3_credentials: c }).unwrap()
}

fn install(w: &World, repo: &Repo, work: &std::path::Path, v: u32) -> anyhow::Result<client::InstallReport> {
    let key = w.root_key();
    client::install(repo, &InstallOptions { retail_root: &w.steam, work, channel: "stable", version: Some(v), cache_limit: 0, rescan: false, keep_trees: 0, root_key: Some(&key) })
}

#[test]
fn push_and_install_through_signed_s3() {
    let w = World::new("s3");
    publish::publish(&w.inputs, &w.repo, &w.publish_config(&[100, 101])).unwrap();
    let (s3, endpoint) = MockS3::start("AKIDTEST", "s3cret", REGION);
    let signed = bucket(&endpoint, creds("s3cret", Some("session-token")));

    // a wrong secret is rejected by the server (push starts with HEAD, whose 403 has no body; a GET shows why)
    let wrong = bucket(&endpoint, creds("wrong", None));
    assert!(format!("{:#}", push(&w.repo, &wrong).unwrap_err()).contains("HTTP 403"));
    let e = format!("{:#}", wrong.get("keys.json", 1 << 20).unwrap_err());
    assert!(e.contains("SignatureDoesNotMatch"), "{e}");
    assert!(s3.objects.lock().unwrap().is_empty());

    // push: everything lands under the prefix; a second push only checks (HEAD) and skips
    let first = push(&w.repo, &signed).unwrap();
    assert!(first.uploaded > 0);
    let keys: Vec<String> = s3.objects.lock().unwrap().keys().cloned().collect();
    assert!(keys.iter().all(|k| k.starts_with("/faf/releases/main/")), "{keys:?}");
    for k in ["channels/stable/index.json", "keys.json", "channels/stable/manifests/100.json", "channels/stable/manifests/101.json"] {
        assert!(keys.contains(&format!("/faf/releases/main/{k}")), "{k} missing");
    }
    assert_eq!(keys.len(), first.uploaded + 4);
    let second = push(&w.repo, &signed).unwrap();
    assert_eq!((second.uploaded, second.skipped), (0, first.uploaded));

    // signed install survives transient 503s (retries) and verifies
    let work = w.work("signed");
    s3.fail_next.store(2, SeqCst);
    install(&w, &signed, &work, 100).unwrap();
    install(&w, &signed, &work, 101).unwrap();
    assert_eq!(s3.fail_next.load(SeqCst), 0);
    assert!(verify(&w.inputs, &w.steam, &work, "stable", 101).unwrap().ok());

    // anonymous: refused by a private bucket, works on a public one
    let anon = bucket(&endpoint, Credentials::Anonymous);
    let e = format!("{:#}", install(&w, &anon, &w.work("anon"), 101).unwrap_err());
    assert!(e.contains("403") && e.contains("AccessDenied"), "{e}");
    s3.public_read.store(true, SeqCst);
    let before = s3.signed_requests.load(SeqCst);
    install(&w, &anon, &w.work("anon"), 101).unwrap();
    assert_eq!(s3.signed_requests.load(SeqCst), before, "anonymous requests carry no signature");
    assert!(verify(&w.inputs, &w.steam, &w.work("anon"), "stable", 101).unwrap().ok());
    // and anonymous writes are still refused
    assert!(format!("{:#}", push(&w.repo, &anon).unwrap_err()).contains("403"));
}

#[test]
fn missing_objects_are_reported_not_retried() {
    let w = World::new("s3-missing");
    let (_s3, endpoint) = MockS3::start("AKIDTEST", "s3cret", REGION);
    let repo = bucket(&endpoint, creds("s3cret", None));
    assert!(!repo.exists("blobs/none").unwrap());
    let t = std::time::Instant::now();
    let e = format!("{:#}", install(&w, &repo, &w.work("x"), 100).unwrap_err());
    assert!(e.contains("not found"), "{e}");
    assert!(t.elapsed().as_secs() < 2, "a 404 must fail fast, not go through the retry backoff");
}

#[test]
fn gc_through_s3_with_paged_listing() {
    use faf_deltaforge::publish::gc::{gc, GcConfig};
    let w = World::new("s3-gc");
    let mut c = w.publish_config(&[100, 101]);
    (c.channel, c.keep) = ("develop".into(), 2);
    publish::publish(&w.inputs, &w.repo, &c).unwrap();
    let (s3, endpoint) = MockS3::start("AKIDTEST", "s3cret", REGION);
    s3.page_size.store(4, SeqCst); // many pages: continuation tokens
    let b = bucket(&endpoint, creds("s3cret", None));
    push(&w.repo, &b).unwrap();
    {
        let mut o = s3.objects.lock().unwrap();
        o.insert("/faf/releases/main/README.txt".into(), b"ours? no".to_vec());
        o.insert("/faf/releases/other/blobs/aa".into(), b"another repository".to_vec());
    }
    let r = gc(&b, &GcConfig { delete: false, grace_secs: 0 }).unwrap();
    assert!(r.complete() && r.unreferenced == 0, "{r:?}");
    assert_eq!((r.foreign.clone(), r.objects), (vec!["README.txt".to_string()], s3.objects.lock().unwrap().len() - 1));

    // retention drops 100; push uploads but never deletes, gc does (after the grace period)
    c.versions = vec![101, 102];
    publish::publish(&w.inputs, &w.repo, &c).unwrap();
    push(&w.repo, &b).unwrap();
    let old = "/faf/releases/main/channels/develop/manifests/100.json";
    assert!(s3.objects.lock().unwrap().contains_key(old));
    let first = gc(&b, &GcConfig { delete: true, grace_secs: 3600 }).unwrap();
    assert!(first.deleted == 0 && first.waiting > 0, "{first:?}");
    assert!(s3.objects.lock().unwrap().contains_key("/faf/releases/main/gc-state.json"));
    let second = gc(&b, &GcConfig { delete: true, grace_secs: 0 }).unwrap();
    assert_eq!((second.deleted, s3.deletes.load(SeqCst)), (first.waiting, first.waiting));
    let o = s3.objects.lock().unwrap().keys().cloned().collect::<Vec<_>>();
    assert!(!o.iter().any(|k| k == old));
    assert!(o.iter().any(|k| k.ends_with("README.txt")) && o.iter().any(|k| k == "/faf/releases/other/blobs/aa"), "foreign objects stay");

    // the bucket still serves both retained builds from scratch
    let key = w.root_key();
    for v in [101, 102] {
        let work = w.work(&format!("fresh-{v}"));
        client::install(&b, &InstallOptions { retail_root: &w.steam, work: &work, channel: "develop", version: Some(v), cache_limit: 0, rescan: false, keep_trees: 0, root_key: Some(&key) }).unwrap();
        assert!(verify(&w.inputs, &w.steam, &work, "develop", v).unwrap().ok());
    }
}

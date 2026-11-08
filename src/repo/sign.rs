//! Repository signing: Ed25519, two levels.
//!
//! - A **root key** (kept offline, its public key is built into / passed to the client) signs `keys.json`:
//!   the list of release public keys that are currently allowed to sign, with an expiry and the repo id.
//! - A **release key** signs `index.json`: repo id, sequence number, issue/expiry time, and the SHA-256 and
//!   size of every published manifest.
//! - Manifests need no signature of their own (their hash is in the signed index), and blobs need none
//!   (their hashes are in the manifests).
//!
//! Both files are an envelope `{payload, key?, sig}`: `payload` is the exact JSON text that was signed
//! (a string, so no canonicalisation is needed), `sig` the hex Ed25519 signature over its bytes, `key` the
//! hex public key of the signer (release key; absent for keys.json, which is signed by the root).
//!
//! The client refuses: bad signatures, unknown release keys, expired files, a different repo id, a lower
//! sequence number than it has seen before (rollback) and manifests whose hash differs from the index.
use anyhow::{anyhow, bail, Context, Result};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

use super::Repo;
use crate::util::hex;

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

fn unhex(s: &str) -> Result<Vec<u8>> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        bail!("bad hex string");
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|e| anyhow!("bad hex: {e}"))).collect()
}

pub fn sha_hex(b: &[u8]) -> String {
    hex(&Sha256::digest(b))
}

#[derive(Serialize, Deserialize)]
pub struct Envelope {
    pub payload: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub sig: String,
}

#[derive(Serialize, Deserialize)]
pub struct KeysPayload {
    pub format: u32,
    pub repo_id: String,
    pub issued: u64,
    pub expires: u64,
    /// hex public keys of the release keys allowed to sign index.json
    pub keys: Vec<String>,
}

/// Most keys.json / index.json may be (the index of the full history is ~100 KB).
pub const MAX_META: u64 = 16 << 20;

/// One published version in the signed index: the plain manifest (`manifests/<v>.json`) and cheaper
/// ways to get the same bytes. Clients check every result against `sha256` and `size`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct IndexEntry {
    /// SHA-256 (hex) and size of the plain manifest
    pub sha256: String,
    pub size: u64,
    /// the manifest as a zstd frame, stored as a blob
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packed: Option<BlobRef>,
    /// the manifest as a zstd patch against the manifest of version `from` (the previous one), as a blob
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta: Option<DeltaRef>,
}

impl IndexEntry {
    pub fn plain(sha256: String, size: u64) -> IndexEntry {
        IndexEntry { sha256, size, packed: None, delta: None }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct BlobRef {
    /// content hash (`sha256:<hex>`) of the blob in `blobs/`
    pub blob: String,
    pub size: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct DeltaRef {
    pub from: String,
    pub blob: String,
    pub size: u64,
}

#[derive(Serialize, Deserialize)]
pub struct IndexPayload {
    pub format: u32,
    pub repo_id: String,
    pub sequence: u64,
    pub issued: u64,
    pub expires: u64,
    /// version -> manifest hash and size
    pub versions: BTreeMap<String, IndexEntry>,
}

pub fn load_signing_key(p: &Path) -> Result<SigningKey> {
    let b = unhex(&std::fs::read_to_string(p).with_context(|| p.display().to_string())?)?;
    let a: [u8; 32] = b.try_into().map_err(|_| anyhow!("{}: secret key must be 32 bytes", p.display()))?;
    Ok(SigningKey::from_bytes(&a))
}

/// Public key from a hex string or from a file holding one.
pub fn load_public_key(s: &str) -> Result<VerifyingKey> {
    let txt = if Path::new(s).is_file() { std::fs::read_to_string(s)? } else { s.to_string() };
    let b = unhex(&txt)?;
    let a: [u8; 32] = b.try_into().map_err(|_| anyhow!("public key must be 32 bytes (64 hex digits)"))?;
    VerifyingKey::from_bytes(&a).map_err(|e| anyhow!("bad public key: {e}"))
}

/// Write `<out>.key` (secret, hex, mode 0600) and `<out>.pub` (public, hex).
pub fn keygen(out: &Path) -> Result<()> {
    let mut seed = [0u8; 32];
    getrandom::getrandom(&mut seed).map_err(|e| anyhow!("no randomness: {e}"))?;
    let sk = SigningKey::from_bytes(&seed);
    let (kp, pp) = (out.with_extension("key"), out.with_extension("pub"));
    if kp.exists() || pp.exists() {
        bail!("{} or {} exists, not overwriting", kp.display(), pp.display());
    }
    if let Some(d) = kp.parent() {
        std::fs::create_dir_all(d)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&kp)?;
        writeln!(f, "{}", hex(&seed))?;
    }
    #[cfg(not(unix))]
    std::fs::write(&kp, format!("{}\n", hex(&seed)))?;
    std::fs::write(&pp, format!("{}\n", hex(sk.verifying_key().as_bytes())))?;
    println!("wrote {} (keep secret) and {}\npublic key: {}", kp.display(), pp.display(), hex(sk.verifying_key().as_bytes()));
    Ok(())
}

fn sign(payload: String, sk: &SigningKey, with_key: bool) -> Envelope {
    let sig = sk.sign(payload.as_bytes());
    Envelope { payload, key: with_key.then(|| hex(sk.verifying_key().as_bytes())), sig: hex(&sig.to_bytes()) }
}

fn check(env: &Envelope, pk: &VerifyingKey) -> Result<()> {
    let sig: [u8; 64] = unhex(&env.sig)?.try_into().map_err(|_| anyhow!("signature must be 64 bytes"))?;
    // strict: rejects non-canonical and small-order encodings (signature malleability)
    pk.verify_strict(env.payload.as_bytes(), &Signature::from_bytes(&sig)).map_err(|_| anyhow!("signature does not verify"))
}

/// Root key signs the list of allowed release keys.
pub fn delegate(root_key: &Path, release_pubs: &[String], repo_id: &str, valid_days: u64, out: &Path) -> Result<()> {
    let root = load_signing_key(root_key)?;
    let keys: Vec<String> = release_pubs.iter().map(|p| load_public_key(p).map(|k| hex(k.as_bytes()))).collect::<Result<_>>()?;
    let t = now();
    let payload = serde_json::to_string(&KeysPayload { format: 1, repo_id: repo_id.into(), issued: t, expires: t + valid_days * 86400, keys })?;
    if let Some(d) = out.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(out, serde_json::to_vec_pretty(&sign(payload, &root, false))?)?;
    println!("wrote {} ({} release keys, valid {valid_days} days, repo id {repo_id})", out.display(), release_pubs.len());
    Ok(())
}

/// Hash and size of every `manifests/<version>.json` in a local repository directory.
pub fn manifest_entries(repo_dir: &Path) -> Result<BTreeMap<String, IndexEntry>> {
    let mut out = BTreeMap::new();
    for f in std::fs::read_dir(repo_dir.join("manifests"))? {
        let p = f?.path();
        let Some(v) = p.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".json")).and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let b = std::fs::read(&p)?;
        out.insert(v.to_string(), IndexEntry::plain(sha_hex(&b), b.len() as u64));
    }
    Ok(out)
}

/// Publisher-side sanity check: the release key must be listed in the repository's keys.json under the
/// same repo id, otherwise every client would reject the index we are about to sign.
pub fn check_delegation(repo_dir: &Path, sk: &SigningKey, repo_id: &str) -> Result<()> {
    let kp = repo_dir.join("keys.json");
    let Ok(b) = std::fs::read(&kp) else {
        eprintln!("warning: {} missing; clients will reject the index until the root key delegates this release key (`delegate`)", kp.display());
        return Ok(());
    };
    let env: Envelope = serde_json::from_slice(&b).with_context(|| kp.display().to_string())?;
    let keys: KeysPayload = serde_json::from_str(&env.payload).with_context(|| kp.display().to_string())?;
    if keys.repo_id != repo_id {
        bail!("{} is for repo id '{}', not '{repo_id}' (--repo-id)", kp.display(), keys.repo_id);
    }
    let me = hex(sk.verifying_key().as_bytes());
    if !keys.keys.contains(&me) {
        bail!("release key {me} is not delegated in {}; run `delegate` with the root key first", kp.display());
    }
    if keys.expires < now() {
        eprintln!("warning: {} has expired; clients will reject the repository until the root key re-delegates", kp.display());
    }
    Ok(())
}

/// The payload of the repository's current signed index, if there is one (unverified: publisher side).
pub fn read_index(repo_dir: &Path) -> Option<IndexPayload> {
    let env: Envelope = serde_json::from_slice(&std::fs::read(repo_dir.join("index.json")).ok()?).ok()?;
    serde_json::from_str(&env.payload).ok()
}

/// Sign an index over `versions`. The sequence is strictly greater than the previous index's (clients
/// reject lower ones as rollback), even if two publishes happen in the same second or the clock moved back.
pub fn make_index(repo_dir: &Path, sk: &SigningKey, repo_id: &str, valid_days: u64, versions: BTreeMap<String, IndexEntry>) -> Result<IndexPayload> {
    let ip = repo_dir.join("index.json");
    let t = now();
    let mut sequence = t;
    if let Ok(b) = std::fs::read(&ip) {
        // an unsigned index (plain version list) has no sequence; anything else must parse
        if let Ok(env) = serde_json::from_slice::<Envelope>(&b) {
            let old: IndexPayload = serde_json::from_str(&env.payload).with_context(|| format!("{}: unreadable signed index", ip.display()))?;
            if old.repo_id != repo_id {
                bail!("{} belongs to repo id '{}', not '{repo_id}'", ip.display(), old.repo_id);
            }
            sequence = sequence.max(old.sequence + 1);
        }
    }
    let p = IndexPayload { format: 1, repo_id: repo_id.into(), sequence, issued: t, expires: t + valid_days * 86400, versions };
    let data = serde_json::to_vec(&sign(serde_json::to_string(&p)?, sk, true))?;
    let tmp = repo_dir.join(".index.json.tmp");
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, &ip)?;
    Ok(p)
}

/// Client side: verify keys.json (root) and index.json (release key), enforce expiry, repo id and
/// sequence (rollback) and remember the highest sequence in `<work>/trust.json`.
pub fn verify_index(repo: &Repo, root: &VerifyingKey, work: &Path) -> Result<IndexPayload> {
    let t = now();
    let kenv: Envelope = serde_json::from_slice(&repo.get("keys.json", MAX_META).context("keys.json (signed key list) missing; is the repository signed?")?).context("keys.json")?;
    check(&kenv, root).context("keys.json: not signed by the trusted root key")?;
    let keys: KeysPayload = serde_json::from_str(&kenv.payload)?;
    if keys.format != 1 {
        bail!("keys.json format {} is not supported by this client", keys.format);
    }
    if keys.expires < t {
        bail!("keys.json expired {} s ago (re-delegate with the root key)", t - keys.expires);
    }
    let ienv: Envelope = serde_json::from_slice(&repo.get("index.json", MAX_META)?).context("index.json (not a signed envelope?)")?;
    let signer = ienv.key.as_deref().ok_or_else(|| anyhow!("index.json has no signer key"))?;
    if !keys.keys.iter().any(|k| k == signer) {
        bail!("index.json is signed by {signer}, which the root key has not delegated");
    }
    check(&ienv, &load_public_key(signer)?).context("index.json")?;
    let idx: IndexPayload = serde_json::from_str(&ienv.payload)?;
    if idx.format != 1 {
        bail!("index.json format {} is not supported by this client", idx.format);
    }
    for (v, e) in &idx.versions {
        let blobs = e.packed.iter().map(|p| &p.blob).chain(e.delta.iter().map(|d| &d.blob));
        if v.parse::<u32>().is_err() || e.delta.as_ref().is_some_and(|d| d.from.parse::<u32>().is_err()) || blobs.clone().any(|b| !crate::util::is_content_hash(b)) {
            bail!("index.json: malformed entry for version {v}");
        }
    }
    if idx.repo_id != keys.repo_id {
        bail!("index.json repo id '{}' differs from keys.json '{}'", idx.repo_id, keys.repo_id);
    }
    if idx.expires < t {
        bail!("index.json expired {} s ago (the publisher must re-sign it)", t - idx.expires);
    }
    // highest sequence seen, per repo id (one work dir may be used with several repositories)
    let tp = work.join("trust.json");
    let mut trust: BTreeMap<String, u64> = match std::fs::read(&tp) {
        Ok(b) => {
            let v: serde_json::Value = serde_json::from_slice(&b).context("trust.json is corrupt; refusing to continue (delete it only if you trust the repository)")?;
            match (v.get("repos"), v["sequence"].as_u64(), v["repo_id"].as_str()) {
                (Some(r), _, _) => serde_json::from_value(r.clone()).context("trust.json")?,
                (None, Some(seq), Some(id)) => BTreeMap::from([(id.to_string(), seq)]), // earlier format
                _ => bail!("trust.json is corrupt; refusing to continue (delete it only if you trust the repository)"),
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(e) => return Err(e).context("trust.json"),
    };
    let seen = trust.get(&idx.repo_id).copied().unwrap_or(0);
    if idx.sequence < seen {
        bail!("rollback: index sequence {} is older than the {} this client has already seen", idx.sequence, seen);
    }
    trust.insert(idx.repo_id.clone(), idx.sequence);
    std::fs::create_dir_all(work)?;
    let tmp = work.join(".trust.json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&serde_json::json!({ "repos": trust }))?)?;
    std::fs::rename(&tmp, &tp)?;
    Ok(idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u8) -> SigningKey {
        SigningKey::from_bytes(&[n; 32])
    }

    #[test]
    fn roundtrip_and_tamper() {
        let sk = key(7);
        let env = sign("{\"a\":1}".into(), &sk, true);
        assert!(check(&env, &sk.verifying_key()).is_ok());
        let mut bad = Envelope { payload: "{\"a\":2}".into(), key: env.key.clone(), sig: env.sig.clone() };
        assert!(check(&bad, &sk.verifying_key()).is_err());
        bad.payload = env.payload.clone();
        assert!(check(&bad, &key(8).verifying_key()).is_err());
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("deltaforge-nx-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("manifests")).unwrap();
        d
    }

    #[test]
    fn index_sequence_is_strictly_increasing_and_lists_all_manifests() {
        let d = scratch("seq");
        std::fs::write(d.join("manifests/3830.json"), b"{}").unwrap();
        std::fs::write(d.join("manifests/.3840.json.1.2.tmp"), b"junk").unwrap();
        let a = make_index(&d, &key(1), "faf", 1, manifest_entries(&d).unwrap()).unwrap();
        std::fs::write(d.join("manifests/3840.json"), b"{}").unwrap();
        let b = make_index(&d, &key(1), "faf", 1, manifest_entries(&d).unwrap()).unwrap();
        assert!(b.sequence > a.sequence, "same-second publishes must still increase the sequence");
        assert_eq!(b.versions.keys().collect::<Vec<_>>(), ["3830", "3840"]);
        assert!(make_index(&d, &key(1), "other", 1, BTreeMap::new()).is_err(), "repo id mismatch");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn delegation_check() {
        let d = scratch("deleg");
        let root = key(1);
        let keys = KeysPayload { format: 1, repo_id: "faf".into(), issued: 0, expires: now() + 100, keys: vec![hex(key(2).verifying_key().as_bytes())] };
        std::fs::write(d.join("keys.json"), serde_json::to_vec(&sign(serde_json::to_string(&keys).unwrap(), &root, false)).unwrap()).unwrap();
        assert!(check_delegation(&d, &key(2), "faf").is_ok());
        assert!(check_delegation(&d, &key(3), "faf").is_err(), "undelegated key");
        assert!(check_delegation(&d, &key(2), "other").is_err(), "repo id");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn rfc8032_vector1() {
        // RFC 8032 section 7.1, test 1 (empty message)
        let sk = SigningKey::from_bytes(&unhex("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60").unwrap().try_into().unwrap());
        assert_eq!(hex(sk.verifying_key().as_bytes()), "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a");
        let sig = sk.sign(b"");
        assert_eq!(hex(&sig.to_bytes()), "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b");
    }
}

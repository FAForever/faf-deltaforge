//! Repository signing: Ed25519, two levels.
//!
//! - A **root key** (kept offline, its public key is built into / passed to the client) signs `keys.json`:
//!   the release public keys that are currently allowed to sign, each with the channels it may sign, an
//!   expiry and the repo id.
//! - A **release key** signs a channel's `index.json`: repo id, channel, sequence number, issue/expiry
//!   time, and the SHA-256 and size of every manifest of the channel.
//! - Manifests need no signature of their own (their hash is in the signed index), and blobs need none
//!   (their hashes are in the manifests).
//!
//! Both files are an envelope `{payload, key?, sig}`: `payload` is the exact JSON text that was signed
//! (a string, so no canonicalisation is needed), `sig` the hex Ed25519 signature over its bytes, `key` the
//! hex public key of the signer (release key; absent for keys.json, which is signed by the root).
//!
//! The client refuses: bad signatures, unknown release keys, keys not delegated for the channel, expired
//! files, a different repo id or channel, a lower sequence number than it has seen before for the channel
//! (rollback) and manifests whose hash differs from the index.
use anyhow::{anyhow, bail, Context, Result};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

use super::format::{check_channel, index_key};
use super::Repo;
use crate::util::hex;

/// Format of keys.json and of channel indexes this code writes and reads.
pub const FORMAT: u32 = 2;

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
    /// strictly increasing with every delegation; clients refuse a lower one than they have seen, so a
    /// mirror cannot undo a re-delegation (the way to revoke a release key) by serving an older keys.json.
    /// 0 in files written before it existed.
    #[serde(default)]
    pub sequence: u64,
    pub issued: u64,
    pub expires: u64,
    /// the release keys allowed to sign channel indexes
    pub keys: Vec<KeyEntry>,
}

/// A delegated release key and the channels it may sign (`*` = all).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct KeyEntry {
    /// hex public key
    pub key: String,
    pub channels: Vec<String>,
}

impl KeyEntry {
    pub fn allows(&self, channel: &str) -> bool {
        self.channels.iter().any(|c| c == "*" || c == channel)
    }
}

impl KeysPayload {
    /// Whether `key` (hex) may sign `channel`.
    pub fn allows(&self, key: &str, channel: &str) -> bool {
        self.keys.iter().any(|k| k.key == key && k.allows(channel))
    }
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
    pub channel: String,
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

/// A release key spec `<public key or file>[=<channel>,<channel>...]`; without channels the key may sign
/// all channels.
pub fn parse_release_spec(spec: &str) -> Result<KeyEntry> {
    let (k, chans) = match spec.rsplit_once('=') {
        Some((k, c)) => (k, c.split(',').map(str::trim).filter(|c| !c.is_empty()).map(String::from).collect::<Vec<_>>()),
        None => (spec, vec!["*".to_string()]),
    };
    if chans.is_empty() {
        bail!("release key {k}: empty channel list");
    }
    for c in chans.iter().filter(|c| *c != "*") {
        check_channel(c)?;
    }
    Ok(KeyEntry { key: hex(load_public_key(k)?.as_bytes()), channels: chans })
}

/// Root key signs the list of allowed release keys (specs: see [`parse_release_spec`]).
pub fn delegate(root_key: &Path, release_specs: &[String], repo_id: &str, valid_days: u64, out: &Path) -> Result<()> {
    let root = load_signing_key(root_key)?;
    let keys: Vec<KeyEntry> = release_specs.iter().map(|p| parse_release_spec(p)).collect::<Result<_>>()?;
    let t = now();
    // above the previous keys.json's sequence even within one second or with the clock moved back
    let mut sequence = t;
    if let Ok(b) = std::fs::read(out) {
        let env: Envelope = serde_json::from_slice(&b).with_context(|| format!("{}: unreadable; move it away to start over", out.display()))?;
        check(&env, &root.verifying_key()).with_context(|| format!("{}: not signed by this root key", out.display()))?;
        let old: KeysPayload = serde_json::from_str(&env.payload).with_context(|| out.display().to_string())?;
        if old.repo_id != repo_id {
            bail!("{} is for repo id '{}', not '{repo_id}'", out.display(), old.repo_id);
        }
        sequence = sequence.max(old.sequence + 1);
    }
    let payload = serde_json::to_string(&KeysPayload { format: FORMAT, repo_id: repo_id.into(), sequence, issued: t, expires: t + valid_days * 86400, keys: keys.clone() })?;
    if let Some(d) = out.parent() {
        std::fs::create_dir_all(d)?;
    }
    crate::util::write_atomic(out, &serde_json::to_vec_pretty(&sign(payload, &root, false))?)?;
    println!("wrote {} (sequence {sequence}, valid {valid_days} days, repo id {repo_id})", out.display());
    for k in &keys {
        println!("  release key {} may sign: {}", k.key, k.channels.join(", "));
    }
    Ok(())
}

/// Hash and size of every manifest of `channel` in a local repository directory.
pub fn manifest_entries(repo_dir: &Path, channel: &str) -> Result<BTreeMap<String, IndexEntry>> {
    let mut out = BTreeMap::new();
    let dir = repo_dir.join(super::format::channel_dir(channel)).join("manifests");
    if !dir.exists() {
        return Ok(out);
    }
    for f in std::fs::read_dir(dir)? {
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
/// same repo id and for the channel, otherwise every client would reject the index we are about to sign.
pub fn check_delegation(repo_dir: &Path, sk: &SigningKey, repo_id: &str, channel: &str) -> Result<()> {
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
    if keys.format != FORMAT {
        bail!("{} has format {}, this publisher writes {FORMAT}; run `delegate` again", kp.display(), keys.format);
    }
    let me = hex(sk.verifying_key().as_bytes());
    if !keys.keys.iter().any(|k| k.key == me) {
        bail!("release key {me} is not delegated in {}; run `delegate` with the root key first", kp.display());
    }
    if !keys.allows(&me, channel) {
        bail!("release key {me} is not delegated for channel '{channel}' in {}", kp.display());
    }
    if keys.expires < now() {
        eprintln!("warning: {} has expired; clients will reject the repository until the root key re-delegates", kp.display());
    }
    Ok(())
}

/// The payload of a channel's current signed index, if there is one (unverified: publisher side).
pub fn read_index(repo_dir: &Path, channel: &str) -> Option<IndexPayload> {
    let env: Envelope = serde_json::from_slice(&std::fs::read(repo_dir.join(index_key(channel))).ok()?).ok()?;
    serde_json::from_str(&env.payload).ok()
}

/// Sign a channel index over `versions`. The sequence is strictly greater than the previous index's
/// (clients reject lower ones as rollback), even if two publishes happen in the same second or the clock
/// moved back.
pub fn make_index(repo_dir: &Path, channel: &str, sk: &SigningKey, repo_id: &str, valid_days: u64, versions: BTreeMap<String, IndexEntry>) -> Result<IndexPayload> {
    let ip = repo_dir.join(index_key(channel));
    std::fs::create_dir_all(ip.parent().expect("channel dir"))?;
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
    let p = IndexPayload { format: FORMAT, repo_id: repo_id.into(), channel: channel.into(), sequence, issued: t, expires: t + valid_days * 86400, versions };
    crate::util::write_atomic(&ip, &serde_json::to_vec(&sign(serde_json::to_string(&p)?, sk, true))?)?;
    Ok(p)
}

/// Client side: verify keys.json (root) and the channel's index.json (a release key delegated for the
/// channel), enforce expiry, repo id, channel and sequence (rollback) and remember the highest sequence
/// per repo id and channel in `<work>/trust.json`.
pub fn verify_index(repo: &Repo, root: &VerifyingKey, work: &Path, channel: &str) -> Result<IndexPayload> {
    check_channel(channel)?;
    let t = now();
    let kenv: Envelope = serde_json::from_slice(&repo.get("keys.json", MAX_META).context("keys.json (signed key list) missing; is the repository signed?")?).context("keys.json")?;
    check(&kenv, root).context("keys.json: not signed by the trusted root key")?;
    let keys: KeysPayload = serde_json::from_str(&kenv.payload)?;
    if keys.format != FORMAT {
        bail!("keys.json format {} is not supported by this client", keys.format);
    }
    if keys.expires < t {
        bail!("keys.json expired {} s ago (re-delegate with the root key)", t - keys.expires);
    }
    let ik = index_key(channel);
    let ib = repo.get(&ik, MAX_META).map_err(|e| if e.is::<super::transport::NotFound>() { anyhow!("channel '{channel}' does not exist in {} ({e})", repo.describe()) } else { e })?;
    let ienv: Envelope = serde_json::from_slice(&ib).with_context(|| format!("{ik} (not a signed envelope?)"))?;
    let signer = ienv.key.as_deref().ok_or_else(|| anyhow!("{ik} has no signer key"))?;
    if !keys.keys.iter().any(|k| k.key == signer) {
        bail!("{ik} is signed by {signer}, which the root key has not delegated");
    }
    if !keys.allows(signer, channel) {
        bail!("{ik} is signed by {signer}, which the root key has not delegated for channel '{channel}'");
    }
    check(&ienv, &load_public_key(signer)?).with_context(|| ik.clone())?;
    let idx: IndexPayload = serde_json::from_str(&ienv.payload)?;
    if idx.format != FORMAT {
        bail!("index format {} is not supported by this client", idx.format);
    }
    if idx.channel != channel {
        bail!("{ik} is the index of channel '{}', not '{channel}'", idx.channel);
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
    // highest sequence seen, per repo id and channel (one work dir may be used with several)
    let tp = work.join("trust.json");
    let mut trust: BTreeMap<String, u64> = match std::fs::read(&tp) {
        Ok(b) => {
            let v: serde_json::Value = serde_json::from_slice(&b).context("trust.json is corrupt; refusing to continue (delete it only if you trust the repository)")?;
            match (v.get("repos"), v["sequence"].as_u64(), v["repo_id"].as_str()) {
                (Some(r), _, _) => serde_json::from_value(r.clone()).context("trust.json")?,
                (None, Some(_), Some(_)) => BTreeMap::new(), // earlier format, before channels
                _ => bail!("trust.json is corrupt; refusing to continue (delete it only if you trust the repository)"),
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(e) => return Err(e).context("trust.json"),
    };
    // keys.json under "<repo>/.keys" (a channel name never starts with '.')
    let kkey = format!("{}/.keys", keys.repo_id);
    let kseen = trust.get(&kkey).copied().unwrap_or(0);
    if keys.sequence < kseen {
        bail!("rollback: keys.json sequence {} is older than the {kseen} this client has already seen (an old key delegation is being replayed)", keys.sequence);
    }
    let tkey = format!("{}/{channel}", idx.repo_id);
    let seen = trust.get(&tkey).copied().unwrap_or(0);
    if idx.sequence < seen {
        bail!("rollback: index sequence {} of channel '{channel}' is older than the {} this client has already seen", idx.sequence, seen);
    }
    trust.insert(kkey, keys.sequence);
    trust.insert(tkey, idx.sequence);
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
        std::fs::create_dir_all(d.join("channels/stable/manifests")).unwrap();
        d
    }

    #[test]
    fn index_sequence_is_strictly_increasing_and_lists_all_manifests() {
        let d = scratch("seq");
        let m = d.join("channels/stable/manifests");
        std::fs::write(m.join("3830.json"), b"{}").unwrap();
        std::fs::write(m.join(".3840.json.1.2.tmp"), b"junk").unwrap();
        let a = make_index(&d, "stable", &key(1), "faf", 1, manifest_entries(&d, "stable").unwrap()).unwrap();
        std::fs::write(m.join("3840.json"), b"{}").unwrap();
        let b = make_index(&d, "stable", &key(1), "faf", 1, manifest_entries(&d, "stable").unwrap()).unwrap();
        assert!(b.sequence > a.sequence, "same-second publishes must still increase the sequence");
        assert_eq!(b.versions.keys().collect::<Vec<_>>(), ["3830", "3840"]);
        assert_eq!(b.channel, "stable");
        assert!(make_index(&d, "stable", &key(1), "other", 1, BTreeMap::new()).is_err(), "repo id mismatch");
        assert!(manifest_entries(&d, "develop").unwrap().is_empty(), "a channel without manifests");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn delegation_check() {
        let d = scratch("deleg");
        let root = key(1);
        let entry = |n: u8, chans: &[&str]| KeyEntry { key: hex(key(n).verifying_key().as_bytes()), channels: chans.iter().map(|c| c.to_string()).collect() };
        let keys = KeysPayload { format: FORMAT, repo_id: "faf".into(), sequence: 1, issued: 0, expires: now() + 100, keys: vec![entry(2, &["*"]), entry(4, &["develop"])] };
        std::fs::write(d.join("keys.json"), serde_json::to_vec(&sign(serde_json::to_string(&keys).unwrap(), &root, false)).unwrap()).unwrap();
        assert!(check_delegation(&d, &key(2), "faf", "stable").is_ok());
        assert!(check_delegation(&d, &key(3), "faf", "stable").is_err(), "undelegated key");
        assert!(check_delegation(&d, &key(2), "other", "stable").is_err(), "repo id");
        assert!(check_delegation(&d, &key(4), "faf", "develop").is_ok());
        let e = check_delegation(&d, &key(4), "faf", "stable").unwrap_err().to_string();
        assert!(e.contains("not delegated for channel 'stable'"), "{e}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn release_specs() {
        let pk = hex(key(5).verifying_key().as_bytes());
        assert_eq!(parse_release_spec(&pk).unwrap().channels, ["*"]);
        let e = parse_release_spec(&format!("{pk}=develop,beta")).unwrap();
        assert_eq!((e.key.as_str(), e.channels.clone()), (pk.as_str(), vec!["develop".to_string(), "beta".to_string()]));
        assert!(e.allows("beta") && !e.allows("stable"));
        assert!(parse_release_spec(&format!("{pk}=")).is_err());
        assert!(parse_release_spec(&format!("{pk}=../x")).is_err());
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

//! Repository access: local directory, plain HTTP(S) and S3-compatible object storage.
//!
//! A repository is just `index.json`, `manifests/<v>.json` and `blobs/<hex>`, so a transport only needs
//! get / exists / put by key. S3 uses path-style URLs (`<endpoint>/<bucket>/<prefix>/<key>`) and AWS
//! Signature V4 when credentials are present (AWS_ACCESS_KEY_ID / AWS_SECRET_ACCESS_KEY, optional
//! AWS_SESSION_TOKEN); without credentials requests are anonymous (public bucket).
use anyhow::{anyhow, bail, Context, Result};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::time::Duration;

use crate::util::hex;

/// A missing object (HTTP 404 / no such file). Typed so callers do not have to match error text.
#[derive(Debug)]
pub struct NotFound(pub String);

impl std::fmt::Display for NotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "not found: {}", self.0)
    }
}

impl std::error::Error for NotFound {}

/// An object larger than the caller allows (e.g. more than the signed manifest says). Never retried.
#[derive(Debug)]
pub struct TooLarge {
    pub key: String,
    pub max: u64,
}

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} is larger than the {} bytes expected", self.key, self.max)
    }
}

impl std::error::Error for TooLarge {}

/// Most an error response body may be (it only goes into the message).
const MAX_ERROR_BODY: u64 = 64 << 10;

#[derive(Clone)]
pub struct S3 {
    endpoint: String, // scheme://host[:port], no trailing slash
    host: String,
    bucket: String,
    prefix: String, // "" or "a/b" (no slashes at the ends)
    region: String,
    creds: Option<S3Credentials>,
}

#[derive(Clone)]
pub enum Repo {
    Local(PathBuf),
    Http { base: String },
    S3(S3),
}

#[derive(Default)]
pub struct Opts {
    pub s3_endpoint: Option<String>,
    pub s3_region: Option<String>,
    pub s3_credentials: Credentials,
}

/// Where S3 credentials come from.
#[derive(Clone, Debug, Default)]
pub enum Credentials {
    /// AWS_ACCESS_KEY_ID / AWS_SECRET_ACCESS_KEY (+ AWS_SESSION_TOKEN); anonymous if unset
    #[default]
    FromEnv,
    Anonymous,
    Given(S3Credentials),
}

#[derive(Clone, Debug)]
pub struct S3Credentials {
    pub access_key: String,
    pub secret_key: String,
    pub session_token: Option<String>,
}

impl S3Credentials {
    pub fn from_env() -> Option<S3Credentials> {
        match (std::env::var("AWS_ACCESS_KEY_ID"), std::env::var("AWS_SECRET_ACCESS_KEY")) {
            (Ok(a), Ok(s)) if !a.is_empty() => Some(S3Credentials { access_key: a, secret_key: s, session_token: std::env::var("AWS_SESSION_TOKEN").ok().filter(|t| !t.is_empty()) }),
            _ => None,
        }
    }
}

impl Repo {
    /// `path`, `http(s)://host/base`, or `s3://bucket/prefix`.
    pub fn parse(spec: &str, o: &Opts) -> Result<Repo> {
        if let Some(rest) = spec.strip_prefix("s3://") {
            let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
            if bucket.is_empty() {
                bail!("s3 url needs a bucket: s3://bucket/prefix");
            }
            let region = o.s3_region.clone().or_else(|| std::env::var("AWS_REGION").ok()).or_else(|| std::env::var("AWS_DEFAULT_REGION").ok()).unwrap_or_else(|| "us-east-1".into());
            let endpoint = o
                .s3_endpoint
                .clone()
                .or_else(|| std::env::var("AWS_ENDPOINT_URL").ok())
                .unwrap_or_else(|| format!("https://s3.{region}.amazonaws.com"));
            let endpoint = endpoint.trim_end_matches('/').to_string();
            let Some((scheme, host)) = endpoint.split_once("://") else {
                bail!("s3 endpoint {endpoint:?} needs a scheme (https://host[:port])");
            };
            if !matches!(scheme, "http" | "https") || host.is_empty() || host.contains('/') {
                bail!("s3 endpoint {endpoint:?} must be http(s)://host[:port] without a path");
            }
            let host = host.to_string();
            let creds = match &o.s3_credentials {
                Credentials::FromEnv => S3Credentials::from_env(),
                Credentials::Anonymous => None,
                Credentials::Given(c) => Some(c.clone()),
            };
            Ok(Repo::S3(S3 { endpoint, host, bucket: bucket.to_string(), prefix: prefix.trim_matches('/').to_string(), region, creds }))
        } else if spec.starts_with("http://") || spec.starts_with("https://") {
            Ok(Repo::Http { base: spec.trim_end_matches('/').to_string() })
        } else {
            Ok(Repo::Local(PathBuf::from(spec)))
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Repo::Local(p) => p.display().to_string(),
            Repo::Http { base } => base.clone(),
            Repo::S3(s) => format!("s3://{}/{} via {} ({})", s.bucket, s.prefix, s.endpoint, if s.creds.is_some() { "signed" } else { "anonymous" }),
        }
    }

    /// Fetch one object of at most `max` bytes. Errors: [`NotFound`], [`TooLarge`] (both typed, so
    /// callers can tell them apart), or transport errors after retries.
    pub fn get(&self, key: &str, max: u64) -> Result<Vec<u8>> {
        match self {
            Repo::Local(p) => {
                let f = p.join(key);
                let md = std::fs::metadata(&f).map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { NotFound(key.to_string()).into() } else { anyhow::Error::from(e) })?;
                if md.len() > max {
                    return Err(TooLarge { key: key.into(), max }.into());
                }
                let mut b = Vec::with_capacity(md.len() as usize);
                std::io::Read::read_to_end(&mut std::io::Read::take(std::fs::File::open(&f)?, max + 1), &mut b)?;
                if b.len() as u64 > max {
                    return Err(TooLarge { key: key.into(), max }.into());
                }
                Ok(b)
            }
            Repo::Http { base } => http("GET", &format!("{base}/{key}"), &[], None, max).map(|r| r.1),
            Repo::S3(s) => s.request("GET", key, None, max).map(|r| r.1),
        }
    }

    pub fn exists(&self, key: &str) -> Result<bool> {
        let r = match self {
            Repo::Local(p) => return Ok(p.join(key).exists()),
            Repo::Http { base } => http("HEAD", &format!("{base}/{key}"), &[], None, 0),
            Repo::S3(s) => s.request("HEAD", key, None, 0),
        };
        match r {
            Ok(_) => Ok(true),
            Err(e) if e.is::<NotFound>() => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        match self {
            Repo::Local(p) => {
                let f = p.join(key);
                std::fs::create_dir_all(f.parent().unwrap())?;
                let tmp = f.with_file_name(format!(".{}.part", f.file_name().unwrap_or_default().to_string_lossy()));
                std::fs::write(&tmp, data)?;
                std::fs::rename(tmp, f)?;
                Ok(())
            }
            Repo::Http { .. } => bail!("uploading to a plain http repository is not supported (use s3:// or a directory)"),
            Repo::S3(s) => s.request("PUT", key, Some(data), MAX_ERROR_BODY).map(|_| ()),
        }
    }
}

/// One shared agent so connections are pooled (keep-alive) across the parallel downloads.
fn agent() -> ureq::Agent {
    static A: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    A.get_or_init(new_agent).clone()
}

fn new_agent() -> ureq::Agent {
    ureq::Agent::new_with_config(ureq::Agent::config_builder().http_status_as_error(false).timeout_connect(Some(Duration::from_secs(15))).timeout_global(Some(Duration::from_secs(600))).build())
}

/// One request with retries on network errors and 5xx/429. Returns (status, body). A successful response
/// body over `max` bytes fails with [`TooLarge`] without being read further.
fn http(method: &str, url: &str, headers: &[(String, String)], body: Option<&[u8]>, max: u64) -> Result<(u16, Vec<u8>)> {
    let ag = agent();
    let mut last = anyhow!("no attempt");
    for attempt in 0..5u32 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(300 * (1 << attempt)));
        }
        let res = (|| -> Result<(u16, Vec<u8>)> {
            let mut resp = match method {
                "GET" => apply(ag.get(url), headers).call()?,
                "HEAD" => apply(ag.head(url), headers).call()?,
                "PUT" => apply(ag.put(url), headers).send(body.unwrap_or(&[]))?,
                m => bail!("method {m}"),
            };
            let st = resp.status().as_u16();
            if method == "HEAD" {
                return Ok((st, vec![]));
            }
            let limit = if (200..300).contains(&st) { max } else { MAX_ERROR_BODY };
            let too_large = || anyhow::Error::from(TooLarge { key: url.to_string(), max: limit });
            let announced = resp.headers().get("content-length").and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
            if announced.is_some_and(|n| n > limit) && (200..300).contains(&st) {
                return Err(too_large());
            }
            // ureq fails a body that *reaches* its limit, so allow one byte more and check ourselves
            match resp.body_mut().with_config().limit(limit.saturating_add(1)).read_to_vec() {
                Ok(d) if d.len() as u64 > limit && (200..300).contains(&st) => Err(too_large()),
                Ok(d) => Ok((st, d)),
                Err(ureq::Error::BodyExceedsLimit(_)) if (200..300).contains(&st) => Err(too_large()),
                Err(ureq::Error::BodyExceedsLimit(_)) => Ok((st, b"(error body too large)".to_vec())),
                Err(e) => Err(e.into()),
            }
        })();
        match res {
            Ok((st, d)) if (200..300).contains(&st) => return Ok((st, d)),
            Ok((404, _)) if method != "PUT" => return Err(NotFound(url.to_string()).into()),
            Ok((st, d)) if st == 429 || st >= 500 => last = anyhow!("{method} {url}: HTTP {st} {}", String::from_utf8_lossy(&d[..d.len().min(200)])),
            Ok((st, d)) => bail!("{method} {url}: HTTP {st} {}", String::from_utf8_lossy(&d[..d.len().min(300)])),
            Err(e) if e.is::<TooLarge>() => return Err(e),
            Err(e) => last = anyhow!("{method} {url}: {e}"),
        }
    }
    Err(last).context("giving up after retries")
}

fn apply<B>(mut r: ureq::RequestBuilder<B>, headers: &[(String, String)]) -> ureq::RequestBuilder<B> {
    for (k, v) in headers {
        r = r.header(k.as_str(), v.as_str());
    }
    r
}

impl S3 {
    fn request(&self, method: &str, key: &str, body: Option<&[u8]>, max: u64) -> Result<(u16, Vec<u8>)> {
        let path = if self.prefix.is_empty() { format!("/{}/{}", self.bucket, key) } else { format!("/{}/{}/{}", self.bucket, self.prefix, key) };
        let url = format!("{}{}", self.endpoint, encode_path(&path));
        let headers = match &self.creds {
            None => vec![],
            Some(c) => sign(method, &self.host, &encode_path(&path), &self.region, &c.access_key, &c.secret_key, c.session_token.as_deref(), body.unwrap_or(&[]), &amz_now()),
        };
        http(method, &url, &headers, body, max)
    }
}

fn encode_path(p: &str) -> String {
    let mut o = String::new();
    for b in p.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => o.push(b as char),
            _ => o.push_str(&format!("%{b:02X}")),
        }
    }
    o
}

fn hmac(key: &[u8], msg: &[u8]) -> Vec<u8> {
    let mut k = if key.len() > 64 { Sha256::digest(key).to_vec() } else { key.to_vec() };
    k.resize(64, 0);
    let mut inner = Sha256::new();
    inner.update(k.iter().map(|b| b ^ 0x36).collect::<Vec<_>>());
    inner.update(msg);
    let mut outer = Sha256::new();
    outer.update(k.iter().map(|b| b ^ 0x5c).collect::<Vec<_>>());
    outer.update(inner.finalize());
    outer.finalize().to_vec()
}

/// "YYYYMMDDTHHMMSSZ" for the current time (UTC).
fn amz_now() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    amz_time(secs)
}

fn amz_time(secs: i64) -> String {
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // civil from days (Howard Hinnant)
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// AWS Signature V4 headers for an S3 request without query string.
#[allow(clippy::too_many_arguments)]
fn sign(method: &str, host: &str, canon_path: &str, region: &str, ak: &str, sk: &str, token: Option<&str>, body: &[u8], now: &str) -> Vec<(String, String)> {
    let date = &now[..8];
    let payload = hex(&Sha256::digest(body));
    let mut hdrs: Vec<(String, String)> = vec![("host".into(), host.into()), ("x-amz-content-sha256".into(), payload.clone()), ("x-amz-date".into(), now.into())];
    if let Some(t) = token {
        hdrs.push(("x-amz-security-token".into(), t.into()));
    }
    hdrs.sort();
    let canon_headers: String = hdrs.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let signed = hdrs.iter().map(|h| h.0.as_str()).collect::<Vec<_>>().join(";");
    let creq = format!("{method}\n{canon_path}\n\n{canon_headers}\n{signed}\n{payload}");
    let scope = format!("{date}/{region}/s3/aws4_request");
    let sts = format!("AWS4-HMAC-SHA256\n{now}\n{scope}\n{}", hex(&Sha256::digest(creq.as_bytes())));
    let k = hmac(&hmac(&hmac(&hmac(format!("AWS4{sk}").as_bytes(), date.as_bytes()), region.as_bytes()), b"s3"), b"aws4_request");
    let sig = hex(&hmac(&k, sts.as_bytes()));
    let mut out: Vec<(String, String)> = hdrs.into_iter().filter(|h| h.0 != "host").collect();
    out.push(("authorization".into(), format!("AWS4-HMAC-SHA256 Credential={ak}/{scope}, SignedHeaders={signed}, Signature={sig}")));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // Example from the AWS S3 SigV4 documentation: GET /test.txt with Range, AKIAIOSFODNN7EXAMPLE, 20130524.
    // We sign without the range header, so check the primitives instead: HMAC and the time format.
    #[test]
    fn parse_repository_specs() {
        let o = Opts { s3_endpoint: Some("http://127.0.0.1:9000/".into()), s3_region: Some("eu-1".into()), s3_credentials: Credentials::Anonymous };
        match Repo::parse("s3://bucket/a/b/", &o).unwrap() {
            Repo::S3(s) => {
                assert_eq!((s.endpoint.as_str(), s.host.as_str(), s.bucket.as_str(), s.prefix.as_str(), s.region.as_str()), ("http://127.0.0.1:9000", "127.0.0.1:9000", "bucket", "a/b", "eu-1"));
            }
            _ => panic!("not s3"),
        }
        assert!(Repo::parse("s3:///x", &o).is_err(), "bucket required");
        for bad in ["127.0.0.1:9000", "ftp://host", "https://host/path"] {
            let o = Opts { s3_endpoint: Some(bad.into()), ..Opts::default() };
            assert!(Repo::parse("s3://b", &o).is_err(), "{bad}");
        }
        assert!(matches!(Repo::parse("https://cdn.example/faf/", &Opts::default()).unwrap(), Repo::Http { base } if base == "https://cdn.example/faf"));
        assert!(matches!(Repo::parse("work/repo", &Opts::default()).unwrap(), Repo::Local(_)));
    }

    #[test]
    fn encode_path_keeps_unreserved_only() {
        assert_eq!(encode_path("/b/p q/ä+x"), "/b/p%20q/%C3%A4%2Bx");
    }

    #[test]
    fn hmac_rfc4231_case2() {
        assert_eq!(hex(&hmac(b"Jefe", b"what do ya want for nothing?")), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
    }

    #[test]
    fn time_format() {
        assert_eq!(amz_time(1369353600), "20130524T000000Z");
        assert_eq!(amz_time(1709210096), "20240229T123456Z");
    }

    #[test]
    fn signing_key_aws_example() {
        // AWS documentation: signing key for wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY, 20130524, us-east-1, s3
        let k = hmac(&hmac(&hmac(&hmac(b"AWS4wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY", b"20130524"), b"us-east-1"), b"s3"), b"aws4_request");
        let sts = "AWS4-HMAC-SHA256\n20130524T000000Z\n20130524/us-east-1/s3/aws4_request\n7344ae5b7ee6c3e7e6b0fe0640412a37625d1fbfff95c48bbb2dc43964946972";
        assert_eq!(hex(&hmac(&k, sts.as_bytes())), "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41");
    }
}

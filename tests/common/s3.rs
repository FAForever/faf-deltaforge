//! A mock S3 (path-style) that checks AWS Signature V4 independently of the library's signer: every
//! signed request is re-canonicalised from what actually arrived on the wire.
use super::http::{serve, Request, Response};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

pub struct MockS3 {
    access_key: String,
    secret_key: String,
    region: String,
    /// path ("/bucket/key") -> content
    pub objects: Mutex<HashMap<String, Vec<u8>>>,
    /// anonymous GET/HEAD allowed
    pub public_read: AtomicBool,
    /// answer the next N requests with 503 (to exercise retries)
    pub fail_next: AtomicUsize,
    pub signed_requests: AtomicUsize,
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn hmac(key: &[u8], msg: &[u8]) -> Vec<u8> {
    let mut k = key.to_vec();
    if k.len() > 64 {
        k = Sha256::digest(&k).to_vec();
    }
    k.resize(64, 0);
    let ipad: Vec<u8> = k.iter().map(|b| b ^ 0x36).chain(msg.iter().copied()).collect();
    let inner = Sha256::digest(&ipad);
    let opad: Vec<u8> = k.iter().map(|b| b ^ 0x5c).chain(inner.iter().copied()).collect();
    Sha256::digest(&opad).to_vec()
}

impl MockS3 {
    /// Start the mock; returns it and its endpoint URL.
    pub fn start(access_key: &str, secret_key: &str, region: &str) -> (Arc<MockS3>, String) {
        let s3 = Arc::new(MockS3 {
            access_key: access_key.into(),
            secret_key: secret_key.into(),
            region: region.into(),
            objects: Mutex::new(HashMap::new()),
            public_read: AtomicBool::new(false),
            fail_next: AtomicUsize::new(0),
            signed_requests: AtomicUsize::new(0),
        });
        let me = s3.clone();
        let url = serve(move |req| me.handle(req));
        (s3, url)
    }

    /// Ok(()) if the request carries a valid signature; Err(reason) otherwise.
    fn check_signature(&self, req: &Request, auth: &str) -> Result<(), String> {
        let rest = auth.strip_prefix("AWS4-HMAC-SHA256 ").ok_or("not SigV4")?;
        let field = |name: &str| rest.split(", ").find_map(|p| p.strip_prefix(name)).ok_or(format!("no {name}"));
        let (cred, signed, sig) = (field("Credential=")?, field("SignedHeaders=")?, field("Signature=")?);
        let c: Vec<&str> = cred.split('/').collect();
        if c.len() != 5 || c[0] != self.access_key || c[2] != self.region || c[3] != "s3" || c[4] != "aws4_request" {
            return Err(format!("bad credential scope {cred}"));
        }
        let amz_date = req.header("x-amz-date").ok_or("no x-amz-date")?;
        if !amz_date.starts_with(c[1]) {
            return Err("date mismatch".into());
        }
        let names: Vec<&str> = signed.split(';').collect();
        for must in ["host", "x-amz-content-sha256", "x-amz-date"] {
            if !names.contains(&must) {
                return Err(format!("{must} not signed"));
            }
        }
        let payload = req.header("x-amz-content-sha256").ok_or("no payload hash")?;
        if payload != hex(&Sha256::digest(&req.body)) {
            return Err("payload hash mismatch".into());
        }
        let mut canon = String::new();
        for n in &names {
            canon += &format!("{n}:{}\n", req.header(n).ok_or(format!("signed header {n} missing"))?);
        }
        let creq = format!("{}\n{}\n\n{canon}\n{signed}\n{payload}", req.method, req.path);
        let scope = format!("{}/{}/s3/aws4_request", c[1], self.region);
        let sts = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}", hex(&Sha256::digest(creq.as_bytes())));
        let key = hmac(&hmac(&hmac(&hmac(format!("AWS4{}", self.secret_key).as_bytes(), c[1].as_bytes()), self.region.as_bytes()), b"s3"), b"aws4_request");
        if hex(&hmac(&key, sts.as_bytes())) != sig {
            return Err("SignatureDoesNotMatch".into());
        }
        Ok(())
    }

    fn handle(&self, req: Request) -> Response {
        if self.fail_next.load(SeqCst) > 0 {
            self.fail_next.fetch_sub(1, SeqCst);
            return Response::new(503, "SlowDown");
        }
        let signed = match req.header("authorization") {
            Some(a) => match self.check_signature(&req, a) {
                Ok(()) => true,
                Err(e) => return Response::new(403, e),
            },
            None => false,
        };
        if signed {
            self.signed_requests.fetch_add(1, SeqCst);
        } else if req.method == "PUT" || !self.public_read.load(SeqCst) {
            return Response::new(403, "AccessDenied");
        }
        let mut objects = self.objects.lock().unwrap();
        match req.method.as_str() {
            "GET" | "HEAD" => match objects.get(&req.path) {
                Some(b) => Response::new(200, b.clone()),
                None => Response::new(404, "NoSuchKey"),
            },
            "PUT" => {
                objects.insert(req.path, req.body);
                Response::new(200, "")
            }
            _ => Response::new(405, ""),
        }
    }
}

//! A minimal HTTP/1.1 server for tests (keep-alive, Content-Length bodies) with a handler closure.
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;

pub struct Request {
    pub method: String,
    /// raw request target, as sent (still percent-encoded)
    pub path: String,
    /// lowercase names, trimmed values
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Response {
    pub fn new(status: u16, body: impl Into<Vec<u8>>) -> Response {
        Response { status, body: body.into() }
    }
}

/// Serve on a free localhost port; returns `http://127.0.0.1:<port>`.
pub fn serve(handler: impl Fn(Request) -> Response + Send + Sync + 'static) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let handler = Arc::new(handler);
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let handler = handler.clone();
            std::thread::spawn(move || {
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut w = s;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let mut headers = vec![];
                    let mut h = String::new();
                    while r.read_line(&mut h).unwrap_or(0) > 2 {
                        if let Some((k, v)) = h.split_once(':') {
                            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
                        }
                        h.clear();
                    }
                    let len = headers.iter().find(|(k, _)| k == "content-length").and_then(|(_, v)| v.parse().ok()).unwrap_or(0);
                    let mut body = vec![0u8; len];
                    if r.read_exact(&mut body).is_err() {
                        return;
                    }
                    let mut parts = line.split_whitespace();
                    let req = Request { method: parts.next().unwrap_or("").into(), path: parts.next().unwrap_or("/").into(), headers, body };
                    let head = req.method == "HEAD";
                    let resp = handler(req);
                    let _ = write!(w, "HTTP/1.1 {} X\r\nContent-Length: {}\r\n\r\n", resp.status, resp.body.len());
                    if !head {
                        let _ = w.write_all(&resp.body);
                    }
                }
            });
        }
    });
    base
}

/// Handler that serves the files under `root` (GET/HEAD), 404 otherwise.
pub fn static_files(root: PathBuf) -> impl Fn(Request) -> Response + Send + Sync + 'static {
    move |req| {
        let file = (!req.path.contains("..")).then(|| root.join(req.path.trim_start_matches('/'))).and_then(|p| std::fs::read(p).ok());
        match file {
            Some(b) => Response::new(200, b),
            None => Response::new(404, ""),
        }
    }
}

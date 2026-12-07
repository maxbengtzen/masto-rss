//! Helpers for the tests: the golden files from the TypeScript version and paths to test data.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::de::DeserializeOwned;

/// The path to a file under testdata/.
pub fn testdata(parts: &[&str]) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata");
    p.extend(parts);
    p
}

/// Reads a JSON file.
pub fn read_json<T: DeserializeOwned>(path: &PathBuf) -> T {
    let b = std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let text = lone_surrogates_to_replacement(&String::from_utf8_lossy(&b));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// JavaScript strings may hold lone surrogates, which JSON.stringify writes as escapes like
/// \ud800. serde_json refuses them; Go (like the TypeScript version's UTF-8 output) reads them as
/// U+FFFD, so they are replaced with that before parsing.
fn lone_surrogates_to_replacement(s: &str) -> String {
    let b = s.as_bytes();
    let hex = |i: usize| -> Option<u16> {
        let h = s.get(i + 2..i + 6)?;
        if b[i] != b'\\' || b[i + 1] != b'u' {
            return None;
        }
        u16::from_str_radix(h, 16).ok()
    };
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' {
            if let Some(u) = hex(i) {
                if (0xD800..0xDC00).contains(&u)
                    && hex(i + 6).is_some_and(|l| (0xDC00..0xE000).contains(&l))
                {
                    out.push_str(&s[i..i + 12]);
                    i += 12;
                    continue;
                }
                if (0xD800..0xE000).contains(&u) {
                    out.push_str("\\ufffd");
                    i += 6;
                    continue;
                }
            }
            // Copy the escape and the escaped character, so an escaped backslash isn't read as
            // the start of another escape.
            let end = (i + 2).min(b.len());
            out.push_str(&s[i..end]);
            i = end;
            continue;
        }
        let c = s[i..].chars().next().expect("char");
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// Reads a golden file (the TypeScript version's output).
pub fn golden<T: DeserializeOwned>(name: &str) -> T {
    read_json(&testdata(&["golden", name]))
}

/// testdata/local: saved real feeds and what was recorded from them. The directory isn't under
/// version control (the texts belong to others), so the test is skipped when it's missing.
pub fn local() -> Option<PathBuf> {
    let dir = testdata(&["local"]);
    if dir.join("golden").exists() {
        Some(dir)
    } else {
        eprintln!("testdata/local is missing: real feeds are only tested locally (see AGENTS.md)");
        None
    }
}

static LOCAL_TIME: Mutex<()> = Mutex::new(());

/// Sets local time to Europe/Stockholm, as when the golden files were recorded. The tests that
/// depend on local time hold the returned guard, so they don't run at the same time as each other.
pub fn stockholm() -> MutexGuard<'static, ()> {
    let guard = LOCAL_TIME.lock().unwrap_or_else(|e| e.into_inner());
    crate::clock::set_local(jiff::tz::TimeZone::get("Europe/Stockholm").expect("time zone"));
    guard
}

/// A temporary directory, removed afterwards.
pub struct TempDir(PathBuf);

static TEMP_N: AtomicUsize = AtomicUsize::new(0);

impl TempDir {
    pub fn new() -> TempDir {
        let p = std::env::temp_dir().join(format!(
            "masto-rss-test-{}-{}",
            std::process::id(),
            TEMP_N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).expect("temp dir");
        TempDir(p)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// A path in the directory, as text.
    pub fn file(&self, name: &str) -> String {
        self.0.join(name).display().to_string()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A request that the fake server received.
#[derive(Clone, Debug)]
pub struct Req {
    pub method: String,
    pub path: String,
    /// The path with the query, as sent.
    pub uri: String,
    pub headers: axum::http::HeaderMap,
    pub body: Vec<u8>,
}

impl Req {
    /// A header's value, or "" if it is missing.
    pub fn header(&self, name: &str) -> String {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    }

    /// The body as JSON (Null if it isn't JSON).
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or(serde_json::Value::Null)
    }

    /// The body as text.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

type Handler = Arc<dyn Fn(&Req) -> axum::response::Response + Send + Sync>;

/// A local HTTP server on 127.0.0.1 that records the requests and answers with a replaceable
/// handler. No network.
pub struct FakeServer {
    pub url: String,
    requests: Arc<Mutex<Vec<Req>>>,
    handler: Arc<Mutex<Handler>>,
}

impl FakeServer {
    pub async fn start(
        h: impl Fn(&Req) -> axum::response::Response + Send + Sync + 'static,
    ) -> FakeServer {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listen");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let requests: Arc<Mutex<Vec<Req>>> = Arc::default();
        let handler: Arc<Mutex<Handler>> = Arc::new(Mutex::new(Arc::new(h)));
        let (r, hd) = (requests.clone(), handler.clone());
        let router = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let (r, hd) = (r.clone(), hd.clone());
            async move {
                let (parts, body) = req.into_parts();
                let body = axum::body::to_bytes(body, usize::MAX)
                    .await
                    .unwrap_or_default();
                let req = Req {
                    method: parts.method.to_string(),
                    path: parts.uri.path().to_string(),
                    uri: parts
                        .uri
                        .path_and_query()
                        .map(|p| p.to_string())
                        .unwrap_or_default(),
                    headers: parts.headers,
                    body: body.to_vec(),
                };
                r.lock().unwrap().push(req.clone());
                let h = hd.lock().unwrap().clone();
                h(&req)
            }
        });
        tokio::spawn(async move { axum::serve(listener, router).await });
        FakeServer {
            url,
            requests,
            handler,
        }
    }

    /// Replaces the handler and forgets the requests so far.
    pub fn set(&self, h: impl Fn(&Req) -> axum::response::Response + Send + Sync + 'static) {
        *self.handler.lock().unwrap() = Arc::new(h);
        self.requests.lock().unwrap().clear();
    }

    pub fn requests(&self) -> Vec<Req> {
        self.requests.lock().unwrap().clone()
    }
}

/// A response with a status, headers and a body.
pub fn reply(
    status: u16,
    headers: &[(&str, &str)],
    body: impl Into<axum::body::Body>,
) -> axum::response::Response {
    let mut b = axum::response::Response::builder().status(status);
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    b.body(body.into()).expect("response")
}

/// A JSON response.
pub fn json_reply(status: u16, body: serde_json::Value) -> axum::response::Response {
    reply(
        status,
        &[("Content-Type", "application/json")],
        body.to_string(),
    )
}

/// A logger that writes to a buffer, and the buffer.
pub fn log_buffer() -> (crate::log::Logger, Arc<Mutex<Vec<u8>>>) {
    let b = Arc::new(Mutex::new(Vec::new()));
    (
        crate::log::Logger::new(crate::log::Out::Buffer(b.clone()), false),
        b,
    )
}

/// The buffer's text.
pub fn buffer_text(b: &Arc<Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&b.lock().unwrap()).into_owned()
}

//! The program runs here against a fake server that is the feed, Mastodon, the Signal service and
//! ntfy at once, with the same responses as when the TypeScript version's runs were recorded
//! (scripts/golden.ts). The log, the status page, the posts and the notifications must match. No
//! network.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::app::{self, Options};
use crate::log::Out;
use crate::{clock, http, status, testutil};

type FeedXml = Box<dyn Fn(&str) -> String + Send + Sync>;

#[derive(Default)]
struct Recorded {
    posts: Vec<Value>,
    signals: Vec<String>,
    /// "title: message", for the same notifications sent to ntfy.
    ntfy: Vec<String>,
    count: usize,
}

struct FakeState {
    url: String,
    rec: Mutex<Recorded>,
    /// None = rss(1, 3, now − 1 min).
    feed_xml: Mutex<Option<FeedXml>>,
}

struct Fake {
    state: Arc<FakeState>,
    url: String,
}

struct FakeAccount {
    id: &'static str,
    acct: &'static str,
    followers: i64,
    scopes: &'static [&'static str],
    bot: bool,
}

fn fake_account(token: &str) -> Option<FakeAccount> {
    Some(match token {
        "bra" => FakeAccount {
            id: "1",
            acct: "alfa",
            followers: 12345,
            scopes: &["read", "write"],
            bot: true,
        },
        "bra3" => FakeAccount {
            id: "3",
            acct: "delta",
            followers: 0,
            scopes: &["write:statuses"],
            bot: false,
        },
        "las" => FakeAccount {
            id: "2",
            acct: "gamma",
            followers: 7,
            scopes: &["read"],
            bot: true,
        },
        _ => return None,
    })
}

/// The feed in golden.ts: items from..=to, newest first, an hour apart.
fn rss(from: i64, to: i64, newest_ms: i64, path: &str) -> String {
    let items: Vec<String> = (from..=to)
        .rev()
        .map(|n| {
            let t = jiff::Timestamp::from_millisecond(newest_ms - (to - n) * 3_600_000)
                .expect("timestamp");
            let date = t.strftime("%a, %d %b %Y %H:%M:%S GMT");
            format!(
                "<item><title>Post {n} från {path} &amp; @anna</title><link>https://example.com{path}/post-{n}/?utm_source=rss</link>\
                 <guid isPermaLink=\"false\">https://example.com{path}/?p={n}</guid><pubDate>{date}</pubDate>\
                 <description><![CDATA[<p>Sammanfattning {n}</p>]]></description></item>"
            )
        })
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\"><channel><title>Flöde {path}</title><language>sv-SE</language>{}</channel></rss>",
        items.join("\n")
    )
}

fn respond(status: u16, headers: &[(&str, String)], body: impl Into<Body>) -> Response {
    let mut b = Response::builder().status(StatusCode::from_u16(status).expect("status"));
    for (k, v) in headers {
        b = b.header(*k, v);
    }
    b.body(body.into()).expect("response")
}

fn send(status: u16, body: Value) -> Response {
    respond(
        status,
        &[("Content-Type", "application/json".into())],
        body.to_string(),
    )
}

fn header(h: &HeaderMap, name: &str) -> String {
    h.get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

async fn handle(f: Arc<FakeState>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX)
        .await
        .unwrap_or_default();
    let json_body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let auth = header(&parts.headers, "Authorization");
    let token = auth.strip_prefix("Bearer ").unwrap_or(&auth).to_string();
    let acc = fake_account(&token);
    let path = parts.uri.path().to_string();
    let unauthorized = || send(401, json!({"error": "The access token is invalid"}));
    match (parts.method.as_str(), path.as_str()) {
        ("GET", "/old") => respond(301, &[("Location", "/feed-d".into())], ""),
        ("GET", "/feed-a" | "/feed-c" | "/feed-d" | "/feed") => {
            let xml = match &*f.feed_xml.lock().unwrap() {
                Some(g) => g(&path),
                None => rss(1, 3, clock::now_ms() - 60_000, &path),
            };
            respond(
                200,
                &[("Content-Type", "application/rss+xml; charset=utf-8".into())],
                xml,
            )
        }
        ("GET", "/broken") => respond(500, &[], "broken"),
        ("GET", "/api/v2/instance") => send(
            200,
            json!({"version": "4.7.3", "api_versions": {"mastodon": 11},
                "configuration": {"statuses": {"max_characters": 500, "characters_reserved_per_url": 23}}}),
        ),
        ("GET", "/api/v1/apps/verify_credentials") => match acc {
            None => unauthorized(),
            Some(a) => send(200, json!({"name": "test", "scopes": a.scopes})),
        },
        ("GET", "/api/v1/accounts/verify_credentials") => match acc {
            None => unauthorized(),
            Some(a) => {
                let body = json!({"id": a.id, "acct": a.acct, "url": format!("{}/@{}", f.url, a.acct),
                    "followers_count": a.followers, "statuses_count": 10,
                    "last_status_at": clock::format_local(clock::now_ms(), "%Y-%m-%d"), "bot": a.bot});
                let mut headers = vec![("Content-Type", "application/json".to_string())];
                if token == "bra3" {
                    headers.push(("Deprecation", "@1700000000".into()));
                }
                respond(200, &headers, body.to_string())
            }
        },
        ("POST", "/api/v1/statuses") => {
            let Some(a) = acc else {
                return unauthorized();
            };
            if json_body["status"]
                .as_str()
                .is_some_and(|s| s.starts_with("Post 2 "))
            {
                return send(
                    422,
                    json!({"error": "Validation failed: Text character limit of 500 exceeded"}),
                );
            }
            let n = {
                let mut rec = f.rec.lock().unwrap();
                rec.posts.push(json!({"token": token, "key": header(&parts.headers, "Idempotency-Key"), "body": json_body}));
                rec.count += 1;
                rec.count
            };
            send(
                200,
                json!({"id": n.to_string(), "url": format!("{}/@{}/{n}", f.url, a.acct)}),
            )
        }
        ("POST", "/v2/send") => {
            let msg = json_body["message"].as_str().unwrap_or("").to_string();
            f.rec.lock().unwrap().signals.push(msg);
            send(201, json!({}))
        }
        ("POST", "/") => {
            if json_body["topic"] != "masto-rss" || auth != "Bearer tk_invented" {
                return send(403, json!({"error": "forbidden"}));
            }
            let line = format!(
                "{}: {}",
                json_body["title"].as_str().unwrap_or(""),
                json_body["message"].as_str().unwrap_or("")
            );
            f.rec.lock().unwrap().ntfy.push(line);
            send(200, json!({}))
        }
        _ => send(404, json!({"error": "Not found"})),
    }
}

impl Fake {
    async fn start() -> Fake {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listen");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let state = Arc::new(FakeState {
            url: url.clone(),
            rec: Mutex::default(),
            feed_xml: Mutex::new(None),
        });
        let s = state.clone();
        let router = axum::Router::new().fallback(move |req: Request| handle(s.clone(), req));
        tokio::spawn(async move { axum::serve(listener, router).await });
        Fake { state, url }
    }

    fn port(&self) -> &str {
        &self.url[self.url.rfind(':').expect("port") + 1..]
    }

    fn set_feed(&self, g: impl Fn(&str) -> String + Send + Sync + 'static) {
        *self.state.feed_xml.lock().unwrap() = Some(Box::new(g));
    }

    fn posts(&self) -> Vec<Value> {
        self.state.rec.lock().unwrap().posts.clone()
    }
}

/// A free port for the status page.
fn free_port() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").expect("listen");
    l.local_addr().expect("addr").port().to_string()
}

static TIMESTAMP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d ").expect("regex"));

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
struct RunResult {
    status: i32,
    out: String,
    err: String,
}

/// The version the golden files were recorded with.
const GOLDEN_VERSION: &str = "1.0.3";

/// Replaces the version number with the word VERSION, so the golden files hold for every version.
fn versionless(s: &str, version: &str) -> String {
    let mut s = s.to_string();
    for (a, b) in [
        (
            format!("masto-rss {version} "),
            "masto-rss VERSION ".to_string(),
        ),
        (
            format!("\"version\":\"{version}\""),
            "\"version\":\"VERSION\"".to_string(),
        ),
        (
            format!("masto-rss/{version}"),
            "masto-rss/VERSION".to_string(),
        ),
    ] {
        s = s.replace(&a, &b);
    }
    s
}

fn buffer() -> (Out, Arc<Mutex<Vec<u8>>>) {
    let b = Arc::new(Mutex::new(Vec::new()));
    (Out::Buffer(b.clone()), b)
}

fn text(b: &Arc<Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&b.lock().unwrap()).into_owned()
}

struct Runner<'a> {
    fake: &'a Fake,
    root: PathBuf,
}

impl Runner<'_> {
    /// Removes timestamps and replaces the port and the data directory with fixed words, as in
    /// golden.ts.
    fn clean(&self, s: &str) -> String {
        let s = versionless(&TIMESTAMP.replace_all(s, ""), http::version());
        s.replace(self.fake.port(), "PORT")
            .replace(&self.root.display().to_string(), "DATA")
    }

    fn options(&self) -> Options {
        Options {
            heartbeat_file: self.root.join("alive").display().to_string(),
            start_delay: Box::new(|i| Duration::from_millis(i as u64 * 50)),
            spacing: Duration::ZERO,
            signals: None,
            listening: None,
        }
    }

    async fn run(&self, env: Vec<(String, String)>, args: &[&str]) -> RunResult {
        self.run_with(env, args, self.options()).await
    }

    async fn run_with(
        &self,
        env: Vec<(String, String)>,
        args: &[&str],
        opts: Options,
    ) -> RunResult {
        let (out, ob) = buffer();
        let (err, eb) = buffer();
        let args = args.iter().map(|s| s.to_string()).collect();
        let status = app::main(args, env, out, err, opts).await;
        RunResult {
            status,
            out: self.clean(&text(&ob)),
            err: self.clean(&text(&eb)),
        }
    }

    fn env(&self, dir: &str, extra: &[&str]) -> Vec<(String, String)> {
        let u = &self.fake.url;
        let mut base = vec![
            format!("DATA_DIR={}", self.root.join(dir).display()),
            format!("MASTODON_URL={u}"),
            format!("SIGNAL_API_URL={u}"),
            "SIGNAL_NUMBER=+46700000000".into(),
            format!("NTFY_URL={u}"),
            "NTFY_TOKEN=tk_invented".into(),
            format!("FEED_ALPHA_URL={u}/feed-a"),
            "FEED_ALPHA_TOKEN=bra".into(),
            "FEED_ALPHA_BACKFILL=2".into(),
            format!("FEED_BETA_URL={u}/broken"),
            "FEED_BETA_TOKEN=bra".into(),
            "FEED_BETA_LANGUAGE=en".into(),
            "FAIL_NOTIFY_AFTER=1".into(),
            format!("FEED_GAMMA_URL={u}/feed-c"),
            "FEED_GAMMA_TOKEN=las".into(),
            format!("FEED_DELTA_URL={u}/old"),
            "FEED_DELTA_TOKEN=bra3".into(),
            r"FEED_DELTA_TEMPLATE={feed}: {title} ({author})\n{summary}\n{link}".into(),
            "FEED_PAUSED_ENABLED=false".into(),
        ];
        base.extend(extra.iter().map(|s| s.to_string()));
        environ(&base)
    }
}

fn environ(list: &[String]) -> Vec<(String, String)> {
    list.iter()
        .map(|kv| {
            let (k, v) = kv.split_once('=').expect("KEY=value");
            (k.to_string(), v.to_string())
        })
        .collect()
}

fn temp_dir() -> testutil::TempDir {
    testutil::TempDir::new()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Golden {
    runs: BTreeMap<String, RunResult>,
    status_raw: String,
    posts: Vec<Value>,
    signals: Vec<String>,
}

#[tokio::test]
// The guard only keeps the tests that change the local time zone apart; nothing else takes it.
#[allow(clippy::await_holding_lock)]
async fn runs_golden() {
    let _tz = testutil::stockholm();
    let golden: Golden = testutil::golden("runs.json");
    let fk = Fake::start().await;
    let tmp = temp_dir();
    let r = Runner {
        fake: &fk,
        root: tmp.path().to_path_buf(),
    };
    let mut got: HashMap<&str, RunResult> = HashMap::new();

    // The whole program with the status page, until the fourth feed is done, and then SIGTERM.
    let (out, ob) = buffer();
    let (sig_tx, sig_rx) = mpsc::channel(1);
    let (addr_tx, addr_rx) = oneshot::channel();
    let mut opts = r.options();
    opts.signals = Some(sig_rx);
    opts.listening = Some(addr_tx);
    let port = free_port();
    let env = r.env("live", &[&format!("STATUS_PORT={port}")]);
    let live = app::main(vec![], env, out, Out::Buffer(Arc::default()), opts);
    let driver = async {
        let done = Regex::new("delta: (nothing new|new feed)").unwrap();
        let start = std::time::Instant::now();
        while !done.is_match(&text(&ob)) {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "delta never finished:\n{}",
                text(&ob)
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let addr = addr_rx.await.expect("listening");
        let base = format!("http://127.0.0.1:{}", addr.port());
        let client = http::client();
        let res = client
            .get(format!("{base}/status"))
            .send()
            .await
            .expect("status");
        assert_eq!(
            res.headers()["content-type"],
            "application/json; charset=utf-8"
        );
        let body = res.text().await.expect("body");
        let status_raw = Regex::new(r#""lastPost":"[^"]+""#)
            .unwrap()
            .replace_all(&r.clean(&body), r#""lastPost":"TID""#)
            .into_owned();
        // The dashboard summary is built from the same state: two feeds are failing.
        let dashboard: Value = client
            .get(format!("{base}/api/dashboard"))
            .send()
            .await
            .expect("dashboard")
            .bytes()
            .await
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        assert_eq!(dashboard["status"], "warn", "{dashboard}");
        assert_eq!(dashboard["message"], "2 feeds failing: @alfa, gamma");
        assert_eq!(dashboard["items"].as_array().map(Vec::len), Some(4));
        sig_tx.send("SIGTERM").await.expect("signal");
        status_raw
    };
    let (code, status_raw) = tokio::join!(live, driver);
    got.insert(
        "live",
        RunResult {
            status: code,
            out: r.clean(&text(&ob)),
            err: String::new(),
        },
    );

    got.insert(
        "again",
        r.run(r.env("live", &["ONCE=1", "STATUS_PORT=0"]), &[])
            .await,
    );
    got.insert(
        "dryNew",
        r.run(
            r.env(
                "dry",
                &["DRY_RUN=1", "ONCE=1", "STATUS_PORT=0", "LOG_LEVEL=debug"],
            ),
            &[],
        )
        .await,
    );
    let import_file = r.root.join("processed_entries.txt");
    std::fs::write(
        &import_file,
        "\u{feff}https://example.com/feed-a/post-1/?utm_source=rss\r\nhttps://www.example.com/feed-a/post-2/\n\n  \n",
    )
    .unwrap();
    let import_file = import_file.display().to_string();
    got.insert(
        "import",
        r.run(
            r.env("imp", &["ONCE=1", "STATUS_PORT=0"]),
            &["import", "ALPHA", &import_file],
        )
        .await,
    );
    got.insert(
        "afterImport",
        r.run(r.env("imp", &["DRY_RUN=1", "ONCE=1", "STATUS_PORT=0"]), &[])
            .await,
    );
    got.insert(
        "postDry",
        r.run(
            r.env("post", &["DRY_RUN=1", "STATUS_PORT=0"]),
            &["post", "all", "Hej", r"allihop!\nRad två"],
        )
        .await,
    );
    got.insert(
        "post",
        r.run(
            r.env("post", &["STATUS_PORT=0"]),
            &[
                "post",
                "--language",
                "sv",
                "alpha,delta",
                r"Hej\n\nallihop!",
            ],
        )
        .await,
    );
    got.insert(
        "postUsage",
        r.run(
            r.env("post", &["STATUS_PORT=0"]),
            &["post", "missing", "text"],
        )
        .await,
    );
    got.insert(
        "importUsage",
        r.run(r.env("post", &["STATUS_PORT=0"]), &["import", "alpha"])
            .await,
    );
    got.insert(
        "unknown",
        r.run(r.env("post", &["STATUS_PORT=0"]), &["unknown"]).await,
    );
    let none = format!("DATA_DIR={}", r.root.join("none").display());
    got.insert(
        "noConfig",
        r.run(environ(std::slice::from_ref(&none)), &[]).await,
    );
    got.insert(
        "badConfig",
        r.run(
            environ(&[
                none,
                "FEED_X_URL=no".into(),
                "FEED_X_TOKEN=t".into(),
                format!("MASTODON_URL={}", fk.url),
                "STATUS_PORT=x".into(),
            ]),
            &[],
        )
        .await,
    );
    got.insert(
        "allPaused",
        r.run(
            environ(&[
                format!("DATA_DIR={}", r.root.join("paused").display()),
                "FEED_X_ENABLED=no".into(),
                "ONCE=1".into(),
            ]),
            &[],
        )
        .await,
    );

    let mut failures = Vec::new();
    for (name, want) in &golden.runs {
        // Intentional difference: the usage texts name the program, not "node src/main.ts".
        let want = RunResult {
            status: want.status,
            out: versionless(&want.out, GOLDEN_VERSION),
            err: versionless(
                &want.err.replace("node src/main.ts", "masto-rss"),
                GOLDEN_VERSION,
            ),
        };
        let g = got.get(name.as_str()).cloned().unwrap_or_default();
        if g != want {
            failures.push(format!(
                "run {name} differs:\n--- got (exit code {})\n{}{}\n--- want (exit code {})\n{}{}",
                g.status, g.out, g.err, want.status, want.out, want.err
            ));
        }
    }
    let want_status = versionless(&golden.status_raw, GOLDEN_VERSION);
    if status_raw != want_status {
        failures.push(format!(
            "status page:\ngot  {status_raw}\nwant {want_status}"
        ));
    }

    // The posts: the feed's post has the same key as in the TypeScript version. The key for `post`
    // depends on the instance's URL (with the port) and is computed here.
    let posts = fk.posts();
    assert_eq!(posts.len(), golden.posts.len(), "posts: {posts:#?}");
    for (i, (p, want)) in posts.iter().zip(&golden.posts).enumerate() {
        let mut want = want.clone();
        if i > 0 {
            let token = p["token"].as_str().unwrap_or("");
            let text = format!("masto-rss post\n{}\n{token}\nHej\n\nallihop!", fk.url);
            let sum = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
            let hex: String = sum.as_ref().iter().map(|b| format!("{b:02x}")).collect();
            want["key"] = Value::String(hex[..32].to_string());
        }
        if *p != want {
            failures.push(format!("post {i}:\ngot  {p}\nwant {want}"));
        }
    }
    let (mut signals, mut ntfy) = {
        let rec = fk.state.rec.lock().unwrap();
        (rec.signals.clone(), rec.ntfy.clone())
    };
    signals.sort();
    ntfy.sort();
    if signals != golden.signals {
        failures.push(format!(
            "notifications:\ngot  {signals:?}\nwant {:?}",
            golden.signals
        ));
    }
    // ntfy gets the same notifications, with "masto-rss" as the title instead of a prefix.
    if ntfy != golden.signals {
        failures.push(format!(
            "ntfy notifications:\ngot  {ntfy:?}\nwant {:?}",
            golden.signals
        ));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// A feed that cannot be parsed gives an error and exit code 1, and the next attempt after one
/// interval.
#[tokio::test]
async fn unparseable_feed() {
    let fk = Fake::start().await;
    fk.set_feed(|_| "<html>not a feed</html>".into());
    let tmp = temp_dir();
    let r = Runner {
        fake: &fk,
        root: tmp.path().to_path_buf(),
    };
    let res = r
        .run(
            environ(&[
                format!("DATA_DIR={}", r.root.display()),
                "STATUS_PORT=0".into(),
                format!("MASTODON_URL={}", fk.url),
                format!("FEED_NEWS_URL={}/feed", fk.url),
                "FEED_NEWS_TOKEN=bra".into(),
                "ONCE=1".into(),
            ]),
            &[],
        )
        .await;
    assert!(
        res.status == 1
            && res.out.contains(
                "news: ERROR (1 in a row): DetectError: Unrecognized feed format; next attempt in 15 min"
            ),
        "exit code {}:\n{}",
        res.status,
        res.out
    );
}

/// A real round posts what is new, once, with key, language and visibility.
#[tokio::test]
async fn posts_once() {
    let fk = Fake::start().await;
    let tmp = temp_dir();
    let r = Runner {
        fake: &fk,
        root: tmp.path().to_path_buf(),
    };
    let env = |extra: &[&str]| {
        let mut v = vec![
            format!("DATA_DIR={}", r.root.display()),
            "STATUS_PORT=0".into(),
            format!("MASTODON_URL={}", fk.url),
            format!("FEED_NEWS_URL={}/feed", fk.url),
            "FEED_NEWS_TOKEN=bra".into(),
            "ONCE=1".into(),
        ];
        v.extend(extra.iter().map(|s| s.to_string()));
        environ(&v)
    };
    fk.set_feed(|path| rss(1, 3, clock::now_ms(), path));
    let res = r.run(env(&["BACKFILL=1"]), &[]).await;
    assert!(
        res.status == 0 && res.out.contains("news: posted "),
        "exit code {}:\n{}",
        res.status,
        res.out
    );
    fk.set_feed(|path| rss(1, 4, clock::now_ms(), path));
    r.run(env(&[]), &[]).await;
    r.run(env(&[]), &[]).await;
    let posts = fk.posts();
    assert_eq!(posts.len(), 2, "{posts:#?}");
    let want = json!({"status": "Post 4 från /feed & @\u{200b}anna\n\nhttps://example.com/feed/post-4/?utm_source=rss", "visibility": "public", "language": "sv"});
    assert_eq!(posts[1]["body"], want);
    let key = posts[1]["key"].as_str().unwrap_or("");
    assert!(Regex::new("^[0-9a-f]{32}$").unwrap().is_match(key), "{key}");
}

#[tokio::test]
async fn heartbeat_and_status_404() {
    let fk = Fake::start().await;
    let tmp = temp_dir();
    let root = tmp.path();
    let alive = root.join("alive");
    let (sig_tx, sig_rx) = mpsc::channel(1);
    let (addr_tx, addr_rx) = oneshot::channel();
    let opts = Options {
        heartbeat_file: alive.display().to_string(),
        start_delay: Box::new(|_| Duration::from_secs(3600)),
        spacing: Duration::ZERO,
        signals: Some(sig_rx),
        listening: Some(addr_tx),
    };
    let env = environ(&[
        format!("DATA_DIR={}", root.display()),
        format!("STATUS_PORT={}", free_port()),
        format!("MASTODON_URL={}", fk.url),
        format!("FEED_NEWS_URL={}/feed", fk.url),
        "FEED_NEWS_TOKEN=bra".into(),
    ]);
    let main = app::main(
        vec![],
        env,
        Out::Buffer(Arc::default()),
        Out::Buffer(Arc::default()),
        opts,
    );
    let driver = async {
        let addr = addr_rx.await.expect("listening");
        let client = http::client();
        for path in ["/other", "/status?x=1"] {
            let res = client
                .get(format!("http://127.0.0.1:{}{path}", addr.port()))
                .send()
                .await
                .expect("get");
            assert_eq!(res.status().as_u16(), 404, "{path}");
        }
        assert!(alive.exists(), "heartbeat file");
        sig_tx.send("SIGINT").await.expect("signal");
    };
    let (code, ()) = tokio::join!(main, driver);
    assert_eq!(code, 0);
}

/// post takes "all" for every feed, and the old Swedish "alla" as an alias.
#[tokio::test]
async fn post_all_alias() {
    let fk = Fake::start().await;
    let tmp = temp_dir();
    let r = Runner {
        fake: &fk,
        root: tmp.path().to_path_buf(),
    };
    let env = environ(&[
        format!("DATA_DIR={}", r.root.display()),
        "STATUS_PORT=0".into(),
        "DRY_RUN=1".into(),
        format!("MASTODON_URL={}", fk.url),
        format!("FEED_NEWS_URL={}/feed", fk.url),
        "FEED_NEWS_TOKEN=bra".into(),
        format!("FEED_MORE_URL={}/feed-a", fk.url),
        "FEED_MORE_TOKEN=bra3".into(),
    ]);
    let want = "more: would post: Hello\nnews: would post: Hello\n";
    for which in ["all", "alla"] {
        let res = r.run(env.clone(), &["post", which, "Hello"]).await;
        assert!(
            res.status == 0 && res.out == want && res.err.is_empty(),
            "{which}: exit code {}:\n{}{}",
            res.status,
            res.out,
            res.err
        );
    }
}

/// The status page's dashboard: failing feeds first.
#[test]
fn dashboard_order() {
    let feed = |name: &str, problem: &str| status::Feed {
        name: name.into(),
        account: format!("@{name}"),
        problem: problem.into(),
        ..Default::default()
    };
    let s = status::Snapshot {
        feeds: vec![feed("a", ""), feed("b", "HTTP 500")],
        ..Default::default()
    };
    let d = status::to_dashboard(&s);
    assert_eq!(d.items[0].name, "@b");
    assert_eq!(d.status, "warn");
    assert_eq!(d.message, "@b: HTTP 500");
}

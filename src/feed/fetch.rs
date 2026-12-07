//! Fetching. Redirects are followed here, so that a permanent move can be reported. ETag and
//! Last-Modified are sent so that an unchanged feed returns 304, and there is an overall timeout
//! and a size limit.

use std::time::Duration;

use reqwest::header::{self, HeaderMap};

use super::decode::decode_body;
use crate::error::{Error, Result};
use crate::{clock, js, weburl};

pub const TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_BYTES: usize = 5 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

/// The ETag and Last-Modified from the previous fetch.
#[derive(Clone, Debug, Default)]
pub struct Validators {
    pub etag: String,
    pub last_modified: String,
}

/// Where the feed was redirected to.
#[derive(Clone, Debug, PartialEq)]
pub struct Redirect {
    /// The final address after all redirects.
    pub to: String,
    /// True if every step was a 301 or 308.
    pub permanent: bool,
}

/// A fetch. `not_modified` means 304: everything else is then empty except `redirect`.
#[derive(Clone, Debug, Default)]
pub struct Fetched {
    pub not_modified: bool,
    pub text: String,
    pub url: String,
    pub etag: String,
    pub last_modified: String,
    pub redirect: Option<Redirect>,
}

/// A header's value as text (empty if missing).
pub fn header_text(headers: &HeaderMap, name: impl header::AsHeaderName) -> String {
    headers
        .get(name)
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
        .unwrap_or_default()
}

/// Retry-After in seconds: a number or a date.
fn retry_after_seconds(value: &str) -> Option<i64> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(n) = value.parse::<i64>()
        && n >= 0
    {
        return Some(n);
    }
    let ms = js::parse_date(value)? - clock::now_ms();
    let mut secs = ms / 1000;
    if ms % 1000 >= 500 {
        secs += 1;
    }
    Some(secs.max(0))
}

/// The status text: the standard reason phrase.
pub fn status_text(status: reqwest::StatusCode) -> &'static str {
    status.canonical_reason().unwrap_or("")
}

/// Fetches the feed.
pub async fn fetch(client: &reqwest::Client, url: &str, v: &Validators) -> Result<Fetched> {
    match tokio::time::timeout(TIMEOUT, fetch_inner(client, url, v)).await {
        Ok(result) => result,
        Err(_) => Err(Error::named(
            "TimeoutError",
            "The operation was aborted due to timeout",
        )),
    }
}

async fn fetch_inner(client: &reqwest::Client, url: &str, v: &Validators) -> Result<Fetched> {
    let mut current = url.to_string();
    let mut permanent = true;
    let mut hops = 0;
    loop {
        let mut req = client.get(&current).header(
            header::ACCEPT,
            "application/rss+xml, application/atom+xml, application/feed+json, application/xml;q=0.9, text/xml;q=0.9, */*;q=0.8",
        );
        if !v.etag.is_empty() {
            req = req.header(header::IF_NONE_MATCH, &v.etag);
        }
        if !v.last_modified.is_empty() {
            req = req.header(header::IF_MODIFIED_SINCE, &v.last_modified);
        }
        let res = req.send().await.map_err(|e| Error::fetch(&e))?;
        let status = res.status().as_u16();
        let location = header_text(res.headers(), header::LOCATION);
        if (300..400).contains(&status) && status != 304 && !location.is_empty() {
            if hops >= MAX_REDIRECTS {
                return Err(Error::plain(format!("More than {MAX_REDIRECTS} redirects")));
            }
            if status != 301 && status != 308 {
                permanent = false;
            }
            let next = weburl::parse_ref(&location, &current)
                .map_err(|_| Error::named("TypeError", "Invalid URL"))?;
            current = next.href();
            hops += 1;
            continue;
        }
        let redirect = (hops > 0).then(|| Redirect {
            to: current.clone(),
            permanent,
        });
        if status == 304 {
            return Ok(Fetched {
                not_modified: true,
                redirect,
                ..Fetched::default()
            });
        }
        if !(200..=299).contains(&status) {
            let retry_after = retry_after_seconds(&header_text(res.headers(), header::RETRY_AFTER));
            return Err(Error::http(status, status_text(res.status()), retry_after));
        }
        let headers = res.headers().clone();
        let body = read_limited(res).await?;
        return Ok(Fetched {
            text: decode_body(&body, &header_text(&headers, header::CONTENT_TYPE)),
            url: current,
            etag: header_text(&headers, header::ETAG),
            last_modified: header_text(&headers, header::LAST_MODIFIED),
            redirect,
            ..Fetched::default()
        });
    }
}

async fn read_limited(mut res: reqwest::Response) -> Result<Vec<u8>> {
    let too_big = || {
        Error::plain(format!(
            "The feed is larger than {} MB",
            MAX_BYTES / 1024 / 1024
        ))
    };
    if let Ok(n) = header_text(res.headers(), header::CONTENT_LENGTH)
        .trim()
        .parse::<f64>()
        && n > MAX_BYTES as f64
    {
        return Err(too_big());
    }
    let mut body = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|e| Error::fetch(&e))? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_BYTES {
            return Err(too_big()); // dropping the response aborts the download
        }
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Detail;
    use crate::http;
    use crate::testutil::{FakeServer, Req, reply};
    use std::sync::{Arc, OnceLock};

    #[tokio::test]
    async fn sends_validators_and_understands_304() {
        let s = FakeServer::start(|_| reply(304, &[], "")).await;
        let v = Validators {
            etag: "\"abc\"".into(),
            last_modified: "Mon, 26 Oct 2026 08:00:00 GMT".into(),
        };
        let res = fetch(&http::client(), &format!("{}/feed", s.url), &v)
            .await
            .expect("fetch");
        assert!(res.not_modified && res.redirect.is_none(), "{res:?}");
        let got = &s.requests()[0];
        assert_eq!(got.header("If-None-Match"), "\"abc\"");
        assert_eq!(
            got.header("If-Modified-Since"),
            "Mon, 26 Oct 2026 08:00:00 GMT"
        );
        assert!(got.header("User-Agent").starts_with("masto-rss/"));
    }

    #[tokio::test]
    async fn returns_text_and_validators() {
        let s = FakeServer::start(|_| {
            reply(
                200,
                &[
                    ("ETag", "\"v2\""),
                    ("Last-Modified", "Tue, 27 Oct 2026 08:00:00 GMT"),
                ],
                r#"<rss version="2.0"><channel></channel></rss>"#,
            )
        })
        .await;
        let res = fetch(
            &http::client(),
            &format!("{}/feed", s.url),
            &Validators::default(),
        )
        .await
        .expect("fetch");
        assert!(!res.not_modified && res.text.contains("<rss"), "{res:?}");
        assert_eq!(res.etag, "\"v2\"");
        assert_eq!(res.last_modified, "Tue, 27 Oct 2026 08:00:00 GMT");
        assert_eq!(
            s.requests()[0].header("If-None-Match"),
            "",
            "sent If-None-Match without an ETag"
        );
    }

    #[tokio::test]
    async fn follows_redirects() {
        let base: Arc<OnceLock<String>> = Arc::default();
        let b = base.clone();
        let s = FakeServer::start(move |r: &Req| {
            let url = b.get().cloned().unwrap_or_default();
            match r.path.as_str() {
                "/rss" => reply(308, &[("Location", "/rss/")], ""),
                "/a" => reply(301, &[("Location", &format!("{url}/b"))], ""),
                "/b" => reply(302, &[("Location", &format!("{url}/c"))], ""),
                _ => reply(200, &[], "<rss></rss>"),
            }
        })
        .await;
        base.set(s.url.clone()).unwrap();
        let c = http::client();
        let res = fetch(&c, &format!("{}/rss", s.url), &Validators::default())
            .await
            .expect("fetch");
        assert_eq!(
            res.redirect,
            Some(Redirect {
                to: format!("{}/rss/", s.url),
                permanent: true
            })
        );
        let res = fetch(&c, &format!("{}/a", s.url), &Validators::default())
            .await
            .expect("fetch");
        assert_eq!(
            res.redirect,
            Some(Redirect {
                to: format!("{}/c", s.url),
                permanent: false
            })
        );
    }

    #[tokio::test]
    async fn gives_up_after_too_many_redirects() {
        let s =
            FakeServer::start(|r: &Req| reply(302, &[("Location", &format!("{}x", r.path))], ""))
                .await;
        let err = fetch(
            &http::client(),
            &format!("{}/loop", s.url),
            &Validators::default(),
        )
        .await
        .expect_err("should fail");
        assert_eq!(err.msg, "More than 5 redirects");
    }

    #[tokio::test]
    async fn http_error_with_retry_after() {
        let s = FakeServer::start(|_| reply(503, &[("Retry-After", "120")], "busy")).await;
        let err = fetch(
            &http::client(),
            &format!("{}/feed", s.url),
            &Validators::default(),
        )
        .await
        .expect_err("should fail");
        assert_eq!(err.name, "HttpError");
        assert_eq!(err.msg, "HTTP 503 Service Unavailable");
        assert_eq!(
            err.detail,
            Detail::Http {
                status: 503,
                retry_after: Some(120)
            }
        );
    }

    #[tokio::test]
    async fn stops_too_large_responses() {
        // Written by hand: a server built on hyper would replace a Content-Length that doesn't
        // match the body, and would announce the size of the large body.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listen");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            for conn in listener.incoming().take(2) {
                let Ok(mut conn) = conn else { return };
                let mut buf = [0u8; 4096];
                let n = conn.read(&mut buf).unwrap_or(0);
                if buf[..n].starts_with(b"GET /header ") {
                    let _ = write!(
                        conn,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                        MAX_BYTES + 1
                    );
                    continue;
                }
                // No Content-Length: the body ends when the connection closes.
                let _ = write!(conn, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
                let chunk = vec![0u8; 1024 * 1024];
                for _ in 0..20 {
                    if conn.write_all(&chunk).is_err() {
                        break;
                    }
                }
            }
        });
        for url in [format!("{base}/header"), format!("{base}/stream")] {
            let err = fetch(&http::client(), &url, &Validators::default())
                .await
                .expect_err("should fail");
            assert!(
                err.to_string().contains("larger than 5 MB"),
                "{url}: got {err}"
            );
        }
    }

    #[test]
    fn parse_broken_content_fails() {
        assert!(
            super::super::parse(
                "<html><body>Not a feed</body></html>",
                "https://example.com/"
            )
            .is_err()
        );
    }
}

//! The status page for a combined Homepage widget: GET /status returns JSON with each feed's
//! account, followers, latest post and any errors. GET /api/dashboard returns the same in short
//! form for a start page (see `Dashboard`). Both are meant for an internal network and show no
//! tokens.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use axum::response::Response;
use serde::Serialize;

use crate::{clock, js};

/// One feed's row.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Feed {
    pub name: String,
    /// For example "@news".
    pub account: String,
    /// The account's profile page.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub followers: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub posts: Option<i64>,
    /// The latest post (ISO 8601), if known.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub last_post: String,
    pub ok: bool,
    /// A line for Homepage, for example "195 followers · 12 min ago".
    pub summary: String,
    /// The error without prefix, empty when the feed works. It shows in /status only via
    /// `summary`.
    #[serde(skip)]
    pub problem: String,
}

/// The totals. `posted_last_day` is posts in the last 24 hours.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Totals {
    pub feeds: usize,
    pub posted_last_day: i64,
    pub errors: usize,
}

/// The whole response.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Snapshot {
    pub version: String,
    pub totals: Totals,
    pub feeds: Vec<Feed>,
}

/// A value in the dashboard: a short label and a number.
#[derive(Clone, Debug, Serialize)]
pub struct Metric {
    pub k: &'static str,
    pub v: i64,
}

/// A row in the dashboard.
#[derive(Clone, Debug, Serialize)]
pub struct Item {
    pub name: String,
    pub label: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub href: String,
}

/// A short summary for a start page: at most four values, one row per feed and status "ok" or
/// "warn" (with `message`) when any feed is failing.
#[derive(Clone, Debug, Serialize)]
pub struct Dashboard {
    pub metrics: Vec<Metric>,
    pub items: Vec<Item>,
    pub status: &'static str,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub message: String,
}

/// How many feeds a start page shows.
const MAX_ITEMS: usize = 8;

/// Turns a snapshot into a dashboard.
pub fn to_dashboard(s: &Snapshot) -> Dashboard {
    let (failing, working): (Vec<&Feed>, Vec<&Feed>) =
        s.feeds.iter().partition(|f| !f.problem.is_empty());
    // Failing feeds first, so they show even when there are more than MAX_ITEMS.
    let items = failing
        .iter()
        .chain(&working)
        .take(MAX_ITEMS)
        .map(|f| Item {
            name: f.account.clone(),
            label: f.summary.clone(),
            href: if f.url.starts_with("https://") || f.url.starts_with("http://") {
                f.url.clone()
            } else {
                String::new()
            },
        })
        .collect();
    let (status, message) = match failing.as_slice() {
        [] => ("ok", String::new()),
        [f] => ("warn", format!("{}: {}", f.account, f.problem)),
        _ => (
            "warn",
            format!(
                "{} feeds failing: {}",
                failing.len(),
                failing
                    .iter()
                    .map(|f| f.account.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ),
    };
    Dashboard {
        metrics: vec![
            Metric {
                k: "accounts",
                v: s.totals.feeds as i64,
            },
            Metric {
                k: "last 24 h",
                v: s.totals.posted_last_day,
            },
            Metric {
                k: "errors",
                v: s.totals.errors as i64,
            },
        ],
        items,
        status,
        message,
    }
}

/// Answers GET /status and GET / with the whole snapshot, GET /api/dashboard with a dashboard,
/// and everything else with 404.
pub fn respond(req: &Request, snapshot: &(dyn Fn() -> Snapshot + Send + Sync)) -> Response {
    let not_found = || {
        Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::empty())
            .expect("response")
    };
    if req.method() != Method::GET {
        return not_found();
    }
    let path_and_query = req.uri().path_and_query().map_or("", |p| p.as_str());
    let body = match path_and_query {
        "/status" | "/" => serde_json::to_string(&snapshot()),
        "/api/dashboard" => serde_json::to_string(&to_dashboard(&snapshot())),
        _ => return not_found(),
    };
    match body {
        Ok(body) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::from(body))
            .expect("response"),
        Err(_) => Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::empty())
            .expect("response"),
    }
}

/// The status page as an axum router.
pub fn router(snapshot: Arc<dyn Fn() -> Snapshot + Send + Sync>) -> axum::Router {
    axum::Router::new().fallback(move |req: Request| {
        let snapshot = snapshot.clone();
        async move { respond(&req, &*snapshot) }
    })
}

/// How long ago, in words: "just now", "12 min ago", "3 h ago", "1 day ago", "2 days ago".
pub fn ago(then: i64, now: i64) -> String {
    let minutes = (now - then).div_euclid(60_000);
    if minutes < 1 {
        return "just now".into();
    }
    if minutes < 60 {
        return format!("{minutes} min ago");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("{hours} h ago");
    }
    days_ago(hours / 24)
}

/// "1 day ago" or "N days ago".
fn days_ago(days: i64) -> String {
    if days == 1 {
        "1 day ago".into()
    } else {
        format!("{days} days ago")
    }
}

/// The follower count with its noun: "1 follower", "12,345 followers".
pub fn followers(n: i64) -> String {
    if n == 1 {
        "1 follower".into()
    } else {
        format!("{} followers", format_number(n))
    }
}

/// The same as `ago` for a date without a time of day (YYYY-MM-DD), counted in local time.
pub fn days_ago_date(date: &str, now: i64) -> String {
    let today = clock::format_local(now, "%Y-%m-%d");
    let (Some(t), Some(d)) = (js::parse_date(&today), js::parse_date(date)) else {
        // NaN in JavaScript: Math.round(NaN) <= 0 is false, and the text becomes "NaN days ago".
        return "NaN days ago".into();
    };
    let days = js_round((t - d) as f64 / 86_400_000.0);
    match days {
        ..=0 => "today".into(),
        1 => "yesterday".into(),
        _ => days_ago(days),
    }
}

/// Math.round: halves round up, also for negative numbers.
fn js_round(f: f64) -> i64 {
    (f + 0.5).floor() as i64
}

/// An integer like Intl.NumberFormat("en-US"): thousands are separated by a comma, for example
/// "12,345".
pub fn format_number(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut b = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            b.push(',');
        }
        b.push(c);
    }
    if n < 0 { format!("-{b}") } else { b }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        for (n, want) in [
            (0, "0"),
            (195, "195"),
            (1234, "1,234"),
            (12345, "12,345"),
            (1234567, "1,234,567"),
            (-1234, "-1,234"),
        ] {
            assert_eq!(format_number(n), want);
        }
        for (n, want) in [
            (0, "0 followers"),
            (1, "1 follower"),
            (2, "2 followers"),
            (195, "195 followers"),
            (12345, "12,345 followers"),
        ] {
            assert_eq!(followers(n), want);
        }
        assert_eq!(js_round(-2.5), -2);
        assert_eq!(js_round(2.5), 3);
    }

    /// Serves the status page on a local port and returns its address.
    async fn serve(snapshot: Snapshot) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listen");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let app = router(Arc::new(move || snapshot.clone()));
        tokio::spawn(async move { axum::serve(listener, app).await });
        url
    }

    fn header_of(res: &reqwest::Response, name: &str) -> String {
        res.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    }

    #[tokio::test]
    async fn handler() {
        let url = serve(Snapshot {
            version: "1.0.0".into(),
            totals: Totals {
                feeds: 1,
                posted_last_day: 2,
                errors: 0,
            },
            feeds: vec![],
        })
        .await;
        let c = crate::http::client();
        let res = c.get(format!("{url}/status")).send().await.expect("get");
        assert_eq!(
            header_of(&res, "Content-Type"),
            "application/json; charset=utf-8"
        );
        assert_eq!(header_of(&res, "Cache-Control"), "no-store");
        let body = res.text().await.expect("body");
        assert_eq!(
            body,
            r#"{"version":"1.0.0","totals":{"feeds":1,"postedLastDay":2,"errors":0},"feeds":[]}"#
        );
        assert!(
            serde_json::from_str::<serde_json::Value>(&body).is_ok(),
            "not JSON"
        );
        let res = c.get(format!("{url}/other")).send().await.expect("get");
        assert_eq!(res.status().as_u16(), 404);
    }

    #[test]
    fn dashboard() {
        let ok = Feed {
            account: "@news".into(),
            url: "https://mastodon.example/@news".into(),
            ok: true,
            summary: "195 followers · 12 min ago".into(),
            ..Feed::default()
        };
        let bad = Feed {
            account: "@blog".into(),
            url: "https://mastodon.example/@blog".into(),
            summary: "error: feed not responding (3 in a row)".into(),
            problem: "feed not responding (3 in a row)".into(),
            ..Feed::default()
        };
        let snapshot = Snapshot {
            totals: Totals {
                feeds: 2,
                posted_last_day: 7,
                errors: 1,
            },
            feeds: vec![ok.clone(), bad.clone()],
            ..Snapshot::default()
        };
        let d = to_dashboard(&snapshot);
        let metrics: Vec<(&str, i64)> = d.metrics.iter().map(|m| (m.k, m.v)).collect();
        assert_eq!(metrics, [("accounts", 2), ("last 24 h", 7), ("errors", 1)]);
        assert_eq!(d.status, "warn");
        assert_eq!(d.message, "@blog: feed not responding (3 in a row)");
        // The failing feed comes first.
        assert_eq!(d.items.len(), 2);
        assert_eq!(d.items[0].name, "@blog");
        assert_eq!(
            (&d.items[1].name, &d.items[1].label, &d.items[1].href),
            (&ok.account, &ok.summary, &ok.url)
        );

        let bad2 = Feed {
            account: "@archive".into(),
            ..bad.clone()
        };
        let d = to_dashboard(&Snapshot {
            feeds: vec![bad, ok, bad2],
            ..Snapshot::default()
        });
        assert_eq!(d.message, "2 feeds failing: @blog, @archive");

        // No errors: ok and no message. Only http(s) links, at most eight rows.
        let many = (0..10)
            .map(|_| Feed {
                account: "@x".into(),
                url: "javascript:alert(1)".into(),
                ..Feed::default()
            })
            .collect();
        let d = to_dashboard(&Snapshot {
            feeds: many,
            ..Snapshot::default()
        });
        assert_eq!(d.status, "ok");
        assert_eq!(d.message, "");
        assert_eq!(d.items.len(), 8);
        assert_eq!(d.items[0].href, "");
    }

    #[tokio::test]
    async fn handler_dashboard() {
        let url = serve(Snapshot {
            totals: Totals {
                feeds: 1,
                posted_last_day: 2,
                errors: 0,
            },
            feeds: vec![Feed {
                account: "@news".into(),
                url: "https://mastodon.example/@news".into(),
                ok: true,
                summary: "just now".into(),
                ..Feed::default()
            }],
            ..Snapshot::default()
        })
        .await;
        let c = crate::http::client();
        let res = c
            .get(format!("{url}/api/dashboard"))
            .send()
            .await
            .expect("get");
        assert_eq!(res.status().as_u16(), 200);
        assert_eq!(
            header_of(&res, "Content-Type"),
            "application/json; charset=utf-8"
        );
        assert_eq!(
            res.text().await.expect("body"),
            r#"{"metrics":[{"k":"accounts","v":1},{"k":"last 24 h","v":2},{"k":"errors","v":0}],"items":[{"name":"@news","label":"just now","href":"https://mastodon.example/@news"}],"status":"ok"}"#
        );
        let res = c
            .post(format!("{url}/api/dashboard"))
            .send()
            .await
            .expect("post");
        assert_eq!(res.status().as_u16(), 404, "POST");
    }
}

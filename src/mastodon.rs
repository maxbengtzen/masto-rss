//! The Mastodon API: instance info, token checks, posting and the account's latest posts.
//!
//! Every call has a timeout. Errors are classified (see `Error::mastodon_kind`): network errors,
//! 5xx and 429 are transient, 401/403 mean the token is not accepted, and other 4xx mean Mastodon
//! rejects the request for good. A Deprecation header in a response is passed on to the
//! deprecation handler, so we notice when something we use is being phased out.

use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use regex::Regex;
use reqwest::Method;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use serde::Serialize;
use serde_json::Value;

use crate::error::{Error, Result};
use crate::feed::header_text;
use crate::js;

const TIMEOUT: Duration = Duration::from_secs(30);

/// What we need to know about the instance.
#[derive(Clone, Debug, PartialEq)]
pub struct Instance {
    pub version: String,
    /// api_versions.mastodon; 0 if the instance does not report it (older Mastodon or another
    /// server).
    pub api_version: i64,
    pub max_characters: i64,
    pub characters_per_url: i64,
}

/// The app behind a token.
#[derive(Clone, Debug, PartialEq)]
pub struct App {
    pub name: String,
    pub scopes: Vec<String>,
}

/// The account behind a token.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Account {
    pub id: String,
    pub acct: String,
    pub url: String,
    pub followers: i64,
    pub posts: i64,
    /// The date (YYYY-MM-DD) of the account's latest post, if any.
    pub last_status_at: String,
    pub bot: bool,
}

/// What is sent with a post.
#[derive(Clone, Debug, Default, Serialize)]
pub struct StatusParams {
    pub status: String,
    pub visibility: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub language: String,
    /// Only sent to instances with API version 7 or later.
    #[serde(
        rename = "quote_approval_policy",
        skip_serializing_if = "String::is_empty"
    )]
    pub quote_policy: String,
}

/// A published post.
#[derive(Clone, Debug, PartialEq)]
pub struct Posted {
    pub id: String,
    pub url: String,
}

/// One of the account's latest posts.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Recent {
    pub url: String,
    pub content: String,
    pub card: String,
}

type DeprecationHandler = Box<dyn Fn(&str, &str) + Send + Sync>;

/// Calls Mastodon.
pub struct Client {
    http: reqwest::Client,
    on_deprecation: Mutex<Option<DeprecationHandler>>,
}

static ID_SEGMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[0-9]+$").expect("id regex"));

/// The method and the path without the query, with numeric segments as :id.
fn endpoint(method: &Method, path: &str) -> String {
    let path = path.split('?').next().unwrap_or("");
    let segs: Vec<&str> = path
        .split('/')
        .enumerate()
        .map(|(i, s)| {
            if i > 0 && ID_SEGMENT.is_match(s) {
                ":id"
            } else {
                s
            }
        })
        .collect();
    format!("{method} {}", segs.join("/"))
}

/// String(v) for a value from JSON.
fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => js::format_number(n.as_f64().unwrap_or(f64::NAN)),
        Value::Bool(b) => b.to_string(),
        Value::Array(list) => list
            .iter()
            .map(|x| {
                if x.is_null() {
                    String::new()
                } else {
                    js_string(x)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
        Value::Null => String::new(),
    }
}

fn str_at(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_string)
}

fn int_at(v: Option<&Value>) -> Option<i64> {
    v.and_then(Value::as_i64)
}

/// Whether the scopes are enough to post: write or write:statuses.
pub fn can_post(scopes: &[String]) -> bool {
    scopes.iter().any(|s| s == "write" || s == "write:statuses")
}

struct Call<'a> {
    method: Method,
    token: &'a str,
    body: Option<String>,
    idempotency_key: &'a str,
}

impl Client {
    pub fn new(http: reqwest::Client) -> Client {
        Client {
            http,
            on_deprecation: Mutex::new(None),
        }
    }

    /// Sets what happens when a response has a Deprecation header.
    pub fn set_deprecation_handler(&self, f: impl Fn(&str, &str) + Send + Sync + 'static) {
        *self
            .on_deprecation
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Box::new(f));
    }

    async fn call(&self, base: &str, path: &str, c: Call<'_>) -> Result<Value> {
        let mut req = self
            .http
            .request(c.method.clone(), format!("{base}{path}"))
            .timeout(TIMEOUT)
            .header(ACCEPT, "application/json");
        if !c.token.is_empty() {
            req = req.header(AUTHORIZATION, format!("Bearer {}", c.token));
        }
        if let Some(body) = c.body {
            req = req.header(CONTENT_TYPE, "application/json").body(body);
        }
        if !c.idempotency_key.is_empty() {
            req = req.header("Idempotency-Key", c.idempotency_key);
        }
        let res = req.send().await.map_err(|e| Error::fetch(&e))?;
        let deprecation = header_text(res.headers(), "Deprecation");
        if !deprecation.is_empty()
            && let Some(f) = &*self
                .on_deprecation
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        {
            f(&endpoint(&c.method, path), &deprecation);
        }
        let status = res.status().as_u16();
        let reset = header_text(res.headers(), "X-RateLimit-Reset");
        let raw = res.bytes().await.map_err(|e| Error::fetch(&e))?;
        let text = String::from_utf8_lossy(&raw);
        if !(200..=299).contains(&status) {
            let mut detail = js::slice16(&text, 0, 200);
            if let Ok(Value::Object(m)) = serde_json::from_slice::<Value>(&raw)
                && let Some(e) = m.get("error").filter(|e| !e.is_null())
            {
                detail = js_string(e);
            }
            let mut msg = format!("HTTP {status}");
            if !detail.is_empty() {
                msg = format!("{msg}: {detail}");
            }
            return Err(Error::mastodon(status, msg, js::parse_date(&reset)));
        }
        let text = if text.is_empty() { "{}".into() } else { text };
        serde_json::from_str(&text).map_err(|e| Error::named("SyntaxError", e.to_string()))
    }

    async fn get(&self, base: &str, path: &str, token: &str) -> Result<Value> {
        self.call(
            base,
            path,
            Call {
                method: Method::GET,
                token,
                body: None,
                idempotency_key: "",
            },
        )
        .await
    }

    /// Reads the instance's version and limits. Needs no token.
    pub async fn instance(&self, base: &str) -> Result<Instance> {
        let j = self.get(base, "/api/v2/instance", "").await?;
        let statuses = j.get("configuration").and_then(|c| c.get("statuses"));
        Ok(Instance {
            version: str_at(&j, "version").unwrap_or_else(|| "unknown".into()),
            api_version: int_at(j.get("api_versions").and_then(|a| a.get("mastodon"))).unwrap_or(0),
            max_characters: int_at(statuses.and_then(|s| s.get("max_characters"))).unwrap_or(500),
            characters_per_url: int_at(statuses.and_then(|s| s.get("characters_reserved_per_url")))
                .unwrap_or(23),
        })
    }

    /// The app behind the token and its scopes. Needs no scope since Mastodon 4.3.
    pub async fn verify_app(&self, base: &str, token: &str) -> Result<App> {
        let j = self
            .get(base, "/api/v1/apps/verify_credentials", token)
            .await?;
        Ok(App {
            name: str_at(&j, "name").unwrap_or_default(),
            scopes: j
                .get("scopes")
                .and_then(Value::as_array)
                .map(|s| {
                    s.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    /// Reads the account behind the token.
    pub async fn verify_account(&self, base: &str, token: &str) -> Result<Account> {
        let j = self
            .get(base, "/api/v1/accounts/verify_credentials", token)
            .await?;
        let text = |k: &str| j.get(k).map(js_string).unwrap_or_default();
        Ok(Account {
            id: text("id"),
            acct: text("acct"),
            url: text("url"),
            followers: int_at(j.get("followers_count")).unwrap_or(0),
            posts: int_at(j.get("statuses_count")).unwrap_or(0),
            last_status_at: str_at(&j, "last_status_at").unwrap_or_default(),
            bot: j.get("bot").and_then(Value::as_bool).unwrap_or(false),
        })
    }

    /// Publishes a post with an Idempotency-Key.
    pub async fn post(
        &self,
        base: &str,
        token: &str,
        params: &StatusParams,
        idempotency_key: &str,
    ) -> Result<Posted> {
        let body = serde_json::to_string(params).map_err(|e| Error::plain(e.to_string()))?;
        let j = self
            .call(
                base,
                "/api/v1/statuses",
                Call {
                    method: Method::POST,
                    token,
                    body: Some(body),
                    idempotency_key,
                },
            )
            .await?;
        Ok(Posted {
            id: j.get("id").map(js_string).unwrap_or_default(),
            url: str_at(&j, "url")
                .or_else(|| str_at(&j, "uri"))
                .unwrap_or_default(),
        })
    }

    /// The account's latest own posts, without replies and boosts.
    pub async fn recent_statuses(
        &self,
        base: &str,
        token: &str,
        account_id: &str,
    ) -> Result<Vec<Recent>> {
        let path = format!(
            "/api/v1/accounts/{}/statuses?limit=40&exclude_replies=true&exclude_reblogs=true",
            js::encode_uri_component(account_id)
        );
        let j = self.get(base, &path, token).await?;
        let Value::Array(list) = j else {
            return Err(Error::named("SyntaxError", "expected a list of posts"));
        };
        Ok(list
            .iter()
            .map(|s| Recent {
                url: str_at(s, "url")
                    .or_else(|| str_at(s, "uri"))
                    .unwrap_or_default(),
                content: str_at(s, "content").unwrap_or_default(),
                card: s
                    .get("card")
                    .and_then(|c| str_at(c, "url"))
                    .unwrap_or_default(),
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::MastodonKind;
    use crate::http;
    use crate::testutil::{FakeServer, json_reply, reply};
    use serde_json::json;
    use std::sync::Arc;

    /// Answers every request with `status` and `body` (JSON unless it is a string) and `headers`.
    async fn server(
        status: u16,
        body: Value,
        headers: &'static [(&'static str, &'static str)],
    ) -> FakeServer {
        FakeServer::start(move |_| {
            let mut hs = headers.to_vec();
            let text = match &body {
                Value::String(s) => s.clone(),
                v => {
                    hs.push(("Content-Type", "application/json"));
                    v.to_string()
                }
            };
            reply(status, &hs, text)
        })
        .await
    }

    fn client() -> Client {
        Client::new(http::client())
    }

    #[tokio::test]
    async fn instance() {
        let s = server(
            200,
            json!({"version": "4.7.3", "api_versions": {"mastodon": 11},
                "configuration": {"statuses": {"max_characters": 1000, "characters_reserved_per_url": 23}}}),
            &[],
        )
        .await;
        let c = client();
        let info = c.instance(&s.url).await.expect("instance");
        assert_eq!(
            info,
            Instance {
                version: "4.7.3".into(),
                api_version: 11,
                max_characters: 1000,
                characters_per_url: 23
            }
        );
        let req = &s.requests()[0];
        assert_eq!(req.path, "/api/v2/instance");
        assert_eq!(req.header("Authorization"), "");
        let s2 = server(200, json!({"version": "0.22.3 git-abc"}), &[]).await;
        assert_eq!(
            c.instance(&s2.url).await.expect("instance"),
            Instance {
                version: "0.22.3 git-abc".into(),
                api_version: 0,
                max_characters: 500,
                characters_per_url: 23
            },
            "defaults"
        );
    }

    #[tokio::test]
    async fn verify_app_can_post_verify_account() {
        let s = server(
            200,
            json!({"name": "masto-rss", "scopes": ["read", "profile", "write"]}),
            &[],
        )
        .await;
        let c = client();
        let app = c.verify_app(&s.url, "secret").await.expect("app");
        assert_eq!(
            app,
            App {
                name: "masto-rss".into(),
                scopes: vec!["read".into(), "profile".into(), "write".into()]
            }
        );
        assert_eq!(s.requests()[0].header("Authorization"), "Bearer secret");
        assert!(can_post(&app.scopes));
        assert!(can_post(&["write:statuses".to_string()]));
        assert!(!can_post(&["read".to_string(), "write:media".to_string()]));
        let s2 = server(
            200,
            json!({"id": "1", "acct": "news", "url": "https://mastodon.example/@news", "followers_count": 195,
                "statuses_count": 36350, "last_status_at": "2026-10-26", "bot": true}),
            &[],
        )
        .await;
        let acc = c.verify_account(&s2.url, "secret").await.expect("account");
        assert_eq!(
            acc,
            Account {
                id: "1".into(),
                acct: "news".into(),
                url: "https://mastodon.example/@news".into(),
                followers: 195,
                posts: 36350,
                last_status_at: "2026-10-26".into(),
                bot: true
            }
        );
    }

    #[tokio::test]
    async fn post_sends_text_settings_and_key() {
        let s = server(
            200,
            json!({"id": "99", "url": "https://mastodon.example/@news/99"}),
            &[],
        )
        .await;
        let params = StatusParams {
            status: "Hello\n\nhttps://example.com".into(),
            visibility: "public".into(),
            language: "sv".into(),
            quote_policy: "nobody".into(),
        };
        let posted = client()
            .post(&s.url, "secret", &params, "key-1")
            .await
            .expect("post");
        assert_eq!(
            posted,
            Posted {
                id: "99".into(),
                url: "https://mastodon.example/@news/99".into()
            }
        );
        let req = &s.requests()[0];
        assert_eq!(req.path, "/api/v1/statuses");
        assert_eq!(req.header("Idempotency-Key"), "key-1");
        assert!(req.header("User-Agent").starts_with("masto-rss/"));
        assert_eq!(
            req.text(),
            r#"{"status":"Hello\n\nhttps://example.com","visibility":"public","language":"sv","quote_approval_policy":"nobody"}"#
        );
    }

    fn simple_post() -> StatusParams {
        StatusParams {
            status: "x".into(),
            visibility: "public".into(),
            ..StatusParams::default()
        }
    }

    #[tokio::test]
    async fn errors_are_classified() {
        let cases = [
            (
                401,
                json!({"error": "The access token is invalid"}),
                "HTTP 401: The access token is invalid",
                MastodonKind::Auth,
            ),
            (
                422,
                json!({"error": "Validation failed: Text character limit of 500 exceeded"}),
                "HTTP 422: Validation failed: Text character limit of 500 exceeded",
                MastodonKind::Rejected,
            ),
            (
                502,
                json!("<html>Bad gateway</html>"),
                "HTTP 502: <html>Bad gateway</html>",
                MastodonKind::Transient,
            ),
        ];
        for (status, body, message, kind) in cases {
            let s = server(status, body, &[]).await;
            let err = client()
                .post(&s.url, "t", &simple_post(), "k")
                .await
                .expect_err("should fail");
            assert_eq!(err.name, "MastodonError", "{status}");
            assert_eq!(err.msg, message, "{status}");
            assert_eq!(err.mastodon_kind(), Some(kind), "{status}");
        }
    }

    #[tokio::test]
    async fn rate_limit_reset() {
        let s = server(
            429,
            json!({"error": "Too many requests"}),
            &[("X-RateLimit-Reset", "2026-10-26T12:05:00.150Z")],
        )
        .await;
        let err = client()
            .post(&s.url, "t", &simple_post(), "k")
            .await
            .expect_err("should fail");
        let want = "2026-10-26T12:05:00.150Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond();
        assert_eq!(err.mastodon_kind(), Some(MastodonKind::Transient));
        assert_eq!(
            err.detail,
            crate::error::Detail::Mastodon {
                status: 429,
                reset_at: Some(want)
            }
        );
    }

    #[tokio::test]
    async fn deprecation_header_reported() {
        let s = server(
            200,
            json!({"version": "5.0.0"}),
            &[("Deprecation", "@1700000000")],
        )
        .await;
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let c = client();
        let s2 = seen.clone();
        c.set_deprecation_handler(move |endpoint, value| {
            s2.lock().unwrap().push(format!("{endpoint} {value}"))
        });
        c.instance(&s.url).await.expect("instance");
        assert_eq!(*seen.lock().unwrap(), ["GET /api/v2/instance @1700000000"]);
    }

    #[tokio::test]
    async fn recent_statuses() {
        let s = FakeServer::start(|_| {
            json_reply(
                200,
                json!([{"url": "https://mastodon.example/@news/1", "content": "<p>A</p>",
                    "card": {"url": "https://example.com/a"}}, {"uri": "https://mastodon.example/@news/2"}]),
            )
        })
        .await;
        let got = client()
            .recent_statuses(&s.url, "t", "42")
            .await
            .expect("statuses");
        assert_eq!(
            s.requests()[0].uri,
            "/api/v1/accounts/42/statuses?limit=40&exclude_replies=true&exclude_reblogs=true"
        );
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].card, "https://example.com/a");
        assert_eq!(got[1].url, "https://mastodon.example/@news/2");
    }

    #[test]
    fn endpoints() {
        assert_eq!(
            endpoint(&Method::GET, "/api/v1/accounts/123/statuses?limit=40"),
            "GET /api/v1/accounts/:id/statuses"
        );
        assert_eq!(js_string(&serde_json::json!([1, null, "a"])), "1,,a");
    }
}

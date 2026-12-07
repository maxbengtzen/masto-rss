//! Empties a feed's outbox: pending posts are sent oldest first, one at a time.
//!
//! - Success: the post is marked as posted, with its URL.
//! - Mastodon rejects it for good (for example 422): it fails, and the next post is taken.
//! - Token not accepted (401/403): nothing more is sent for the account, and the post stays
//!   pending.
//! - Transient error: the post waits and is retried after 1, 5, 15, 60 and then 360 minutes. On
//!   429 it waits until Mastodon's window opens again.
//! - If a post has waited longer than Mastodon remembers the Idempotency-Key (one hour), the
//!   account's latest posts are checked first, so a post that actually got through is not posted
//!   twice.
//! - If it has waited longer than MAX_AGE (for example while a token was broken), it is not sent
//!   at all.

use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;

use crate::config::Feed;
use crate::error::{Detail, Error, MastodonKind, Result};
use crate::feed::{decode_entities, normalize_link};
use crate::mastodon::{self, StatusParams};
use crate::store::{Post, Store};

/// How long Mastodon remembers an Idempotency-Key.
pub const IDEMPOTENCY_WINDOW_MS: i64 = 3_600_000;

const RETRY_MINUTES: [i64; 5] = [1, 5, 15, 60, 360];

/// The pause between two posts to the same account, so they arrive in order and not in a burst.
pub const SPACING: Duration = Duration::from_secs(2);

/// What we need to know about the account.
#[derive(Clone, Debug, Default)]
pub struct Account {
    /// The account id. Needed to check a post that has waited longer than an hour.
    pub id: String,
    /// True if the instance accepts the quote policy setting (API version 7 or later).
    pub quotes: bool,
}

/// A sent post.
#[derive(Clone, Debug)]
pub struct Sent {
    pub post: Post,
    pub url: String,
    pub already_there: bool,
}

/// A post that Mastodon rejected.
#[derive(Clone, Debug)]
pub struct Failed {
    pub post: Post,
    pub error: String,
}

/// A transient error that stopped delivery.
#[derive(Clone, Debug)]
pub struct Retry {
    // Only the tests read it; the log uses `error` and `next_attempt_at`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub post: Post,
    pub error: String,
    pub next_attempt_at: i64,
}

/// What happened.
#[derive(Clone, Debug, Default)]
pub struct Delivered {
    pub sent: Vec<Sent>,
    pub failed: Vec<Failed>,
    /// Posts that waited longer than MAX_AGE and were therefore never sent.
    pub expired: Vec<Post>,
    /// A transient error stopped delivery; the rest wait for the next attempt.
    pub retry: Option<Retry>,
    /// The token is not accepted. Nothing more is sent for the account.
    pub auth_error: Option<Error>,
}

/// The clock and the pause, replaceable in tests.
pub struct Options<'a> {
    pub now: &'a (dyn Fn() -> i64 + Sync),
    pub spacing: Duration,
}

static HREF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"href="([^"]+)""#).expect("href regex"));

/// The URL of one of the account's latest posts that links to the same thing, if any does.
async fn find_existing(
    client: &mastodon::Client,
    f: &Feed,
    account_id: &str,
    link: &str,
) -> Option<String> {
    let wanted = normalize_link(link);
    // If the check cannot be made, the post is posted as usual.
    let statuses = client
        .recent_statuses(&f.mastodon_url, &f.token, account_id)
        .await
        .ok()?;
    statuses.into_iter().find_map(|s| {
        let mut urls = vec![s.card.clone()];
        urls.extend(
            HREF.captures_iter(&s.content)
                .map(|m| decode_entities(&m[1])),
        );
        urls.iter()
            .any(|u| !u.is_empty() && normalize_link(u) == wanted)
            .then_some(s.url)
    })
}

/// Sends what is waiting in the feed's outbox.
pub async fn deliver(
    client: &mastodon::Client,
    f: &Feed,
    st: &Store,
    account: &Account,
    opts: Options<'_>,
) -> Result<Delivered> {
    let now = opts.now;
    let mut result = Delivered::default();
    let due = st.lock().due_posts(&f.name, now())?;
    for (i, post) in due.into_iter().enumerate() {
        if f.max_age_ms > 0 && now() - post.created_at > f.max_age_ms {
            st.lock()
                .mark_failed(&post.id, "waited longer than MAX_AGE")?;
            result.expired.push(post);
            continue;
        }
        if i > 0 && !opts.spacing.is_zero() {
            tokio::time::sleep(opts.spacing).await;
        }
        if post.attempts > 0
            && !account.id.is_empty()
            && !post.link.is_empty()
            && now() - post.created_at > IDEMPOTENCY_WINDOW_MS
            && let Some(existing) = find_existing(client, f, &account.id, &post.link).await
        {
            st.lock().mark_posted(&post.id, &existing, now())?;
            result.sent.push(Sent {
                post,
                url: existing,
                already_there: true,
            });
            continue;
        }
        let params = StatusParams {
            status: post.status.clone(),
            visibility: f.visibility.clone(),
            language: post.language.clone(),
            quote_policy: if account.quotes {
                f.quote_policy.clone()
            } else {
                String::new()
            },
        };
        let err = match client
            .post(&f.mastodon_url, &f.token, &params, &post.id)
            .await
        {
            Ok(status) => {
                st.lock().mark_posted(&post.id, &status.url, now())?;
                result.sent.push(Sent {
                    post,
                    url: status.url,
                    already_there: false,
                });
                continue;
            }
            Err(err) => err,
        };
        let message = err.msg.clone();
        match err.mastodon_kind() {
            Some(MastodonKind::Auth) => {
                st.lock()
                    .mark_retry(&post.id, now() + 3_600_000, &message)?;
                result.auth_error = Some(err);
                break;
            }
            Some(MastodonKind::Rejected) => {
                st.lock().mark_failed(&post.id, &message)?;
                result.failed.push(Failed {
                    post,
                    error: message,
                });
                continue;
            }
            _ => {}
        }
        let delay_ms = match err.detail {
            Detail::Mastodon {
                status: 429,
                reset_at: Some(reset),
            } if reset != 0 => (reset - now()).max(60_000),
            _ => {
                let attempt = usize::try_from(post.attempts).unwrap_or(0);
                RETRY_MINUTES[attempt.min(RETRY_MINUTES.len() - 1)] * 60_000
            }
        };
        let next = now() + delay_ms;
        st.lock().mark_retry(&post.id, next, &message)?;
        result.retry = Some(Retry {
            post,
            error: message,
            next_attempt_at: next,
        });
        break;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::http;
    use crate::testutil::{FakeServer, Req, json_reply, reply};
    use axum::response::Response;
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};

    /// 2026-10-26 12:00 UTC.
    fn now_ms() -> i64 {
        "2026-10-26T12:00:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond()
    }

    type ReplyFn = Box<dyn Fn(usize) -> Response + Send + Sync>;

    struct FakeMastodon {
        srv: FakeServer,
        reply: Arc<Mutex<ReplyFn>>,
    }

    impl FakeMastodon {
        /// Posts are answered by `reply` with the post's number (from 1); anything else gets the
        /// account's latest posts: one that links to a.
        async fn start(reply: impl Fn(usize) -> Response + Send + Sync + 'static) -> FakeMastodon {
            let r: Arc<Mutex<ReplyFn>> = Arc::new(Mutex::new(Box::new(reply)));
            let count = Arc::new(Mutex::new(0usize));
            let r2 = r.clone();
            let srv = FakeServer::start(move |req: &Req| {
                if req.method == "POST" {
                    let n = {
                        let mut c = count.lock().unwrap();
                        *c += 1;
                        *c
                    };
                    return (r2.lock().unwrap())(n);
                }
                json_reply(
                    200,
                    json!([{"url": "https://mastodon.example/@news/1",
                        "content": "<p>A <a href=\"https://example.com/a/?utm_source=rss&amp;utm_medium=feed\">link</a></p>",
                        "card": null}]),
                )
            })
            .await;
            FakeMastodon { srv, reply: r }
        }

        fn set_reply(&self, f: impl Fn(usize) -> Response + Send + Sync + 'static) {
            *self.reply.lock().unwrap() = Box::new(f);
        }

        fn posts(&self) -> Vec<Req> {
            self.srv
                .requests()
                .into_iter()
                .filter(|r| r.method == "POST")
                .collect()
        }

        fn bodies(&self) -> Vec<Value> {
            self.posts().iter().map(Req::json).collect()
        }

        fn keys(&self) -> Vec<String> {
            self.posts()
                .iter()
                .map(|r| r.header("Idempotency-Key"))
                .collect()
        }

        fn paths(&self) -> Vec<String> {
            self.srv.requests().into_iter().map(|r| r.uri).collect()
        }
    }

    fn json_fn(status: u16, body: Value) -> impl Fn(usize) -> Response + Send + Sync + 'static {
        move |_| json_reply(status, body.clone())
    }

    fn setup(m: &FakeMastodon) -> (Feed, Store) {
        let cfg = Config::load([
            ("MASTODON_URL", m.srv.url.as_str()),
            ("FEED_NEWS_URL", "https://example.com/feed/"),
            ("FEED_NEWS_TOKEN", "t"),
            ("FEED_NEWS_QUOTE_POLICY", "followers"),
        ])
        .expect("config");
        let st = Store::open(":memory:").expect("store");
        (cfg.feeds[0].clone(), st)
    }

    fn queue(st: &Store, id: &str, title: &str, created_at: i64) {
        st.lock()
            .enqueue(
                &Post {
                    id: id.into(),
                    feed: "news".into(),
                    title: title.into(),
                    link: format!("https://example.com/{id}/"),
                    status: format!("{title}\n\nhttps://example.com/{id}/"),
                    language: "sv".into(),
                    ..Post::default()
                },
                created_at,
            )
            .expect("enqueue");
    }

    async fn run_at(f: &Feed, st: &Store, acc: Account, now: i64) -> Delivered {
        let client = mastodon::Client::new(http::client());
        let now_fn = move || now;
        deliver(
            &client,
            f,
            st,
            &acc,
            Options {
                now: &now_fn,
                spacing: Duration::ZERO,
            },
        )
        .await
        .expect("deliver")
    }

    fn quotes() -> Account {
        Account {
            quotes: true,
            ..Account::default()
        }
    }

    #[tokio::test]
    async fn oldest_first_with_key_language_and_quotes() {
        let m = FakeMastodon::start(|n| {
            json_reply(
                200,
                json!({"id": n, "url": format!("https://mastodon.example/@news/{n}")}),
            )
        })
        .await;
        let (f, st) = setup(&m);
        let now = now_ms();
        queue(&st, "a", "First", now - 2000);
        queue(&st, "b", "Second", now - 1000);
        let res = run_at(&f, &st, quotes(), now).await;
        assert_eq!(res.sent.len(), 2, "{:?}", res.sent);
        assert_eq!(res.sent[0].post.title, "First");
        assert_eq!(res.sent[0].url, "https://mastodon.example/@news/1");
        assert_eq!(res.sent[1].url, "https://mastodon.example/@news/2");
        assert_eq!(m.keys(), ["a", "b"]);
        assert_eq!(
            m.bodies()[0],
            json!({"status": "First\n\nhttps://example.com/a/", "visibility": "public", "language": "sv",
                "quote_approval_policy": "followers"})
        );
        assert_eq!(st.lock().get_post("a").unwrap().unwrap().state, "posted");
        assert!(
            st.lock().due_posts("news", now).unwrap().is_empty(),
            "still in the outbox"
        );
    }

    #[tokio::test]
    async fn no_quote_policy_when_unsupported() {
        let m = FakeMastodon::start(json_fn(200, json!({"id": "1", "url": "u"}))).await;
        let (f, st) = setup(&m);
        queue(&st, "a", "First", now_ms());
        run_at(&f, &st, Account::default(), now_ms()).await;
        assert!(
            m.bodies()[0].get("quote_approval_policy").is_none(),
            "quote policy was sent"
        );
    }

    #[tokio::test]
    async fn rejected_fails_but_next_is_sent() {
        let m = FakeMastodon::start(|n| {
            if n == 1 {
                json_reply(422, json!({"error": "Validation failed"}))
            } else {
                json_reply(200, json!({"id": "2", "url": "u2"}))
            }
        })
        .await;
        let (f, st) = setup(&m);
        let now = now_ms();
        queue(&st, "a", "Too long", now - 2000);
        queue(&st, "b", "Okay", now - 1000);
        let res = run_at(&f, &st, quotes(), now).await;
        assert_eq!(res.failed.len(), 1, "{:?}", res.failed);
        assert_eq!(res.failed[0].post.title, "Too long");
        assert_eq!(res.failed[0].error, "HTTP 422: Validation failed");
        assert_eq!(res.sent.len(), 1);
        assert_eq!(res.sent[0].post.title, "Okay");
        assert_eq!(st.lock().get_post("a").unwrap().unwrap().state, "failed");
    }

    #[tokio::test]
    async fn transient_and_429_retry() {
        let m = FakeMastodon::start(|_| reply(503, &[], "busy")).await;
        let (f, st) = setup(&m);
        let now = now_ms();
        queue(&st, "a", "First", now - 2000);
        queue(&st, "b", "Second", now - 1000);
        let res = run_at(&f, &st, quotes(), now).await;
        let retry = res.retry.expect("retry");
        assert_eq!(retry.next_attempt_at, now + 60_000);
        assert_eq!(m.bodies().len(), 1);
        assert_eq!(st.lock().get_post("a").unwrap().unwrap().attempts, 1);
        let due = st.lock().due_posts("news", now).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, "b");

        let reset = "2026-10-26T12:30:00Z";
        m.set_reply(move |_| {
            let mut r = json_reply(429, json!({"error": "Too many requests"}));
            r.headers_mut()
                .insert("X-RateLimit-Reset", reset.parse().unwrap());
            r
        });
        let res = run_at(&f, &st, quotes(), now + 60_000).await;
        let retry = res.retry.expect("retry");
        let want = reset.parse::<jiff::Timestamp>().unwrap().as_millisecond();
        assert_eq!(retry.post.id, "a");
        assert_eq!(retry.next_attempt_at, want);
    }

    #[tokio::test]
    async fn denied_token_stops_account() {
        let m = FakeMastodon::start(json_fn(
            401,
            json!({"error": "The access token was revoked"}),
        ))
        .await;
        let (f, st) = setup(&m);
        queue(&st, "a", "First", now_ms());
        let res = run_at(&f, &st, quotes(), now_ms()).await;
        let err = res.auth_error.expect("auth error");
        assert!(
            matches!(err.detail, Detail::Mastodon { status: 401, .. }),
            "{err:?}"
        );
        assert_eq!(st.lock().get_post("a").unwrap().unwrap().state, "pending");
    }

    #[tokio::test]
    async fn after_an_hour_account_is_checked_first() {
        let m = FakeMastodon::start(json_fn(
            200,
            json!({"id": "7", "url": "https://mastodon.example/@news/7"}),
        ))
        .await;
        let (f, st) = setup(&m);
        let now = now_ms();
        queue(
            &st,
            "a",
            "Got through anyway",
            now - IDEMPOTENCY_WINDOW_MS - 1000,
        );
        queue(
            &st,
            "b",
            "Never got through",
            now - IDEMPOTENCY_WINDOW_MS - 500,
        );
        st.lock().mark_retry("a", now, "timeout").unwrap();
        st.lock().mark_retry("b", now, "timeout").unwrap();
        let acc = Account {
            id: "42".into(),
            quotes: true,
        };
        let res = run_at(&f, &st, acc, now).await;
        assert_eq!(res.sent.len(), 2, "{:?}", res.sent);
        assert_eq!(res.sent[0].post.id, "a");
        assert!(res.sent[0].already_there);
        assert!(!res.sent[1].already_there);
        assert_eq!(m.bodies().len(), 1);
        assert!(
            m.paths()
                .iter()
                .any(|p| p.starts_with("/api/v1/accounts/42/statuses")),
            "did not check the account: {:?}",
            m.paths()
        );
    }

    #[tokio::test]
    async fn expired_not_sent() {
        let m = FakeMastodon::start(json_fn(200, json!({"id": "1", "url": "u"}))).await;
        let (f, st) = setup(&m);
        let now = now_ms();
        queue(&st, "a", "Old", now - f.max_age_ms - 1000);
        let res = run_at(&f, &st, quotes(), now).await;
        assert_eq!(res.expired.len(), 1);
        assert!(m.bodies().is_empty());
        assert_eq!(st.lock().get_post("a").unwrap().unwrap().state, "failed");
    }
}

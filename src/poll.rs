//! One poll of a feed: fetch, parse and decide what is new and what should be posted.
//!
//! The guards against floods and duplicates:
//! - An item counts as seen if any of its keys (GUID or normalized link) has been seen.
//! - New feed: everything present is marked as seen, and only the latest `backfill` are posted.
//! - If more than half of a feed with at least ten items looks new at once, without being newer
//!   than the latest seen in the feed, something is wrong (for example new links and GUIDs for
//!   everything): everything is marked as seen and nothing is posted. Many new items with later
//!   dates, as when a site publishes a whole morning's articles at once, is not a problem.
//! - Items older than `max_age_ms` are not posted.
//! - At most `max_posts_per_poll` per poll, oldest first. The rest wait for the next poll.

use std::collections::HashSet;
use std::fmt::Write;

use crate::config::Feed;
use crate::error::{Error, Result};
use crate::feed::{self, Item, Redirect, Validators};
use crate::format::{self, Fields, Limits};
use crate::store::{FeedState, Post, Store};

/// Keys that have not been in the feed for this long are forgotten.
pub const FORGET_AFTER_MS: i64 = 30 * 24 * 3600 * 1000;
/// Sent and failed posts are kept in the outbox for this long.
pub const KEEP_POSTS_MS: i64 = 90 * 24 * 3600 * 1000;
pub const ANOMALY_MIN_ITEMS: usize = 10;

/// The post's id, which is also its Idempotency-Key: the same feed and item always give the same
/// id, so a retry never becomes a new post and the same item cannot end up in the outbox twice.
pub fn post_id(feed_name: &str, key: &str) -> String {
    let sum = ring::digest::digest(
        &ring::digest::SHA256,
        format!("masto-rss\n{feed_name}\n{key}").as_bytes(),
    );
    let mut hex = String::with_capacity(32);
    for b in &sum.as_ref()[..16] {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

/// Why everything new was skipped, if it was.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Reason {
    #[default]
    None,
    FirstRun,
    Anomaly,
}

/// What is done with the feed's new items.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Decision {
    /// What should be posted, oldest first.
    pub post: Vec<Item>,
    /// New items that are marked as seen without being posted.
    pub skipped: Vec<Item>,
    /// New items that wait for the next poll.
    pub deferred: Vec<Item>,
    pub reason: Reason,
}

/// The feed settings that the decision depends on.
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    pub max_age_ms: i64,
    pub max_posts_per_poll: usize,
    pub backfill: usize,
}

/// The posting order: dated items oldest first, then undated ones in reverse feed order.
fn oldest_first(items: Vec<&Item>) -> Vec<Item> {
    let mut dated: Vec<&Item> = items
        .iter()
        .copied()
        .filter(|i| i.published.is_some())
        .collect();
    dated.sort_by_key(|i| i.published);
    let undated = items
        .iter()
        .rev()
        .copied()
        .filter(|i| i.published.is_none());
    dated.into_iter().chain(undated).cloned().collect()
}

/// Decides what should be posted. `seen[i]` applies to `items[i]`. `newest_seen` is the latest
/// publication date previously seen in the feed, if known.
pub fn decide(
    items: &[Item],
    seen: &[bool],
    first_run: bool,
    opts: Options,
    now: i64,
    newest_seen: Option<i64>,
) -> Decision {
    let fresh: Vec<&Item> = items
        .iter()
        .zip(seen)
        .filter(|(_, seen)| !**seen)
        .map(|(i, _)| i)
        .collect();
    if first_run {
        let mut ordered = oldest_first(fresh);
        let keep = opts.backfill.min(ordered.len());
        let post = ordered.split_off(ordered.len() - keep);
        return Decision {
            post,
            skipped: ordered,
            reason: Reason::FirstRun,
            ..Decision::default()
        };
    }
    // Only new items that are not newer than what has already been seen can be old items with new
    // keys.
    let suspect = fresh
        .iter()
        .filter(|i| match (newest_seen, i.published) {
            (Some(newest), Some(p)) => p <= newest,
            _ => true,
        })
        .count();
    if items.len() >= ANOMALY_MIN_ITEMS && suspect as f64 > items.len() as f64 / 2.0 {
        return Decision {
            skipped: fresh.into_iter().cloned().collect(),
            reason: Reason::Anomaly,
            ..Decision::default()
        };
    }
    let cutoff = if opts.max_age_ms != 0 {
        now - opts.max_age_ms
    } else {
        i64::MIN
    };
    let (old, young): (Vec<&Item>, Vec<&Item>) = fresh
        .into_iter()
        .partition(|i| i.published.is_some_and(|p| p < cutoff));
    let mut ordered = oldest_first(young);
    let deferred = ordered.split_off(opts.max_posts_per_poll.min(ordered.len()));
    Decision {
        post: ordered,
        skipped: old.into_iter().cloned().collect(),
        deferred,
        reason: Reason::None,
    }
}

/// Makes the same item appearing twice in a feed count once.
fn unique(items: Vec<Item>) -> Vec<Item> {
    let mut keys = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        if item.keys.iter().any(|k| keys.contains(k)) {
            continue;
        }
        keys.extend(item.keys.iter().cloned());
        out.push(item);
    }
    out
}

/// A post that was added to the outbox (in dry run: that would have been added).
#[derive(Clone, Debug, PartialEq)]
pub struct Queued {
    pub title: String,
    pub link: String,
    /// The post's text, as it will be posted.
    pub status: String,
}

/// One poll. `unchanged` means 304; then only `redirect` and `previous_failures` are set.
#[derive(Clone, Debug, Default)]
pub struct Polled {
    pub unchanged: bool,
    pub redirect: Option<Redirect>,
    /// The number of failed polls in a row before this one.
    pub previous_failures: i64,
    pub queued: Vec<Queued>,
    /// The feed's language. Only the tests read it; the posts carry their own.
    #[cfg_attr(not(test), allow(dead_code))]
    pub language: String,
    /// The number of items in the feed that can be recognized.
    pub items: usize,
    /// The number of items with neither id nor link, which cannot be recognized.
    pub unrecognized: usize,
    pub decision: Decision,
}

/// A poll that failed.
#[derive(Debug)]
pub enum PollError {
    /// Fetching or parsing failed; `failures` is the number in a row, including this one.
    Feed { failures: i64, error: Error },
    /// The database failed.
    Store(Error),
}

impl From<Error> for PollError {
    fn from(e: Error) -> PollError {
        PollError::Store(e)
    }
}

/// The settings for one poll.
pub struct PollOptions<'a> {
    /// Save nothing.
    pub dry_run: bool,
    /// The instance's limits on post length.
    pub limits: Limits,
    pub now: i64,
    pub http: &'a reqwest::Client,
}

/// Runs one poll of the feed.
pub async fn poll(f: &Feed, st: &Store, opts: PollOptions<'_>) -> Result<Polled, PollError> {
    let state = st.lock().get_feed(&f.name)?;
    let now = opts.now;
    // ETag, Last-Modified and the latest date only apply to the URL they came from.
    let same_url = state.as_ref().filter(|s| s.url == f.url);
    let validators = same_url.map_or_else(Validators::default, |s| Validators {
        etag: s.etag.clone(),
        last_modified: s.last_modified.clone(),
    });
    let newest_seen = same_url.and_then(|s| s.newest_published);
    let base = FeedState {
        name: f.name.clone(),
        url: f.url.clone(),
        newest_published: newest_seen,
        etag: validators.etag.clone(),
        last_modified: validators.last_modified.clone(),
        primed_at: state.as_ref().and_then(|s| s.primed_at),
        ..FeedState::default()
    };
    let previous = state.as_ref().map_or(0, |s| s.failures);

    let fetched = feed::fetch(opts.http, &f.url, &validators).await;
    let parsed = match &fetched {
        Ok(fetched) if !fetched.not_modified => feed::parse(&fetched.text, &fetched.url).map(Some),
        Ok(_) => Ok(None),
        Err(e) => Err(e.clone()),
    };
    let (fetched, parsed) = match (fetched, parsed) {
        (Ok(fetched), Ok(parsed)) => (fetched, parsed),
        (_, Err(error)) => {
            let failures = previous + 1;
            let next = FeedState {
                checked_at: Some(now),
                failures,
                ok_at: state.as_ref().and_then(|s| s.ok_at),
                ..base
            };
            st.lock()
                .transaction(opts.dry_run, |tx| tx.save_feed(&next))?;
            return Err(PollError::Feed { failures, error });
        }
        (Err(_), Ok(_)) => unreachable!("a failed fetch is passed on"),
    };

    let Some(parsed) = parsed else {
        let next = FeedState {
            checked_at: Some(now),
            ok_at: Some(now),
            failures: 0,
            ..base
        };
        st.lock()
            .transaction(opts.dry_run, |tx| tx.save_feed(&next))?;
        return Ok(Polled {
            unchanged: true,
            redirect: fetched.redirect,
            previous_failures: previous,
            ..Polled::default()
        });
    };

    let db = st.lock();
    let polled = db.transaction(opts.dry_run, |tx| {
        let items = unique(parsed.items.clone());
        let seen = items
            .iter()
            .map(|item| tx.is_seen(&f.name, &item.keys))
            .collect::<Result<Vec<bool>>>()?;
        let first_run = state.as_ref().is_none_or(|s| s.primed_at.is_none());
        let decision = decide(
            &items,
            &seen,
            first_run,
            Options {
                max_age_ms: f.max_age_ms,
                max_posts_per_poll: f.max_posts_per_poll,
                backfill: f.backfill,
            },
            now,
            newest_seen,
        );

        // What should be posted is added to the outbox in the same transaction as it is marked as
        // seen.
        let language = if f.language.is_empty() {
            &parsed.language
        } else {
            &f.language
        };
        let mut queued = Vec::new();
        for item in &decision.post {
            let status = format::render(
                &f.template,
                &Fields {
                    title: item.title.clone(),
                    link: item.link.clone(),
                    summary: item.summary.clone(),
                    author: item.author.clone(),
                    feed: parsed.title.clone(),
                },
                opts.limits,
            );
            let post = Post {
                id: post_id(&f.name, &item.keys[0]),
                feed: f.name.clone(),
                title: item.title.clone(),
                link: item.link.clone(),
                status: status.clone(),
                language: language.clone(),
                ..Post::default()
            };
            if tx.enqueue(&post, now)? {
                queued.push(Queued {
                    title: item.title.clone(),
                    link: item.link.clone(),
                    status,
                });
            }
        }

        // Items are unique by key, so the first key identifies a deferred item.
        let deferred: HashSet<&str> = decision
            .deferred
            .iter()
            .map(|i| i.keys[0].as_str())
            .collect();
        let is_deferred = |item: &Item| deferred.contains(item.keys[0].as_str());
        for item in items.iter().filter(|i| !is_deferred(i)) {
            tx.mark_seen(&f.name, &item.keys, now)?;
        }
        tx.prune(&f.name, now - FORGET_AFTER_MS)?;
        tx.prune_posts(now - KEEP_POSTS_MS)?;

        // Deferred items do not count until they have been taken. A date in the future counts as
        // now, so it does not make the anomaly guard see everything new as old.
        let newest = items
            .iter()
            .filter(|i| !is_deferred(i))
            .filter_map(|i| i.published.map(|p| p.min(now)))
            .chain(newest_seen)
            .max();

        let mut next = FeedState {
            name: f.name.clone(),
            url: f.url.clone(),
            newest_published: newest,
            primed_at: base.primed_at.or(Some(now)),
            checked_at: Some(now),
            ok_at: Some(now),
            failures: 0,
            ..FeedState::default()
        };
        // If items are deferred, the next poll must not get a 304, or they would stay until the
        // feed changes.
        if deferred.is_empty() {
            next.etag = fetched.etag.clone();
            next.last_modified = fetched.last_modified.clone();
        }
        tx.save_feed(&next)?;
        Ok(Polled {
            redirect: fetched.redirect.clone(),
            previous_failures: previous,
            queued,
            language: parsed.language.clone(),
            items: items.len(),
            unrecognized: parsed.skipped,
            decision,
            unchanged: false,
        })
    })?;
    Ok(polled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::http;
    use crate::testutil::{FakeServer, reply};

    const HOUR: i64 = 3_600_000;
    const LIMITS: Limits = Limits {
        max_characters: 500,
        characters_per_url: 23,
    };

    /// Date.UTC in JavaScript, with months from 1.
    fn date(y: i16, m: i8, d: i8, h: i8) -> i64 {
        format!("{y:04}-{m:02}-{d:02}T{h:02}:00:00Z")
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond()
    }

    /// 2026-10-26 12:30 UTC.
    fn now() -> i64 {
        date(2026, 10, 26, 12) + HOUR / 2
    }

    fn item(n: i64, hours_ago: Option<i64>) -> Item {
        Item {
            keys: vec![format!("g:{n}")],
            title: format!("Post {n}"),
            link: String::new(),
            summary: String::new(),
            author: String::new(),
            published: hours_ago.map(|h| now() - h * HOUR),
        }
    }

    fn titles(items: &[Item]) -> Vec<String> {
        items.iter().map(|i| i.title.clone()).collect()
    }

    fn opts(max_age_ms: i64, max_posts_per_poll: usize) -> Options {
        Options {
            max_age_ms,
            max_posts_per_poll,
            backfill: 0,
        }
    }

    #[test]
    fn decide_first_run() {
        let items = [item(3, Some(1)), item(2, Some(2)), item(1, Some(3))];
        let mut o = opts(48 * HOUR, 5);
        let d = decide(&items, &[false; 3], true, o, now(), None);
        assert_eq!(d.reason, Reason::FirstRun);
        assert!(d.post.is_empty());
        assert_eq!(d.skipped.len(), 3);
        o.backfill = 2;
        let d = decide(&items, &[false; 3], true, o, now(), None);
        assert_eq!(titles(&d.post), ["Post 2", "Post 3"]);
        assert_eq!(titles(&d.skipped), ["Post 1"]);
    }

    #[test]
    fn decide_oldest_first_with_cap() {
        let items: Vec<Item> = (-1..=8).rev().map(|n| item(n, Some(9 - n))).collect();
        let seen: Vec<bool> = (0..items.len()).map(|i| i >= 3).collect(); // 8, 7 and 6 are new
        let d = decide(&items, &seen, false, opts(48 * HOUR, 2), now(), None);
        assert_eq!(d.reason, Reason::None);
        assert_eq!(titles(&d.post), ["Post 6", "Post 7"]);
        assert_eq!(titles(&d.deferred), ["Post 8"]);
        assert!(d.skipped.is_empty());
    }

    #[test]
    fn decide_too_old_and_undated() {
        let items = [
            item(4, None),
            item(3, Some(1)),
            item(2, Some(50)),
            item(1, Some(2)),
        ];
        let none = [false; 4];
        let d = decide(&items, &none, false, opts(48 * HOUR, 5), now(), None);
        assert_eq!(titles(&d.skipped), ["Post 2"]);
        assert_eq!(titles(&d.post), ["Post 1", "Post 3", "Post 4"]);
        let off = decide(&items, &none, false, opts(0, 5), now(), None);
        assert!(off.skipped.is_empty(), "MAX_AGE=0 should not skip anything");
    }

    #[test]
    fn decide_anomaly() {
        let items: Vec<Item> = (0..10).map(|i| item(i, Some(i))).collect();
        let seen: Vec<bool> = (0..10).map(|i| i < 4).collect(); // six of ten new
        let d = decide(&items, &seen, false, opts(0, 5), now(), None);
        assert_eq!(d.reason, Reason::Anomaly);
        assert_eq!(d.skipped.len(), 6);
        assert!(d.post.is_empty());
        // A small feed with mostly new items is normal.
        let d = decide(
            &items[..4],
            &[false, false, false, true],
            false,
            opts(0, 5),
            now(),
            None,
        );
        assert_eq!(d.reason, Reason::None, "small feed");
    }

    #[test]
    fn decide_newer_than_seen_is_not_anomaly() {
        let o = opts(48 * HOUR, 5);
        let items: Vec<Item> = (0..10).map(|i| item(i, Some(i))).collect();
        let undated: Vec<Item> = (0..10).map(|i| item(i, None)).collect();
        let none = [false; 10];
        let d = decide(&items, &none, false, o, now(), Some(now() - 10 * HOUR));
        assert_eq!(d.reason, Reason::None);
        assert_eq!(
            titles(&d.post),
            ["Post 9", "Post 8", "Post 7", "Post 6", "Post 5"]
        );
        assert_eq!(d.deferred.len(), 5);
        assert_eq!(
            decide(&items, &none, false, o, now(), Some(now())).reason,
            Reason::Anomaly,
            "not newer: anomaly"
        );
        assert_eq!(
            decide(&undated, &none, false, o, now(), Some(now() - 10 * HOUR)).reason,
            Reason::Anomaly,
            "undated: anomaly"
        );
        assert_eq!(
            decide(&items, &none, false, o, now(), None).reason,
            Reason::Anomaly,
            "unknown date: anomaly"
        );
    }

    // --- poll against a fake server ------------------------------------------------------

    #[derive(Clone)]
    struct TestItem {
        guid: String,
        link: String,
        title: String,
        date: i64,
    }

    fn numbered(from: i64, to: i64, newest: i64) -> Vec<TestItem> {
        (from..=to)
            .rev()
            .map(|n| TestItem {
                guid: format!("https://example.com/?p={n}"),
                link: format!("https://example.com/post-{n}/?utm_source=rss"),
                title: format!("Post {n}"),
                date: newest - (to - n) * HOUR,
            })
            .collect()
    }

    fn rss_xml(items: &[TestItem]) -> String {
        let mut b = String::new();
        for i in items {
            b += &format!("<item><title>{}</title>", i.title);
            if !i.link.is_empty() {
                b += &format!("<link>{}</link>", i.link);
            }
            b += &format!("<guid isPermaLink=\"false\">{}</guid>", i.guid);
            let t = jiff::Timestamp::from_millisecond(i.date).unwrap();
            b += &format!(
                "<pubDate>{}</pubDate></item>\n",
                t.strftime("%a, %d %b %Y %H:%M:%S GMT")
            );
        }
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\"><channel><title>Test feed</title><link>https://example.com/</link><language>sv-SE</language>{b}</channel></rss>"
        )
    }

    struct Setup {
        srv: FakeServer,
        f: Feed,
        st: Store,
        http: reqwest::Client,
    }

    impl Setup {
        async fn new() -> Setup {
            let srv = FakeServer::start(|_| reply(500, &[], "")).await;
            let cfg = Config::load([
                (
                    "MASTODON_URL".to_string(),
                    "https://mastodon.example".to_string(),
                ),
                ("FEED_NEWS_URL".to_string(), format!("{}/feed/", srv.url)),
                ("FEED_NEWS_TOKEN".to_string(), "t".to_string()),
            ])
            .expect("config");
            Setup {
                srv,
                f: cfg.feeds[0].clone(),
                st: Store::open(":memory:").expect("store"),
                http: http::client(),
            }
        }

        fn serve(&self, items: &[TestItem], etag: &'static str) {
            let xml = rss_xml(items);
            self.srv.set(move |_| {
                let headers: &[(&str, &str)] = if etag.is_empty() {
                    &[]
                } else {
                    &[("ETag", etag)]
                };
                reply(200, headers, xml.clone())
            });
        }

        /// The first request's If-None-Match since the handler was last set.
        fn first_if_none_match(&self) -> String {
            self.srv.requests()[0].header("If-None-Match")
        }

        async fn try_poll(&self, f: &Feed, now: i64, dry_run: bool) -> Result<Polled, PollError> {
            poll(
                f,
                &self.st,
                PollOptions {
                    dry_run,
                    limits: LIMITS,
                    now,
                    http: &self.http,
                },
            )
            .await
        }

        async fn poll_at(&self, f: &Feed, now: i64, dry_run: bool) -> Polled {
            match self.try_poll(f, now, dry_run).await {
                Ok(p) => p,
                Err(e) => panic!("poll: {e:?}"),
            }
        }

        fn state(&self) -> Option<FeedState> {
            self.st.lock().get_feed("news").expect("get_feed")
        }

        fn is_seen(&self, key: &str) -> bool {
            self.st
                .lock()
                .is_seen("news", &[key.to_string()])
                .expect("is_seen")
        }
    }

    fn noon() -> i64 {
        date(2026, 10, 26, 12)
    }

    #[tokio::test]
    async fn poll_first_run_then_only_new() {
        let s = Setup::new().await;
        s.serve(&numbered(1, 5, noon()), "\"v1\"");
        let r = s.poll_at(&s.f, now(), false).await;
        assert_eq!(r.decision.reason, Reason::FirstRun);
        assert_eq!(r.items, 5);
        assert_eq!(r.language, "sv");
        s.serve(&numbered(1, 7, noon()), "\"v2\"");
        let r = s.poll_at(&s.f, now() + HOUR, false).await;
        assert_eq!(s.first_if_none_match(), "\"v1\"");
        assert_eq!(titles(&r.decision.post), ["Post 6", "Post 7"]);
        s.serve(&numbered(1, 7, noon()), "");
        let r = s.poll_at(&s.f, now() + 2 * HOUR, false).await;
        assert!(r.decision.post.is_empty());
        assert_eq!(s.state().unwrap().etag, "");
    }

    #[tokio::test]
    async fn poll_whole_page_new_versus_changed_keys() {
        let s = Setup::new().await;
        let now = now();
        s.serve(&numbered(1, 10, noon()), "");
        s.poll_at(&s.f, now, false).await;
        assert_eq!(
            s.state().unwrap().newest_published,
            Some(noon()),
            "latest date"
        );
        s.serve(&numbered(11, 20, now + 10 * HOUR), "");
        let r = s.poll_at(&s.f, now + 11 * HOUR, false).await;
        assert_eq!(r.decision.reason, Reason::None);
        assert_eq!(
            titles(&r.decision.post),
            ["Post 11", "Post 12", "Post 13", "Post 14", "Post 15"]
        );
        assert_eq!(
            titles(&r.decision.deferred),
            ["Post 16", "Post 17", "Post 18", "Post 19", "Post 20"]
        );
        s.serve(&numbered(11, 20, now + 10 * HOUR), "");
        let r = s.poll_at(&s.f, now + 12 * HOUR, false).await;
        assert_eq!(r.decision.reason, Reason::None);
        assert_eq!(
            titles(&r.decision.post),
            ["Post 16", "Post 17", "Post 18", "Post 19", "Post 20"]
        );
        assert_eq!(s.state().unwrap().newest_published, Some(now + 10 * HOUR));
        let mut changed = numbered(11, 20, now + 10 * HOUR);
        for c in &mut changed {
            c.guid += "0";
            c.link += "&amp;new=1";
        }
        s.serve(&changed, "");
        let r = s.poll_at(&s.f, now + 13 * HOUR, false).await;
        assert_eq!(r.decision.reason, Reason::Anomaly);
        assert!(r.queued.is_empty());
    }

    #[tokio::test]
    async fn poll_deferred_does_not_move_date() {
        let s = Setup::new().await;
        let mut f = s.f.clone();
        f.max_posts_per_poll = 1;
        let now = now();
        s.serve(&numbered(1, 10, noon()), "");
        s.poll_at(&f, now, false).await;
        for (round, want) in ["Post 11", "Post 12", "Post 13"].into_iter().enumerate() {
            s.serve(&numbered(11, 20, now + 10 * HOUR), "");
            let r = s.poll_at(&f, now + (11 + round as i64) * HOUR, false).await;
            assert_eq!(r.decision.reason, Reason::None, "poll {round}");
            assert_eq!(titles(&r.decision.post), [want], "poll {round}");
        }
    }

    #[tokio::test]
    async fn poll_date_belongs_to_url_and_future_counts_as_now() {
        let s = Setup::new().await;
        let now = now();
        let mut items = numbered(10, 10, now + 24 * HOUR);
        items.extend(numbered(1, 9, noon()));
        s.serve(&items, "");
        s.poll_at(&s.f, now, false).await;
        assert_eq!(
            s.state().unwrap().newest_published,
            Some(now),
            "a date in the future counts as now"
        );
        let mut moved = s.f.clone();
        moved.url = format!("{}/new-feed/", s.srv.url);
        s.serve(&numbered(11, 20, now + 10 * HOUR), "");
        let r = s.poll_at(&moved, now + 11 * HOUR, false).await;
        assert_eq!(r.decision.reason, Reason::Anomaly);
        assert_eq!(s.state().unwrap().newest_published, Some(now + 10 * HOUR));
    }

    #[tokio::test]
    async fn poll_304_keeps_state() {
        let s = Setup::new().await;
        let now = now();
        s.serve(&numbered(1, 3, noon()), "\"v1\"");
        s.poll_at(&s.f, now, false).await;
        s.srv.set(|_| reply(304, &[], ""));
        let r = s.poll_at(&s.f, now + HOUR, false).await;
        let state = s.state().unwrap();
        assert!(r.unchanged);
        assert_eq!(state.etag, "\"v1\"");
        assert_eq!(state.checked_at, Some(now + HOUR));
        assert_eq!(state.primed_at, Some(now));
    }

    #[tokio::test]
    async fn poll_dry_run_saves_nothing() {
        let s = Setup::new().await;
        s.serve(&numbered(1, 3, noon()), "\"v1\"");
        let r = s.poll_at(&s.f, now(), true).await;
        assert_eq!(r.decision.reason, Reason::FirstRun);
        assert!(s.state().is_none(), "dry run saved");
        assert!(!s.is_seen("g:https://example.com/?p=1"), "key saved");
    }

    #[tokio::test]
    async fn poll_imported_links_count_as_seen() {
        let s = Setup::new().await;
        let now = now();
        s.st.lock()
            .transaction(false, |tx| {
                tx.import_keys(
                    "news",
                    &s.f.url,
                    &["l:example.com/post-1".into(), "l:example.com/post-2".into()],
                    now - 24 * HOUR,
                )
            })
            .expect("import");
        let ti = |n: i64, link: &str, hours: i64| TestItem {
            guid: format!("https://example.com/?p={n}"),
            link: link.into(),
            title: format!("Post {n}"),
            date: now - hours * HOUR,
        };
        s.serve(
            &[
                ti(3, "https://example.com/post-3/?utm_source=x", 1),
                ti(2, "https://www.example.com/post-2/?utm_campaign=y", 2),
                ti(1, "https://example.com/post-1", 3),
            ],
            "",
        );
        let r = s.poll_at(&s.f, now, false).await;
        assert_eq!(r.decision.reason, Reason::None);
        assert_eq!(titles(&r.decision.post), ["Post 3"]);
        // The GUID key is now saved too, so a changed link later does not cause a duplicate.
        assert!(s.is_seen("g:https://example.com/?p=2"), "GUID not saved");
    }

    #[tokio::test]
    async fn poll_deferred_next_round_without_etag() {
        let s = Setup::new().await;
        let mut f = s.f.clone();
        f.max_posts_per_poll = 1;
        let now = now();
        s.serve(&numbered(1, 10, noon()), "\"v1\"");
        s.poll_at(&f, now, false).await;
        s.serve(&numbered(1, 13, noon() + 3 * HOUR), "\"v2\"");
        let r = s.poll_at(&f, now, false).await;
        assert_eq!(titles(&r.decision.post), ["Post 11"]);
        assert_eq!(titles(&r.decision.deferred), ["Post 12", "Post 13"]);
        assert_eq!(s.state().unwrap().etag, "");
        s.serve(&numbered(1, 13, noon() + 3 * HOUR), "\"v2\"");
        let r = s.poll_at(&f, now + HOUR, false).await;
        assert_eq!(s.first_if_none_match(), "");
        assert_eq!(titles(&r.decision.post), ["Post 12"]);
    }

    #[tokio::test]
    async fn poll_failures_counted_and_reset() {
        let s = Setup::new().await;
        let now = now();
        s.serve(&numbered(1, 2, noon()), "");
        s.poll_at(&s.f, now, false).await;
        s.srv.set(|_| reply(502, &[], "error"));
        for want in [1, 2] {
            match s.try_poll(&s.f, now, false).await {
                Err(PollError::Feed { failures, error }) => {
                    assert_eq!(failures, want);
                    assert_eq!(error.msg, "HTTP 502 Bad Gateway");
                }
                other => panic!("got {other:?}"),
            }
        }
        assert_eq!(s.state().unwrap().failures, 2, "failures in a row");
        s.serve(&numbered(1, 2, noon()), "");
        let r = s.poll_at(&s.f, now, false).await;
        assert_eq!(s.state().unwrap().failures, 0);
        assert_eq!(r.previous_failures, 2, "not reset");
    }

    #[tokio::test]
    async fn poll_error_on_new_feed_does_not_prime() {
        let s = Setup::new().await;
        s.srv.set(|_| reply(200, &[], "<html>no</html>"));
        assert!(
            s.try_poll(&s.f, now(), false).await.is_err(),
            "expected an error"
        );
        assert_eq!(s.state().unwrap().primed_at, None, "got primed");
        s.serve(&numbered(1, 3, noon()), "");
        let r = s.poll_at(&s.f, now(), false).await;
        assert_eq!(r.decision.reason, Reason::FirstRun, "should be a new feed");
    }

    #[tokio::test]
    async fn poll_new_url_no_old_etag() {
        let s = Setup::new().await;
        s.serve(&numbered(1, 2, noon()), "\"v1\"");
        s.poll_at(&s.f, now(), false).await;
        s.serve(&numbered(1, 2, noon()), "");
        let mut moved = s.f.clone();
        moved.url = format!("{}/new-feed/", s.srv.url);
        s.poll_at(&moved, now(), false).await;
        assert_eq!(s.first_if_none_match(), "", "sent old ETag");
    }

    #[tokio::test]
    async fn poll_keys_forgotten_after_30_days() {
        let s = Setup::new().await;
        let now = now();
        s.serve(&numbered(1, 3, noon()), "");
        s.poll_at(&s.f, now, false).await;
        s.serve(&numbered(3, 3, noon()), "");
        s.poll_at(&s.f, now + FORGET_AFTER_MS - HOUR, false).await;
        assert!(
            s.is_seen("g:https://example.com/?p=1"),
            "forgotten too early"
        );
        s.poll_at(&s.f, now + FORGET_AFTER_MS + HOUR, false).await;
        assert!(!s.is_seen("g:https://example.com/?p=1"), "not forgotten");
        assert!(
            s.is_seen("g:https://example.com/?p=3"),
            "what is still there was forgotten"
        );
    }

    #[tokio::test]
    async fn poll_same_post_twice() {
        let s = Setup::new().await;
        s.serve(&numbered(1, 1, noon()), "");
        s.poll_at(&s.f, now(), false).await;
        let twice = numbered(2, 2, noon());
        let mut items = twice.clone();
        items.extend(twice);
        items.extend(numbered(1, 1, noon()));
        s.serve(&items, "");
        let r = s.poll_at(&s.f, now(), false).await;
        assert_eq!(titles(&r.decision.post), ["Post 2"]);
    }

    #[tokio::test]
    async fn poll_queues_finished_text() {
        let s = Setup::new().await;
        let now = now();
        s.serve(&numbered(1, 2, noon()), "");
        s.poll_at(&s.f, now, false).await;
        s.serve(&numbered(1, 3, noon()), "");
        let dry = s.poll_at(&s.f, now, true).await;
        assert_eq!(dry.queued.len(), 1);
        assert_eq!(
            dry.queued[0].status,
            "Post 3\n\nhttps://example.com/post-3/?utm_source=rss"
        );
        assert!(
            s.st.lock().due_posts("news", now).unwrap().is_empty(),
            "dry run added to the outbox"
        );
        s.serve(&numbered(1, 3, noon()), "");
        let live = s.poll_at(&s.f, now, false).await;
        let due = s.st.lock().due_posts("news", now).unwrap();
        assert_eq!(live.queued.len(), 1);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, post_id("news", "g:https://example.com/?p=3"));
        assert_eq!(due[0].language, "sv");
        assert_eq!(
            due[0].status,
            "Post 3\n\nhttps://example.com/post-3/?utm_source=rss"
        );
    }
}

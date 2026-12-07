//! The database: SQLite, one file in DATA_DIR.
//!
//! `feed` holds one state per feed (ETag, last fetch, consecutive failures, newest publication
//! date). `seen` holds every key (GUID or normalized link) seen in a feed, with when it was last
//! still present in the feed, so old keys can be pruned without forgetting anything that is still
//! in the feed.
//!
//! `post` is the outbox: a post is saved as "pending" in the same transaction that marks the item
//! as seen, and becomes "posted" or "failed" once Mastodon has answered. The id is sent as the
//! Idempotency-Key. `instance` remembers each instance's version, so an upgrade is noticed.
//! `notice` keeps track of notifications that should only be sent once.
//!
//! The schema is versioned with PRAGMA user_version and is the same as in earlier versions, so an
//! existing database opens as is. Everything belonging to one run is written in one transaction;
//! in dry-run mode it is rolled back.

use std::sync::{Mutex, MutexGuard};

use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::error::{Error, Result};

const MIGRATIONS: [&str; 3] = [
    "create table feed (
     name text primary key,
     url text not null,
     etag text,
     last_modified text,
     primed_at integer,
     checked_at integer,
     ok_at integer,
     failures integer not null default 0
   ) strict;
   create table seen (
     feed text not null,
     key text not null,
     first_seen integer not null,
     last_seen integer not null,
     primary key (feed, key)
   ) strict, without rowid;",
    "create table post (
     id text primary key,
     feed text not null,
     title text not null,
     link text,
     status text not null,
     language text,
     state text not null default 'pending',
     attempts integer not null default 0,
     next_attempt_at integer not null,
     created_at integer not null,
     posted_at integer,
     status_url text,
     error text
   ) strict;
   create index post_due on post (feed, state, next_attempt_at);
   create table instance (
     url text primary key,
     version text not null,
     api_version integer not null,
     checked_at integer not null
   ) strict;
   create table notice (
     key text primary key,
     sent_at integer not null
   ) strict;",
    "alter table feed add column newest_published integer;",
];

/// A post in the outbox.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Post {
    pub id: String,
    pub feed: String,
    pub title: String,
    /// Empty = none.
    pub link: String,
    pub status: String,
    /// Empty = none.
    pub language: String,
    /// pending, posted or failed.
    pub state: String,
    pub attempts: i64,
    pub next_attempt_at: i64,
    pub created_at: i64,
    pub posted_at: Option<i64>,
    pub status_url: String,
    pub error: String,
}

/// A feed's state.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FeedState {
    pub name: String,
    pub url: String,
    pub etag: String,
    pub last_modified: String,
    /// When the feed was first read or imported. None = new feed.
    pub primed_at: Option<i64>,
    pub checked_at: Option<i64>,
    pub ok_at: Option<i64>,
    /// The number of consecutive failed fetches.
    pub failures: i64,
    /// The newest publication date among the feed's items so far (ms, never later than the
    /// fetch).
    pub newest_published: Option<i64>,
}

/// A feed in the database that isn't in the configuration.
#[derive(Clone, Debug, PartialEq)]
pub struct Orphan {
    pub name: String,
    pub last_used: i64,
}

/// What was last read about an instance.
#[derive(Clone, Debug, PartialEq)]
pub struct Instance {
    pub version: String,
    pub api_version: i64,
}

/// The database. Calls run one at a time: `lock` gives the connection, and a transaction holds it
/// until it is done.
pub struct Store {
    conn: Mutex<Connection>,
}

/// The locked connection, with the queries.
pub struct Db<'a>(MutexGuard<'a, Connection>);

fn none_if_empty(v: &str) -> Option<&str> {
    (!v.is_empty()).then_some(v)
}

impl Store {
    /// Opens (and creates or upgrades) the database.
    pub fn open(path: &str) -> Result<Store> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "pragma journal_mode = wal; pragma synchronous = normal; pragma busy_timeout = 5000;",
        )?;
        let store = Store {
            conn: Mutex::new(conn),
        };
        store.lock().migrate()?;
        Ok(store)
    }

    /// The connection, once the calls before have finished.
    pub fn lock(&self) -> Db<'_> {
        Db(self.conn.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

impl Db<'_> {
    fn migrate(&self) -> Result<()> {
        let version: i64 = self.0.query_row("pragma user_version", [], |r| r.get(0))?;
        let version = usize::try_from(version).unwrap_or(0);
        if version > MIGRATIONS.len() {
            return Err(Error::plain(format!(
                "The database has schema version {version}, but this version of masto-rss only knows up to {}",
                MIGRATIONS.len()
            )));
        }
        for (v, sql) in MIGRATIONS.iter().enumerate().skip(version) {
            self.transaction(false, |db| {
                db.0.execute_batch(sql)?;
                db.0.execute_batch(&format!("pragma user_version = {}", v + 1))?;
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Runs `f` in a transaction. With `rollback`, nothing is saved (dry run).
    pub fn transaction<T>(&self, rollback: bool, f: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        self.0.execute_batch("begin immediate")?;
        let result = f(self);
        match result {
            Ok(v) if !rollback => {
                self.0.execute_batch("commit")?;
                Ok(v)
            }
            Ok(v) => {
                self.0.execute_batch("rollback")?;
                Ok(v)
            }
            Err(e) => {
                let _ = self.0.execute_batch("rollback");
                Err(e)
            }
        }
    }

    #[cfg(test)]
    /// The schema version.
    pub fn user_version(&self) -> Result<i64> {
        Ok(self.0.query_row("pragma user_version", [], |r| r.get(0))?)
    }

    #[cfg(test)]
    /// The database's journal mode (wal).
    pub fn journal_mode(&self) -> Result<String> {
        Ok(self.0.query_row("pragma journal_mode", [], |r| r.get(0))?)
    }

    /// The feed's state, or None if the feed is unknown.
    pub fn get_feed(&self, name: &str) -> Result<Option<FeedState>> {
        Ok(self
            .0
            .query_row(
                "select name, url, etag, last_modified, primed_at, checked_at, ok_at, failures, newest_published from feed where name = ?",
                [name],
                |r| {
                    Ok(FeedState {
                        name: r.get(0)?,
                        url: r.get(1)?,
                        etag: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                        last_modified: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                        primed_at: r.get(4)?,
                        checked_at: r.get(5)?,
                        ok_at: r.get(6)?,
                        failures: r.get(7)?,
                        newest_published: r.get(8)?,
                    })
                },
            )
            .optional()?)
    }

    /// Saves the feed's state.
    pub fn save_feed(&self, st: &FeedState) -> Result<()> {
        self.0.execute(
            "insert into feed (name, url, etag, last_modified, primed_at, checked_at, ok_at, failures, newest_published)
       values (?, ?, ?, ?, ?, ?, ?, ?, ?)
       on conflict (name) do update set url = excluded.url, etag = excluded.etag,
         last_modified = excluded.last_modified, primed_at = excluded.primed_at,
         checked_at = excluded.checked_at, ok_at = excluded.ok_at, failures = excluded.failures,
         newest_published = excluded.newest_published",
            params![
                st.name,
                st.url,
                none_if_empty(&st.etag),
                none_if_empty(&st.last_modified),
                st.primed_at,
                st.checked_at,
                st.ok_at,
                st.failures,
                st.newest_published
            ],
        )?;
        Ok(())
    }

    /// Whether any of the keys has been seen in the feed.
    pub fn is_seen(&self, feed: &str, keys: &[String]) -> Result<bool> {
        let mut stmt = self
            .0
            .prepare_cached("select 1 from seen where feed = ? and key = ?")?;
        for key in keys {
            if stmt.exists(params![feed, key])? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Saves the keys as seen now. Keys that already exist only have "last seen" moved forward.
    pub fn mark_seen(&self, feed: &str, keys: &[String], now: i64) -> Result<()> {
        let mut stmt = self.0.prepare_cached(
            "insert into seen (feed, key, first_seen, last_seen) values (?, ?, ?, ?)
       on conflict (feed, key) do update set last_seen = excluded.last_seen",
        )?;
        for key in keys {
            stmt.execute(params![feed, key, now, now])?;
        }
        Ok(())
    }

    /// Removes keys that have not been in the feed since `before`. Returns the count.
    pub fn prune(&self, feed: &str, before: i64) -> Result<usize> {
        Ok(self.0.execute(
            "delete from seen where feed = ? and last_seen < ?",
            params![feed, before],
        )?)
    }

    /// Imports keys (for example links from the old bot's state file) and marks the feed as
    /// primed, so the first fetch isn't treated as a new feed. Returns the number of keys that
    /// didn't already exist.
    pub fn import_keys(&self, feed: &str, url: &str, keys: &[String], now: i64) -> Result<usize> {
        let next = match self.get_feed(feed)? {
            Some(mut state) => {
                state.primed_at = state.primed_at.or(Some(now));
                state
            }
            None => FeedState {
                name: feed.to_string(),
                url: url.to_string(),
                primed_at: Some(now),
                ..FeedState::default()
            },
        };
        self.save_feed(&next)?;
        let mut stmt = self.0.prepare_cached(
            "insert into seen (feed, key, first_seen, last_seen) values (?, ?, ?, ?) on conflict do nothing",
        )?;
        let mut added = 0;
        for key in keys {
            added += stmt.execute(params![feed, key, now, now])?;
        }
        Ok(added)
    }

    /// Feeds in the database that aren't in the configuration, with when they were last fetched.
    pub fn orphans(&self, configured: &[String]) -> Result<Vec<Orphan>> {
        let names = serde_json::to_string(configured).unwrap_or_else(|_| "[]".into());
        let mut stmt = self.0.prepare(
            "select name, coalesce(checked_at, primed_at, 0) as last_used from feed
         where name not in (select value from json_each(?)) order by name",
        )?;
        let rows = stmt.query_map([names], |r| {
            Ok(Orphan {
                name: r.get(0)?,
                last_used: r.get(1)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Forgets a feed entirely: its state and all its keys.
    pub fn forget(&self, feed: &str) -> Result<()> {
        self.0.execute("delete from seen where feed = ?", [feed])?;
        self.0.execute("delete from feed where name = ?", [feed])?;
        Ok(())
    }

    /// Adds a post to the outbox. An id that already exists is left untouched. Returns whether
    /// the post was added.
    pub fn enqueue(&self, p: &Post, now: i64) -> Result<bool> {
        let n = self.0.execute(
            "insert into post (id, feed, title, link, status, language, next_attempt_at, created_at)
         values (?, ?, ?, ?, ?, ?, ?, ?) on conflict do nothing",
            params![
                p.id,
                p.feed,
                p.title,
                none_if_empty(&p.link),
                p.status,
                none_if_empty(&p.language),
                now,
                now
            ],
        )?;
        Ok(n > 0)
    }

    /// The feed's pending posts that may be sent now, oldest first.
    pub fn due_posts(&self, feed: &str, now: i64) -> Result<Vec<Post>> {
        let mut stmt = self.0.prepare(&format!(
            "select {POST_COLUMNS} from post where feed = ? and state = 'pending' and next_attempt_at <= ? order by created_at, rowid"
        ))?;
        let rows = stmt.query_map(params![feed, now], scan_post)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    #[cfg(test)]
    /// A post, or None.
    pub fn get_post(&self, id: &str) -> Result<Option<Post>> {
        Ok(self
            .0
            .query_row(
                &format!("select {POST_COLUMNS} from post where id = ?"),
                [id],
                scan_post,
            )
            .optional()?)
    }

    /// Marks a post as posted.
    pub fn mark_posted(&self, id: &str, status_url: &str, now: i64) -> Result<()> {
        self.0.execute(
            "update post set state = 'posted', posted_at = ?, status_url = ?, error = null, attempts = attempts + 1 where id = ?",
            params![now, status_url, id],
        )?;
        Ok(())
    }

    /// Makes a post wait until `next_attempt_at`.
    pub fn mark_retry(&self, id: &str, next_attempt_at: i64, error: &str) -> Result<()> {
        self.0.execute(
            "update post set attempts = attempts + 1, next_attempt_at = ?, error = ? where id = ?",
            params![next_attempt_at, error, id],
        )?;
        Ok(())
    }

    /// Marks a post as permanently failed.
    pub fn mark_failed(&self, id: &str, error: &str) -> Result<()> {
        self.0.execute(
            "update post set state = 'failed', attempts = attempts + 1, error = ? where id = ?",
            params![error, id],
        )?;
        Ok(())
    }

    /// The time of the feed's latest successful post (ms), or None.
    pub fn last_posted(&self, feed: &str) -> Result<Option<i64>> {
        Ok(self.0.query_row(
            "select max(posted_at) as at from post where feed = ? and state = 'posted'",
            [feed],
            |r| r.get(0),
        )?)
    }

    /// The number of successful posts since `since` (ms), across all feeds.
    pub fn posted_since(&self, since: i64) -> Result<i64> {
        Ok(self.0.query_row(
            "select count(*) as n from post where state = 'posted' and posted_at >= ?",
            [since],
            |r| r.get(0),
        )?)
    }

    /// Removes posted and failed posts older than `before`.
    pub fn prune_posts(&self, before: i64) -> Result<usize> {
        Ok(self.0.execute(
            "delete from post where state != 'pending' and created_at < ?",
            [before],
        )?)
    }

    /// What is saved about the instance, or None.
    pub fn get_instance(&self, url: &str) -> Result<Option<Instance>> {
        Ok(self
            .0
            .query_row(
                "select version, api_version from instance where url = ?",
                [url],
                |r| {
                    Ok(Instance {
                        version: r.get(0)?,
                        api_version: r.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    /// Saves the instance's version.
    pub fn save_instance(
        &self,
        url: &str,
        version: &str,
        api_version: i64,
        now: i64,
    ) -> Result<()> {
        self.0.execute(
            "insert into instance (url, version, api_version, checked_at) values (?, ?, ?, ?)
         on conflict (url) do update set version = excluded.version, api_version = excluded.api_version, checked_at = excluded.checked_at",
            params![url, version, api_version, now],
        )?;
        Ok(())
    }

    /// True the first time for a key; records that the notification was sent.
    pub fn first_notice(&self, key: &str, now: i64) -> Result<bool> {
        Ok(self.0.execute(
            "insert into notice (key, sent_at) values (?, ?) on conflict do nothing",
            params![key, now],
        )? > 0)
    }

    /// Runs a query and returns the rows as text (tests).
    #[cfg(test)]
    pub fn raw(&self) -> &Connection {
        &self.0
    }
}

const POST_COLUMNS: &str = "id, feed, title, link, status, language, state, attempts, next_attempt_at, created_at, posted_at, status_url, error";

fn scan_post(r: &Row<'_>) -> rusqlite::Result<Post> {
    Ok(Post {
        id: r.get(0)?,
        feed: r.get(1)?,
        title: r.get(2)?,
        link: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
        status: r.get(4)?,
        language: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
        state: r.get(6)?,
        attempts: r.get(7)?,
        next_attempt_at: r.get(8)?,
        created_at: r.get(9)?,
        posted_at: r.get(10)?,
        status_url: r.get::<_, Option<String>>(11)?.unwrap_or_default(),
        error: r.get::<_, Option<String>>(12)?.unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    fn memory() -> Store {
        Store::open(":memory:").expect("open")
    }

    fn seen(s: &Store, feed: &str, keys: &[&str]) -> bool {
        let keys: Vec<String> = keys.iter().map(|k| k.to_string()).collect();
        s.lock().is_seen(feed, &keys).expect("is_seen")
    }

    fn keys(k: &[&str]) -> Vec<String> {
        k.iter().map(|k| k.to_string()).collect()
    }

    fn raw(path: &str, script: &str) {
        Connection::open(path)
            .expect("open")
            .execute_batch(script)
            .expect("script");
    }

    #[test]
    fn created_versioned_and_kept() {
        let dir = TempDir::new();
        let path = dir.file("a.db");
        {
            let s = Store::open(&path).expect("open");
            s.lock()
                .transaction(false, |tx| tx.mark_seen("news", &keys(&["g:1"]), 1000))
                .expect("transaction");
        }
        let s = Store::open(&path).expect("open");
        assert!(seen(&s, "news", &["g:1"]), "the key disappeared");
        assert_eq!(s.lock().user_version().unwrap(), 3, "schema version");
        assert_eq!(s.lock().journal_mode().unwrap(), "wal", "journal mode");
    }

    #[test]
    fn newer_database_refused() {
        let dir = TempDir::new();
        let path = dir.file("b.db");
        raw(&path, "pragma user_version = 99");
        let err = Store::open(&path).err().expect("should fail");
        assert!(err.to_string().contains("schema version 99"), "got {err}");
    }

    #[test]
    fn transactions_roll_back() {
        let s = memory();
        let db = s.lock();
        db.transaction(true, |tx| tx.mark_seen("news", &keys(&["g:1"]), 1000))
            .unwrap();
        assert!(
            !db.is_seen("news", &keys(&["g:1"])).unwrap(),
            "the dry run saved"
        );
        let r: Result<()> = db.transaction(false, |tx| {
            tx.mark_seen("news", &keys(&["g:2"]), 1000)?;
            Err(Error::plain("aborted".to_string()))
        });
        assert!(r.is_err(), "the error was lost");
        assert!(
            !db.is_seen("news", &keys(&["g:2"])).unwrap(),
            "the error did not roll back"
        );
    }

    #[test]
    fn mark_seen_and_prune() {
        let s = memory();
        let db = s.lock();
        db.mark_seen("news", &keys(&["g:1", "l:a"]), 1000).unwrap();
        db.mark_seen("news", &keys(&["g:2"]), 1000).unwrap();
        db.mark_seen("news", &keys(&["g:1"]), 5000).unwrap();
        db.mark_seen("other", &keys(&["g:9"]), 1000).unwrap();
        assert_eq!(db.prune("news", 2000).unwrap(), 2, "prune");
        drop(db);
        assert!(seen(&s, "news", &["g:1"]));
        assert!(!seen(&s, "news", &["l:a", "g:2"]));
        assert!(seen(&s, "other", &["g:9"]));
    }

    #[test]
    fn import_keys() {
        let s = memory();
        let db = s.lock();
        let url = "https://example.com/feed";
        assert_eq!(
            db.import_keys("news", url, &keys(&["l:a", "l:b"]), 1000)
                .unwrap(),
            2
        );
        assert_eq!(
            db.import_keys("news", url, &keys(&["l:b", "l:c"]), 2000)
                .unwrap(),
            1
        );
        let st = db.get_feed("news").unwrap().expect("feed");
        assert_eq!(st.primed_at, Some(1000));
        assert_eq!(st.url, url);
    }

    #[test]
    fn orphans_and_forget() {
        let s = memory();
        let db = s.lock();
        db.save_feed(&FeedState {
            name: "news".into(),
            url: "https://example.com/a".into(),
            checked_at: Some(5000),
            ..FeedState::default()
        })
        .unwrap();
        db.save_feed(&FeedState {
            name: "old".into(),
            url: "https://example.com/b".into(),
            primed_at: Some(1000),
            ..FeedState::default()
        })
        .unwrap();
        db.mark_seen("old", &keys(&["g:1"]), 1000).unwrap();
        let configured = keys(&["news"]);
        assert_eq!(
            db.orphans(&configured).unwrap(),
            vec![Orphan {
                name: "old".into(),
                last_used: 1000
            }]
        );
        db.forget("old").unwrap();
        assert!(db.orphans(&configured).unwrap().is_empty());
        assert!(
            !db.is_seen("old", &keys(&["g:1"])).unwrap(),
            "the keys are still there"
        );
    }

    #[test]
    fn upgrade_from_version_1() {
        let dir = TempDir::new();
        let path = dir.file("v1.db");
        raw(
            &path,
            "create table feed (name text primary key, url text not null, etag text, last_modified text, primed_at integer,
               checked_at integer, ok_at integer, failures integer not null default 0) strict;
             create table seen (feed text not null, key text not null, first_seen integer not null, last_seen integer not null,
               primary key (feed, key)) strict, without rowid;
             insert into seen values ('news', 'g:1', 1, 1);
             insert into feed (name, url, primed_at, failures) values ('news', 'https://example.com/feed/', 1, 0);
             pragma user_version = 1;",
        );
        let s = Store::open(&path).expect("open");
        let db = s.lock();
        assert_eq!(db.user_version().unwrap(), 3);
        let st = db.get_feed("news").unwrap().expect("feed");
        assert!(db.is_seen("news", &keys(&["g:1"])).unwrap());
        assert_eq!(st.primed_at, Some(1));
        assert_eq!(st.newest_published, None);
        db.save_feed(&FeedState {
            name: "news".into(),
            url: "https://example.com/feed/".into(),
            primed_at: Some(1),
            newest_published: Some(5000),
            ..FeedState::default()
        })
        .unwrap();
        let st = db.get_feed("news").unwrap().expect("feed");
        assert_eq!(st.newest_published, Some(5000));
    }

    #[test]
    fn outbox() {
        let s = memory();
        let db = s.lock();
        let post = |id: &str| Post {
            id: id.into(),
            feed: "news".into(),
            title: id.into(),
            link: format!("https://example.com/{id}"),
            status: id.into(),
            language: "sv".into(),
            ..Post::default()
        };
        let ids = |posts: Vec<Post>| posts.into_iter().map(|p| p.id).collect::<Vec<_>>();
        assert!(db.enqueue(&post("b"), 2000).unwrap(), "b");
        assert!(db.enqueue(&post("a"), 1000).unwrap(), "a");
        assert!(!db.enqueue(&post("a"), 3000).unwrap(), "a twice");
        assert_eq!(ids(db.due_posts("news", 5000).unwrap()), ["a", "b"]);
        assert_eq!(ids(db.due_posts("news", 1500).unwrap()), ["a"]);
        db.mark_retry("a", 9000, "timeout").unwrap();
        db.mark_posted("b", "https://mastodon.example/@news/1", 6000)
            .unwrap();
        assert!(db.due_posts("news", 5000).unwrap().is_empty());
        assert_eq!(db.get_post("a").unwrap().expect("a").attempts, 1);
        assert_eq!(db.last_posted("news").unwrap(), Some(6000));
        assert_eq!(db.posted_since(5000).unwrap(), 1);
        assert_eq!(db.prune_posts(2500).unwrap(), 1);
        assert!(db.get_post("b").unwrap().is_none(), "b is still there");
        assert_eq!(db.get_post("a").unwrap().expect("a").state, "pending");
    }

    #[test]
    fn instances_and_notices() {
        let s = memory();
        let db = s.lock();
        let url = "https://mastodon.example";
        assert!(db.get_instance(url).unwrap().is_none(), "should be missing");
        db.save_instance(url, "4.7.3", 11, 1000).unwrap();
        db.save_instance(url, "4.8.0", 12, 2000).unwrap();
        assert_eq!(
            db.get_instance(url).unwrap(),
            Some(Instance {
                version: "4.8.0".into(),
                api_version: 12
            })
        );
        assert!(
            db.first_notice("deprecation GET /x", 1000).unwrap(),
            "first"
        );
        assert!(
            !db.first_notice("deprecation GET /x", 2000).unwrap(),
            "second"
        );
    }
}

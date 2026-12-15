//! The program: it reads the configuration, opens the database, checks instances and tokens, and
//! runs each feed on its own timer: fetch, add what is new to the outbox, post.
//!
//! ```text
//! masto-rss                                   runs until SIGTERM (ONCE=1: one round and exit)
//! masto-rss import <name> <file>              imports the old bot's processed_entries.txt
//! masto-rss post [--language en] <name,…|all> <text>
//!                                             posts a free text to the feeds' accounts
//! ```
//!
//! Feeds run one at a time, which keeps peak memory low. After a failed round the wait grows (the
//! interval times 2, 4, 8 … up to 6 h, or longer if the server asked for it).

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{AbortHandle, JoinHandle};

use crate::config::{Config, Feed};
use crate::deliver::{self, Account as DeliverAccount};
use crate::error::{Detail, Error, MastodonKind};
use crate::format::Limits;
use crate::log::{Logger, Out};
use crate::notify::{self, Message, Notifier};
use crate::poll::{self, PollError, PollOptions, Polled, Reason};
use crate::status::{self, Snapshot};
use crate::store::Store;
use crate::{clock, feed, http, js, mastodon, weburl};

/// Written every minute. The health check (masto-rss healthcheck) reads its time.
pub const HEARTBEAT_FILE: &str = "/tmp/masto-rss.alive";

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);
const MAX_BACKOFF_MS: f64 = 6.0 * 3_600_000.0;
const ACCOUNT_REFRESH: Duration = Duration::from_secs(3600);
const INSTANCE_REFRESH: Duration = Duration::from_secs(24 * 3600);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
const USAGE_COMMANDS: &str = "masto-rss [import <name> <file> | post <name,…|all> <text>]";

const DEFAULT_LIMITS: Limits = Limits {
    max_characters: 500,
    characters_per_url: 23,
};

type StartDelay = Box<dyn Fn(usize) -> Duration + Send + Sync>;

/// What the tests can replace. The default is the normal setup.
pub struct Options {
    pub heartbeat_file: String,
    /// The wait before a feed's first round; normally i·3 s plus up to 2 s.
    pub start_delay: StartDelay,
    /// The pause between two posts to the same account.
    pub spacing: Duration,
    /// Replaces SIGTERM and SIGINT: the name of the signal.
    pub signals: Option<mpsc::Receiver<&'static str>>,
    /// Gets the status page's address once it is listening.
    pub listening: Option<oneshot::Sender<SocketAddr>>,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            heartbeat_file: HEARTBEAT_FILE.to_string(),
            // Spread the first fetches over a few seconds, so they don't all start at once.
            start_delay: Box::new(|i| {
                Duration::from_millis((i as f64 * 3000.0 + clock::random() * 2000.0) as u64)
            }),
            spacing: deliver::SPACING,
            signals: None,
            listening: None,
        }
    }
}

/// An instance and a token. Several feeds can share an account.
struct Account {
    instance: String,
    token: String,
    feeds: Vec<Feed>,
}

/// What changes about an account while running.
#[derive(Default, Clone)]
struct AccountState {
    info: Option<mastodon::Account>,
    /// Why the account cannot post, if it cannot.
    blocked: String,
}

#[derive(Clone, Copy)]
struct Instance {
    limits: Limits,
    api_version: i64,
}

#[derive(Default)]
struct Shared {
    accounts: Vec<AccountState>,
    instances: HashMap<String, Instance>,
    instance_order: Vec<String>,
    redirects_logged: HashSet<String>,
}

struct App {
    cfg: Config,
    store: Store,
    log: Logger,
    notify: Notifier,
    client: mastodon::Client,
    http: reqwest::Client,
    spacing: Duration,
    accounts: Vec<Account>,
    account_by_key: HashMap<String, usize>,
    shared: Mutex<Shared>,
}

fn account_key(f: &Feed) -> String {
    format!("{}\n{}", f.mastodon_url, f.token)
}

fn host(u: &str) -> String {
    weburl::parse(u).map_or_else(|_| u.to_string(), |p| weburl::host_port(&p).to_string())
}

fn one_line(text: &str) -> String {
    text.replace('\n', " ⏎ ")
}

fn duration(ms: i64) -> String {
    if ms % 3_600_000 == 0 {
        format!("{} h", ms / 3_600_000)
    } else if ms % 60_000 == 0 {
        format!("{} min", ms / 60_000)
    } else {
        format!("{} s", (ms as f64 / 1000.0).round() as i64)
    }
}

/// n with the singular or plural noun: "1 item", "3 items".
fn count(n: impl Into<i64>, singular: &str, plural: &str) -> String {
    match n.into() {
        1 => format!("1 {singular}"),
        n => format!("{n} {plural}"),
    }
}

fn write_line(out: &Out, text: &str) {
    use std::io::Write;
    let line = format!("{text}\n");
    match out {
        Out::Stdout => {
            let _ = std::io::stdout().lock().write_all(line.as_bytes());
        }
        Out::Stderr => {
            let _ = std::io::stderr().lock().write_all(line.as_bytes());
        }
        #[cfg(test)]
        Out::Buffer(b) => b
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(line.as_bytes()),
    }
}

/// Runs the program and returns the exit code. `out` gets the log and `err` the errors that stop
/// the program.
pub async fn main(
    args: Vec<String>,
    environ: Vec<(String, String)>,
    out: Out,
    err: Out,
    mut opts: Options,
) -> i32 {
    let exit = |msg: &str| {
        write_line(&err, msg);
        1
    };
    let cfg = match Config::load(environ) {
        Ok(cfg) => cfg,
        Err(e) => return exit(&e.to_string()),
    };
    let log = Logger::new(out, cfg.debug);

    let db_path = Path::new(&cfg.data_dir).join("masto-rss.db");
    let db_name = db_path.display().to_string();
    if let Err(e) = std::fs::create_dir_all(&cfg.data_dir) {
        return exit(&format!(
            "Cannot open the database {db_name}: {}",
            Error::from(e)
        ));
    }
    let store = match Store::open(&db_name) {
        Ok(s) => s,
        Err(e) => return exit(&format!("Cannot open the database {db_name}: {e}")),
    };

    let http = http::client();
    let mut accounts: Vec<Account> = Vec::new();
    let mut account_by_key = HashMap::new();
    for f in &cfg.feeds {
        let i = *account_by_key.entry(account_key(f)).or_insert_with(|| {
            accounts.push(Account {
                instance: f.mastodon_url.clone(),
                token: f.token.clone(),
                feeds: Vec::new(),
            });
            accounts.len() - 1
        });
        accounts[i].feeds.push(f.clone());
    }
    let notify = Notifier::new(
        notify::Settings {
            signal_url: cfg.signal_url.clone(),
            signal_number: cfg.signal_number.clone(),
            ntfy_url: cfg.ntfy_url.clone(),
            ntfy_token: cfg.ntfy_token.clone(),
            ntfy_topic: cfg.ntfy_topic.clone(),
            dry_run: cfg.dry_run,
        },
        http.clone(),
        log.clone(),
    );
    let app = Arc::new(App {
        shared: Mutex::new(Shared {
            accounts: vec![AccountState::default(); accounts.len()],
            ..Shared::default()
        }),
        client: mastodon::Client::new(http.clone()),
        spacing: opts.spacing,
        cfg,
        store,
        log,
        notify,
        http,
        accounts,
        account_by_key,
    });

    let mut args = args.into_iter();
    let code = match args.next().as_deref() {
        Some("import") => app.import_command(args.collect(), &err),
        Some("post") => app.post_command(args.collect(), &err).await,
        None => app.run(&mut opts).await,
        Some(command) => exit(&format!(
            "Unknown command \"{command}\". Usage: {USAGE_COMMANDS}"
        )),
    };
    app.notify.wait().await;
    code
}

impl App {
    fn shared(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn feed_names(&self) -> String {
        self.cfg
            .feeds
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn import_command(&self, args: Vec<String>, err: &Out) -> i32 {
        let name = args.first().map(|s| s.to_lowercase()).unwrap_or_default();
        let file = args.get(1).cloned().unwrap_or_default();
        let Some(f) = self
            .cfg
            .feeds
            .iter()
            .rfind(|f| f.name == name)
            .filter(|_| !file.is_empty())
        else {
            write_line(
                err,
                &format!(
                    "Usage: masto-rss import <name> <file>, where name is one of: {}",
                    self.feed_names()
                ),
            );
            return 1;
        };
        let b = match std::fs::read(&file) {
            Ok(b) => b,
            Err(e) => {
                write_line(err, &format!("Cannot read {file}: {}", Error::from(e)));
                return 1;
            }
        };
        let text = String::from_utf8_lossy(&b).replace("\r\n", "\n");
        let lines: Vec<&str> = text
            .split('\n')
            .map(js::trim)
            .filter(|l| !l.is_empty())
            .collect();
        let mut keys = Vec::new();
        let mut seen = HashSet::new();
        for l in &lines {
            let k = format!("l:{}", feed::normalize_link(l));
            if seen.insert(k.clone()) {
                keys.push(k);
            }
        }
        let added = self.store.lock().transaction(self.cfg.dry_run, |tx| {
            tx.import_keys(&f.name, &f.url, &keys, clock::now_ms())
        });
        let added = match added {
            Ok(n) => n,
            Err(e) => {
                write_line(err, &e.to_string());
                return 1;
            }
        };
        let verb = if self.cfg.dry_run {
            "would import"
        } else {
            "imported"
        };
        self.log.info(format!(
            "{}: {verb} {} from {file} ({})",
            f.name,
            count(lines.len() as i64, "link", "links"),
            count(added as i64, "new key", "new keys")
        ));
        0
    }

    async fn post_command(&self, args: Vec<String>, err: &Out) -> i32 {
        let mut args = args.as_slice();
        let mut language = String::new();
        if args.first().map(String::as_str) == Some("--language") {
            language = args.get(1).cloned().unwrap_or_default();
            args = &args[2.min(args.len())..];
        }
        let which = args.first().cloned().unwrap_or_default();
        let rest = args.get(1..).unwrap_or_default();
        let text = js::trim(&rest.join(" ").replace(r"\n", "\n")).to_string();
        let wanted: Vec<String> = if which == "all" || which == "alla" {
            // "alla" is the old Swedish keyword
            self.cfg.feeds.iter().map(|f| f.name.clone()).collect()
        } else {
            which
                .to_lowercase()
                .split(',')
                .filter(|n| !n.is_empty())
                .map(str::to_string)
                .collect()
        };
        let known = |n: &String| self.cfg.feeds.iter().any(|f| &f.name == n);
        if text.is_empty() || wanted.is_empty() || !wanted.iter().all(known) {
            write_line(
                err,
                &format!(
                    "Usage: masto-rss post [--language en] <name,…|all> <text>, where name is one of: {}",
                    self.feed_names()
                ),
            );
            return 1;
        }
        let mut ok = true;
        for acc in &self.accounts {
            let Some(f) = acc.feeds.iter().find(|f| wanted.contains(&f.name)) else {
                continue;
            };
            if self.cfg.dry_run {
                self.log
                    .info(format!("{}: would post: {}", f.name, one_line(&text)));
                continue;
            }
            // The same text to the same account gives the same key, so a repeat within an hour is
            // not a new post.
            let key = sha256_hex32(&format!("masto-rss post\n{}\n{text}", account_key(f)));
            let params = mastodon::StatusParams {
                status: text.clone(),
                visibility: f.visibility.clone(),
                language: if language.is_empty() {
                    f.language.clone()
                } else {
                    language.clone()
                },
                quote_policy: String::new(),
            };
            match self
                .client
                .post(&acc.instance, &acc.token, &params, &key)
                .await
            {
                Ok(posted) => self.log.info(format!("{}: posted {}", f.name, posted.url)),
                Err(e) => {
                    ok = false;
                    self.log.info(format!("{}: ERROR: {e}", f.name));
                }
            }
        }
        if ok { 0 } else { 1 }
    }

    async fn run(self: &Arc<Self>, opts: &mut Options) -> i32 {
        let cfg = &self.cfg;
        let dry = if cfg.dry_run {
            " in dry-run mode: nothing is posted and nothing is saved"
        } else {
            ""
        };
        self.log
            .info(format!("masto-rss {} starting{dry}", http::version()));
        for f in &cfg.feeds {
            let lang = if f.language.is_empty() {
                "from the feed"
            } else {
                &f.language
            };
            self.log.info(format!(
                "  {}: {} → {}, every {}, {}, language {lang}",
                f.name,
                f.url,
                host(&f.mastodon_url),
                duration(f.interval_ms),
                f.visibility
            ));
        }
        if !cfg.paused.is_empty() {
            self.log
                .info(format!("  paused: {}", cfg.paused.join(", ")));
        }

        let configured: Vec<String> = cfg
            .feeds
            .iter()
            .map(|f| f.name.clone())
            .chain(cfg.paused.iter().cloned())
            .collect();
        let orphans = self.store.lock().orphans(&configured).unwrap_or_else(|e| {
            self.log.info(e.to_string());
            Vec::new()
        });
        for o in orphans {
            if !cfg.dry_run && clock::now_ms() - o.last_used > poll::FORGET_AFTER_MS {
                let _ = self
                    .store
                    .lock()
                    .transaction(false, |tx| tx.forget(&o.name));
                self.log.info(format!(
                    "{}: not in the configuration for 30 days, its history has been removed",
                    o.name
                ));
            } else {
                self.log.info(format!(
                    "{}: in the database but not in the configuration; its history is removed after 30 days",
                    o.name
                ));
            }
        }

        let weak = Arc::downgrade(self);
        self.client.set_deprecation_handler(move |endpoint, value| {
            let Some(app) = weak.upgrade() else {
                return;
            };
            let message = format!(
                "Mastodon says that {endpoint} is being phased out (Deprecation: {value}). masto-rss needs to be updated."
            );
            if app.cfg.dry_run {
                app.log.info(&message);
            } else if app
                .store
                .lock()
                .first_notice(&format!("deprecation {endpoint}"), clock::now_ms())
                .unwrap_or(false)
            {
                app.log.info(&message);
                app.notify.send(Message::new(message).tag("warning"));
            }
        });

        let mut seen_instance = HashSet::new();
        for f in &cfg.feeds {
            if seen_instance.insert(f.mastodon_url.clone()) {
                self.check_instance(&f.mastodon_url).await;
            }
        }
        for i in 0..self.accounts.len() {
            self.check_account(i, true).await;
        }

        if cfg.once {
            let mut ok = true;
            for i in 0..cfg.feeds.len() {
                ok = self.run_feed(i).await.ok && ok;
            }
            return if ok { 0 } else { 1 };
        }
        self.serve(opts).await
    }

    async fn check_instance(&self, url: &str) {
        let info = match self.client.instance(url).await {
            Ok(info) => info,
            Err(e) => {
                self.log.info(format!(
                    "{}: could not read the instance's details ({e}); assuming {} characters",
                    host(url),
                    DEFAULT_LIMITS.max_characters
                ));
                return;
            }
        };
        // Without api_versions (older Mastodon or another server) links count at full length, to
        // be safe.
        let limits = Limits {
            max_characters: usize::try_from(info.max_characters).unwrap_or(0),
            characters_per_url: if info.api_version != 0 {
                usize::try_from(info.characters_per_url).unwrap_or(0)
            } else {
                0
            },
        };
        {
            let mut shared = self.shared();
            if !shared.instances.contains_key(url) {
                shared.instance_order.push(url.to_string());
            }
            shared.instances.insert(
                url.to_string(),
                Instance {
                    limits,
                    api_version: info.api_version,
                },
            );
        }

        let before = self.store.lock().get_instance(url).ok().flatten();
        let minor = |v: &str| v.split('.').take(2).collect::<Vec<_>>().join(".");
        match before {
            None => self.log.info(format!(
                "{}: Mastodon {}, API version {}, {} characters per post",
                host(url),
                info.version,
                info.api_version,
                info.max_characters
            )),
            Some(b)
                if b.api_version != info.api_version
                    || minor(&b.version) != minor(&info.version) =>
            {
                let message = format!(
                    "{} has gone from Mastodon {} (API {}) to {} (API {}). Read Mastodon's CHANGELOG and check whether masto-rss needs changes.",
                    host(url),
                    b.version,
                    b.api_version,
                    info.version,
                    info.api_version
                );
                self.log.info(&message);
                self.notify
                    .send(Message::new(message).tag("information_source"));
            }
            Some(b) if b.version != info.version => self.log.info(format!(
                "{}: Mastodon {} → {}",
                host(url),
                b.version,
                info.version
            )),
            Some(_) => {}
        }
        if !self.cfg.dry_run {
            let _ = self.store.lock().save_instance(
                url,
                &info.version,
                info.api_version,
                clock::now_ms(),
            );
        }
    }

    fn names(&self, acc: usize) -> String {
        self.accounts[acc]
            .feeds
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn block(&self, acc: usize, reason: String) {
        {
            let mut shared = self.shared();
            if !shared.accounts[acc].blocked.is_empty() {
                return;
            }
            shared.accounts[acc].blocked = reason.clone();
        }
        let message = format!(
            "{}: {reason}. Nothing is posted for the account until this is fixed and masto-rss is restarted.",
            self.names(acc)
        );
        self.log.info(&message);
        self.notify
            .send(Message::new(message).high().tag("no_entry"));
    }

    async fn check_account(&self, i: usize, first: bool) {
        let acc = &self.accounts[i];
        if first {
            match self.client.verify_app(&acc.instance, &acc.token).await {
                Ok(app) if !mastodon::can_post(&app.scopes) => {
                    let has = if app.scopes.is_empty() {
                        "none".to_string()
                    } else {
                        app.scopes.join(", ")
                    };
                    self.block(i, format!("token lacks write:statuses (has {has})"));
                }
                Ok(_) => {}
                Err(e) if e.mastodon_kind() == Some(MastodonKind::Auth) => {
                    self.block(i, format!("token rejected ({})", e.msg));
                }
                Err(e) => self.log.info(format!(
                    "{}: could not check the token ({e})",
                    self.names(i)
                )),
            }
        }
        if !self.shared().accounts[i].blocked.is_empty() {
            return;
        }
        let info = match self.client.verify_account(&acc.instance, &acc.token).await {
            Ok(info) => info,
            Err(e) => {
                // The account is only needed for the status page and the hourly check, not for
                // posting.
                if first {
                    self.log.info(format!(
                        "{}: could not read the account ({e})",
                        self.names(i)
                    ));
                }
                return;
            }
        };
        self.shared().accounts[i].info = Some(info.clone());
        if first {
            let bot = if info.bot {
                ""
            } else {
                ". The account is not marked as a bot (Preferences → Profile)"
            };
            self.log.info(format!(
                "{}: @{}@{}, {}{bot}",
                self.names(i),
                info.acct,
                host(&acc.instance),
                count(info.followers, "follower", "followers")
            ));
        }
    }

    fn report(&self, f: &Feed, r: &Polled) {
        let name = &f.name;
        if let Some(redirect) = &r.redirect
            && self.shared().redirects_logged.insert(name.clone())
        {
            if redirect.permanent {
                self.log.info(format!(
                    "{name}: the address has moved permanently to {}; update {}URL",
                    redirect.to, f.prefix
                ));
            } else {
                self.log
                    .debug(format!("{name}: temporarily redirected to {}", redirect.to));
            }
        }
        let quiet = |text: String| {
            if self.cfg.once {
                self.log.info(text);
            } else {
                self.log.debug(text);
            }
        };
        if r.unchanged {
            quiet(format!("{name}: unchanged (304)"));
            return;
        }
        let d = &r.decision;
        if r.unrecognized > 0 {
            self.log.debug(format!(
                "{name}: skipping {} with neither id nor link",
                count(r.unrecognized as i64, "item", "items")
            ));
        }
        match d.reason {
            Reason::FirstRun => {
                let rest = if d.post.is_empty() {
                    ", nothing is posted".to_string()
                } else {
                    format!(", {} added to the outbox (BACKFILL)", d.post.len())
                };
                self.log.info(format!(
                    "{name}: new feed, {} marked as seen{rest}",
                    count(d.skipped.len() as i64, "item", "items")
                ));
            }
            Reason::Anomaly => self.log.info(format!(
                "{name}: WARNING: {} of {} items look new at once. Everything is marked as seen and nothing is posted. Has the site changed its addresses or GUIDs?",
                d.skipped.len(),
                r.items
            )),
            Reason::None if !d.skipped.is_empty() => self.log.info(format!(
                "{name}: skipping {} older than {}",
                count(d.skipped.len() as i64, "item", "items"),
                duration(f.max_age_ms)
            )),
            Reason::None => {}
        }
        for q in &r.queued {
            if self.cfg.dry_run {
                self.log
                    .info(format!("{name}: would post: {}", one_line(&q.status)));
            } else {
                self.log
                    .debug(format!("{name}: in the outbox: {}", q.title));
            }
        }
        if !d.deferred.is_empty() {
            self.log.info(format!(
                "{name}: {} more wait until the next round (at most {} per round)",
                d.deferred.len(),
                f.max_posts_per_poll
            ));
        }
        if d.post.is_empty() && d.skipped.is_empty() && d.deferred.is_empty() {
            quiet(format!(
                "{name}: nothing new ({})",
                count(r.items as i64, "item", "items")
            ));
        }
    }

    /// Sends what is waiting in the feed's outbox.
    async fn send(&self, f: &Feed) -> Result<(), Error> {
        let acc = self.account_by_key[&account_key(f)];
        let (blocked, account) = {
            let shared = self.shared();
            let state = &shared.accounts[acc];
            let account = DeliverAccount {
                id: state
                    .info
                    .as_ref()
                    .map(|i| i.id.clone())
                    .unwrap_or_default(),
                quotes: shared
                    .instances
                    .get(&f.mastodon_url)
                    .is_some_and(|i| i.api_version >= 7),
            };
            (!state.blocked.is_empty(), account)
        };
        if self.cfg.dry_run || blocked {
            return Ok(());
        }
        let result = deliver::deliver(
            &self.client,
            f,
            &self.store,
            &account,
            deliver::Options {
                now: &clock::now_ms,
                spacing: self.spacing,
            },
        )
        .await?;
        for p in &result.sent {
            let verb = if p.already_there {
                "already there"
            } else {
                "posted"
            };
            let title = if p.post.title.is_empty() {
                "untitled"
            } else {
                &p.post.title
            };
            self.log
                .info(format!("{}: {verb} {} ({title})", f.name, p.url));
        }
        for p in &result.expired {
            self.log.info(format!(
                "{}: not posted, waited longer than {}: {}",
                f.name,
                duration(f.max_age_ms),
                p.title
            ));
        }
        for fl in &result.failed {
            self.log.info(format!(
                "{}: Mastodon rejected \"{}\": {}",
                f.name, fl.post.title, fl.error
            ));
            self.notify.send(
                Message::new(format!(
                    "Mastodon rejected a post from {} ({}): {}",
                    f.name, fl.error, fl.post.title
                ))
                .high()
                .tag("x")
                .click(fl.post.link.clone()),
            );
        }
        if let Some(retry) = &result.retry {
            let at = clock::format_local(retry.next_attempt_at, "%H:%M");
            self.log.info(format!(
                "{}: could not post ({}); next attempt at {at} at the earliest",
                f.name, retry.error
            ));
        }
        if let Some(e) = &result.auth_error {
            self.block(acc, format!("token rejected ({})", e.msg));
        }
        Ok(())
    }

    /// Runs one round and returns the time until the next.
    async fn run_feed(&self, i: usize) -> Outcome {
        let f = &self.cfg.feeds[i];
        let limits = self
            .shared()
            .instances
            .get(&f.mastodon_url)
            .map_or(DEFAULT_LIMITS, |i| i.limits);
        let polled = poll::poll(
            f,
            &self.store,
            PollOptions {
                dry_run: self.cfg.dry_run,
                limits,
                now: clock::now_ms(),
                http: &self.http,
            },
        )
        .await;
        let fail_notify_after = i64::from(self.cfg.fail_notify_after);
        let out = match polled {
            Ok(result) => {
                self.report(f, &result);
                if result.previous_failures >= fail_notify_after {
                    self.notify.send(
                        Message::new(format!("{}: the feed works again", f.name))
                            .tag("white_check_mark"),
                    );
                }
                if !result.unchanged && result.decision.reason == Reason::Anomaly {
                    self.notify.send(
                        Message::new(format!(
                            "{}: {} of {} items looked new at once. Everything was marked as seen and nothing was posted. Has the site changed its addresses or GUIDs?",
                            f.name,
                            result.decision.skipped.len(),
                            result.items
                        ))
                        .high()
                        .tag("warning"),
                    );
                }
                Outcome {
                    ok: true,
                    next_ms: (f.interval_ms as f64 * (0.9 + clock::random() * 0.2)).round() as i64,
                }
            }
            Err(e) => {
                let (failures, cause) = match e {
                    PollError::Feed { failures, error } => (failures, error),
                    PollError::Store(error) => (1, error),
                };
                let retry_after_ms = match cause.detail {
                    Detail::Http {
                        retry_after: Some(s),
                        ..
                    } => s as f64 * 1000.0,
                    _ => 0.0,
                };
                let next = (f.interval_ms as f64 * 2f64.powf((failures - 1) as f64))
                    .max(retry_after_ms)
                    .min(MAX_BACKOFF_MS);
                self.log.info(format!(
                    "{}: ERROR ({failures} in a row): {cause}; next attempt in {} min",
                    f.name,
                    ((next / 60_000.0).round() as i64).max(1)
                ));
                if failures == fail_notify_after {
                    self.notify.send(
                        Message::new(format!(
                            "{}: the feed could not be fetched {} in a row ({cause})",
                            f.name,
                            count(failures, "time", "times")
                        ))
                        .high()
                        .tag("warning"),
                    );
                }
                Outcome {
                    ok: false,
                    next_ms: next as i64,
                }
            }
        };
        // The outbox is emptied even when fetching fails: it can hold posts from earlier rounds.
        if let Err(e) = self.send(f).await {
            self.log
                .info(format!("{}: error while posting: {e}", f.name));
        }
        out
    }

    fn snapshot(&self) -> Snapshot {
        let now = clock::now_ms();
        let mut feeds = Vec::with_capacity(self.cfg.feeds.len());
        let mut errors = 0;
        for f in &self.cfg.feeds {
            let (blocked, info) = {
                let shared = self.shared();
                let state = &shared.accounts[self.account_by_key[&account_key(f)]];
                (state.blocked.clone(), state.info.clone())
            };
            let (failures, last) = {
                let db = self.store.lock();
                let failures = db
                    .get_feed(&f.name)
                    .ok()
                    .flatten()
                    .map_or(0, |s| s.failures);
                (failures, db.last_posted(&f.name).ok().flatten())
            };
            let mut problem = blocked;
            if problem.is_empty() && failures > 0 {
                problem = format!("feed not responding ({failures} in a row)");
            }
            let last_text = match (last, &info) {
                (Some(last), _) => status::ago(last, now),
                (None, Some(info)) if !info.last_status_at.is_empty() => {
                    status::days_ago_date(&info.last_status_at, now)
                }
                _ => "no posts yet".to_string(),
            };
            let mut fs = status::Feed {
                name: f.name.clone(),
                account: f.name.clone(),
                ok: problem.is_empty(),
                ..status::Feed::default()
            };
            let mut followers = String::new();
            if let Some(info) = &info {
                fs.account = format!("@{}", info.acct);
                fs.url = info.url.clone();
                fs.followers = Some(info.followers);
                fs.posts = Some(info.posts);
                followers = format!("{} · ", status::followers(info.followers));
            }
            if let Some(last) = last {
                fs.last_post = clock::iso_utc(last);
            }
            if problem.is_empty() {
                fs.summary = format!("{followers}{last_text}");
            } else {
                fs.summary = format!("error: {problem}");
                fs.problem = problem;
                errors += 1;
            }
            feeds.push(fs);
        }
        let posted = self
            .store
            .lock()
            .posted_since(now - 86_400_000)
            .unwrap_or(0);
        Snapshot {
            version: http::version().to_string(),
            totals: status::Totals {
                feeds: feeds.len(),
                posted_last_day: posted,
                errors,
            },
            feeds,
        }
    }

    /// Runs the feeds on their timers until SIGTERM or SIGINT.
    async fn serve(self: &Arc<Self>, opts: &mut Options) -> i32 {
        let mut background: Vec<JoinHandle<()>> = Vec::new();
        if self.cfg.status_port != 0 {
            match tokio::net::TcpListener::bind(("0.0.0.0", self.cfg.status_port)).await {
                Err(e) => self.log.info(format!(
                    "The status page could not start on port {}: {}",
                    self.cfg.status_port,
                    Error::from(e)
                )),
                Ok(listener) => {
                    let addr = listener.local_addr().ok();
                    let app = Arc::downgrade(self);
                    let router = status::router(Arc::new(move || {
                        app.upgrade().map(|a| a.snapshot()).unwrap_or_default()
                    }));
                    background.push(tokio::spawn(async move {
                        let _ = axum::serve(listener, router).await;
                    }));
                    if let (Some(tx), Some(addr)) = (opts.listening.take(), addr) {
                        let _ = tx.send(addr);
                    }
                }
            }
        }

        let heartbeat_file = opts.heartbeat_file.clone();
        let log = self.log.clone();
        let heartbeat = move || match std::fs::write(&heartbeat_file, b"") {
            Ok(()) => true,
            Err(e) => {
                log.info(format!(
                    "Cannot write {heartbeat_file}, the health check will fail: {}",
                    Error::from(e)
                ));
                false
            }
        };
        if heartbeat() {
            background.push(tokio::spawn(async move {
                let mut t = tokio::time::interval_at(
                    tokio::time::Instant::now() + HEARTBEAT_INTERVAL,
                    HEARTBEAT_INTERVAL,
                );
                loop {
                    t.tick().await;
                    if !heartbeat() {
                        return;
                    }
                }
            }));
        }

        // Accounts are re-read every hour (for the status page) and instances every day.
        let app = self.clone();
        background.push(tokio::spawn(async move {
            let start = tokio::time::Instant::now();
            let mut accounts = tokio::time::interval_at(start + ACCOUNT_REFRESH, ACCOUNT_REFRESH);
            let mut instances =
                tokio::time::interval_at(start + INSTANCE_REFRESH, INSTANCE_REFRESH);
            loop {
                tokio::select! {
                    _ = accounts.tick() => {
                        for i in 0..app.accounts.len() {
                            let app = app.clone();
                            tokio::spawn(async move { app.check_account(i, false).await });
                        }
                    }
                    _ = instances.tick() => {
                        let urls = app.shared().instance_order.clone();
                        for url in urls {
                            let app = app.clone();
                            tokio::spawn(async move { app.check_instance(&url).await });
                        }
                    }
                }
            }
        }));

        // Feeds run one at a time, in the order their timers fire.
        let (queue, mut feeds) = mpsc::unbounded_channel();
        let timers = Arc::new(Timers {
            queue,
            state: Mutex::new((false, HashMap::new())),
        });
        for i in 0..self.cfg.feeds.len() {
            timers.schedule(i, (opts.start_delay)(i));
        }
        if self.cfg.feeds.is_empty() {
            self.log
                .info("All feeds are paused; waiting without doing anything");
        }

        let (stop_tx, mut stop) = watch::channel(false);
        let app = self.clone();
        let worker_timers = timers.clone();
        let worker = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = stop.changed() => return,
                    Some(i) = feeds.recv() => {
                        if *stop.borrow() {
                            return;
                        }
                        let result = app.run_feed(i).await;
                        worker_timers.schedule(i, Duration::from_millis(result.next_ms.max(0) as u64));
                    }
                }
            }
        });

        let name = match opts.signals.as_mut() {
            Some(rx) => rx.recv().await.unwrap_or("SIGTERM"),
            None => wait_for_signal().await,
        };
        self.log.info(format!("{name}: shutting down"));
        timers.stop();
        let _ = stop_tx.send(true);
        // A round in progress gets a moment to finish.
        let _ = tokio::time::timeout(SHUTDOWN_GRACE, worker).await;
        for task in background {
            task.abort();
        }
        0
    }
}

/// The feeds' timers: each feed is put in the queue when its timer fires.
struct Timers {
    queue: mpsc::UnboundedSender<usize>,
    /// Whether the program is stopping, and the timers.
    state: Mutex<(bool, HashMap<usize, AbortHandle>)>,
}

impl Timers {
    fn schedule(&self, i: usize, delay: Duration) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.0 {
            return;
        }
        let queue = self.queue.clone();
        let task = tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = queue.send(i);
        });
        state.1.insert(i, task.abort_handle());
    }

    fn stop(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.0 = true;
        for (_, t) in state.1.drain() {
            t.abort();
        }
    }
}

struct Outcome {
    ok: bool,
    next_ms: i64,
}

/// Waits for SIGTERM or SIGINT and returns its name.
async fn wait_for_signal() -> &'static str {
    use tokio::signal::unix::{SignalKind, signal};
    match (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) {
        (Ok(mut term), Ok(mut int)) => tokio::select! {
            _ = term.recv() => "SIGTERM",
            _ = int.recv() => "SIGINT",
        },
        _ => std::future::pending().await,
    }
}

/// The first 32 hexadecimal digits of the text's SHA-256.
fn sha256_hex32(text: &str) -> String {
    use std::fmt::Write;
    let sum = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
    let mut hex = String::with_capacity(32);
    for b in &sum.as_ref()[..16] {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

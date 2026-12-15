//! The configuration, from environment variables.
//!
//! Each feed has a name, and its settings are called FEED_<NAME>_<FIELD>. A global value (the same
//! field without a prefix, for example INTERVAL) applies to every feed that has no value of its
//! own. Validation is strict: an unknown FEED_* variable or an invalid value stops startup, and all
//! errors are reported at once.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;

use crate::{js, weburl};

pub const VISIBILITIES: &[&str] = &["public", "unlisted", "private", "direct"];
pub const QUOTE_POLICIES: &[&str] = &["public", "followers", "nobody"];
pub const TEMPLATE_FIELDS: &[&str] = &["title", "link", "summary", "author", "feed"];

/// A feed's settings.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Feed {
    /// The name in lowercase, for example "news". The feed's identity in the database.
    pub name: String,
    /// The prefix in the environment variables, for example "FEED_NEWS_".
    pub prefix: String,
    pub url: String,
    pub token: String,
    /// The instance's URL without a trailing slash.
    pub mastodon_url: String,
    pub interval_ms: i64,
    pub visibility: String,
    /// An ISO 639 code. Empty: the feed's own language is used.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub language: String,
    pub template: String,
    /// Empty when the account's default applies.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub quote_policy: String,
    /// 0 = no age limit.
    pub max_age_ms: i64,
    pub max_posts_per_poll: usize,
    pub backfill: usize,
}

/// The whole configuration.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    /// The feeds to run, sorted by name.
    pub feeds: Vec<Feed>,
    /// The names of feeds with ENABLED=false. Their history is kept.
    pub paused: Vec<String>,
    pub data_dir: String,
    pub dry_run: bool,
    pub once: bool,
    pub debug: bool,
    /// signal-cli-rest-api for notifications; empty = off.
    pub signal_url: String,
    pub signal_number: String,
    /// An ntfy server for notifications; empty URL = off. The token is never written out.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub ntfy_url: String,
    #[serde(skip)]
    pub ntfy_token: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub ntfy_topic: String,
    /// Send a notification when a feed has failed this many times in a row.
    pub fail_notify_after: u32,
    /// The port for the status page (/status); 0 = off.
    pub status_port: u16,
}

/// All errors in the configuration.
#[derive(Debug)]
pub struct Error {
    pub problems: Vec<String>,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Configuration errors:")?;
        for p in &self.problems {
            write!(f, "\n  - {p}")?;
        }
        Ok(())
    }
}

/// Fields that can be set both globally and per feed.
const SHARED: &[&str] = &[
    "MASTODON_URL",
    "INTERVAL",
    "VISIBILITY",
    "TEMPLATE",
    "QUOTE_POLICY",
    "MAX_AGE",
    "MAX_POSTS_PER_POLL",
    "BACKFILL",
];

/// Fields that exist only per feed. LANGUAGE belongs here because a global LANGUAGE is already a
/// common system variable (gettext), for example "en_US:en".
const OWN: &[&str] = &["URL", "TOKEN", "ENABLED", "LANGUAGE"];

const MIN_INTERVAL_MS: i64 = 60_000;

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid pattern")
}

/// The name is matched as short as possible, so that FEED_X_MASTODON_URL becomes feed X and field
/// MASTODON_URL.
static FEED_KEY: LazyLock<Regex> = LazyLock::new(|| {
    let fields: Vec<&str> = OWN.iter().chain(SHARED).copied().collect();
    re(&format!(
        "^FEED_([A-Z0-9][A-Z0-9_]*?)_({})$",
        fields.join("|")
    ))
});
static DIGITS: LazyLock<Regex> = LazyLock::new(|| re("^[0-9]+$"));
static DURATION: LazyLock<Regex> =
    LazyLock::new(|| re("^(?:([0-9]+)d)?(?:([0-9]+)h)?(?:([0-9]+)m)?(?:([0-9]+)s)?$"));
static LANGUAGE: LazyLock<Regex> =
    LazyLock::new(|| re("^([a-zA-Z]{2,3})(?:[-_][a-zA-Z0-9]{1,8})*$"));
pub(crate) static FIELD: LazyLock<Regex> = LazyLock::new(|| re(r"\{([0-9A-Za-z_]+)\}"));
static NTFY_TOPIC: LazyLock<Regex> = LazyLock::new(|| re("^[-_A-Za-z0-9]{1,64}$"));

/// Number(digits) in JavaScript, without overflowing.
fn number(digits: &str) -> f64 {
    digits.parse().unwrap_or(0.0)
}

fn to_ms(f: f64) -> i64 {
    if f >= i64::MAX as f64 {
        i64::MAX
    } else {
        f as i64
    }
}

/// Parses "900" (seconds), "15m", "1h30m" or "2d" into milliseconds; `None` if it cannot be
/// parsed.
pub fn parse_duration(text: &str) -> Option<i64> {
    let t = js::trim(text).to_lowercase();
    if DIGITS.is_match(&t) {
        return Some(to_ms(number(&t) * 1000.0));
    }
    let m = DURATION.captures(&t).filter(|_| !t.is_empty())?;
    let n = |i| m.get(i).map_or(0.0, |g| number(g.as_str()));
    Some(to_ms(
        (((n(1) * 24.0 + n(2)) * 60.0 + n(3)) * 60.0 + n(4)) * 1000.0,
    ))
}

const TRUE_WORDS: &[&str] = &["1", "true", "yes", "ja", "on"];
const FALSE_WORDS: &[&str] = &["0", "false", "no", "nej", "off"];

fn flag(value: &str) -> bool {
    TRUE_WORDS.contains(&js::trim(value).to_ascii_lowercase().as_str())
}

fn is_bool(value: &str) -> bool {
    let v = value.to_ascii_lowercase();
    TRUE_WORDS.contains(&v.as_str()) || FALSE_WORDS.contains(&v.as_str())
}

fn http_url(value: &str) -> Option<weburl::Url> {
    weburl::parse(value)
        .ok()
        .filter(|u| u.scheme() == "http" || u.scheme() == "https")
}

/// Problems in the order they were found, each once.
#[derive(Default)]
struct Problems(Vec<String>);

impl Problems {
    fn add(&mut self, p: String) {
        if !self.0.contains(&p) {
            self.0.push(p);
        }
    }
}

impl Config {
    /// Reads the configuration. `environ` is the environment in the order the process received it,
    /// since errors are reported in that order.
    pub fn load<I, K, V>(environ: I) -> Result<Config, Error>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let mut env: HashMap<String, String> = HashMap::new();
        let mut problems = Problems::default();
        let mut by_name: HashMap<String, HashMap<String, String>> = HashMap::new();

        for (key, raw) in environ {
            let (key, raw) = (key.into(), raw.into());
            if env.contains_key(&key) {
                continue; // like process.env: the first occurrence wins
            }
            env.insert(key.clone(), raw.clone());
            if !key.starts_with("FEED_") {
                continue;
            }
            let Some(m) = FEED_KEY.captures(&key) else {
                problems.add(format!("Unknown setting {key} (typo?)"));
                continue;
            };
            by_name
                .entry(m[1].to_string())
                .or_default()
                .insert(m[2].to_string(), js::trim(&raw).to_string());
        }
        let global = |name: &str| env.get(name).map_or("", |v| js::trim(v));

        let mut cfg = Config::default();
        let mut env_names: Vec<&String> = by_name.keys().collect();
        env_names.sort_by(|a, b| {
            if js::less(a, b) {
                std::cmp::Ordering::Less
            } else if js::less(b, a) {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        });

        for env_name in env_names {
            let fields = &by_name[env_name];
            let own = |field: &str| fields.get(field).map_or("", String::as_str);
            let prefix = format!("FEED_{env_name}_");
            let name = env_name.to_lowercase();
            let enabled = own("ENABLED");
            if !enabled.is_empty() && !is_bool(enabled) {
                problems.add(format!(
                    "{prefix}ENABLED must be true or false, not \"{enabled}\""
                ));
            }
            if !enabled.is_empty() && !flag(enabled) {
                cfg.paused.push(name);
                continue;
            }

            let mut failed = false;
            let mut fail = |msg: String| {
                failed = true;
                problems.add(msg);
            };
            // The feed's own value, otherwise the global one, and the variable that supplied it.
            let pick = |field: &str| -> Option<(String, String)> {
                if !own(field).is_empty() {
                    return Some((own(field).to_string(), format!("{prefix}{field}")));
                }
                let g = global(field);
                (!g.is_empty()).then(|| (g.to_string(), field.to_string()))
            };
            let source = |field: &str| format!("{prefix}{field}");

            let url = own("URL").to_string();
            if url.is_empty() {
                fail(format!("{prefix}URL is missing"));
            } else if http_url(&url).is_none() {
                fail(format!("{prefix}URL is not an http(s) URL: \"{url}\""));
            }
            let token = own("TOKEN").to_string();
            if token.is_empty() {
                fail(format!("{prefix}TOKEN is missing"));
            }

            let mut instance_url = None;
            match pick("MASTODON_URL") {
                None => fail(format!(
                    "MASTODON_URL is missing (globally or as {prefix}MASTODON_URL)"
                )),
                Some((value, src)) => {
                    instance_url = http_url(&value)
                        .filter(|u| u.path() == "/" && weburl::search(u).is_empty());
                    if instance_url.is_none() {
                        fail(format!(
                            "{src} must be the instance's URL, for example https://mastodon.nu"
                        ));
                    }
                }
            }

            let mut duration = |field: &str, fallback: &str, min: i64| -> i64 {
                let (value, src) =
                    pick(field).unwrap_or_else(|| (fallback.to_string(), source(field)));
                match parse_duration(&value) {
                    None => {
                        fail(format!(
                            "{src} is not a duration: \"{value}\" (for example 900, 15m or 1h30m)"
                        ));
                        0
                    }
                    Some(ms) => {
                        if ms < min {
                            fail(format!("{src} is too short: at least {} s", min / 1000));
                        }
                        ms
                    }
                }
            };
            let interval_ms = duration("INTERVAL", "15m", MIN_INTERVAL_MS);
            let max_age_ms = duration("MAX_AGE", "48h", 0);

            let mut integer = |field: &str, fallback: &str, min: f64| -> usize {
                let (value, src) =
                    pick(field).unwrap_or_else(|| (fallback.to_string(), source(field)));
                if !DIGITS.is_match(&value) || number(&value) < min {
                    fail(format!(
                        "{src} must be an integer, at least {}: \"{value}\"",
                        js::format_number(min)
                    ));
                }
                number(&value).min(i32::MAX as f64) as usize
            };
            let max_posts_per_poll = integer("MAX_POSTS_PER_POLL", "5", 1.0);
            let backfill = integer("BACKFILL", "0", 0.0);

            let mut one_of = |field: &str, allowed: &[&str], fallback: &str| -> String {
                let Some((value, src)) = pick(field) else {
                    return fallback.to_string();
                };
                let lower = value.to_lowercase();
                if !allowed.contains(&lower.as_str()) {
                    fail(format!("{src} must be {}: \"{value}\"", allowed.join(", ")));
                }
                lower
            };
            let visibility = one_of("VISIBILITY", VISIBILITIES, "public");
            let quote_policy = one_of("QUOTE_POLICY", QUOTE_POLICIES, "");

            let lang = own("LANGUAGE");
            let mut language = String::new();
            if !lang.is_empty() {
                match LANGUAGE.captures(lang) {
                    Some(m) => language = m[1].to_lowercase(),
                    None => fail(format!(
                        "{prefix}LANGUAGE must be a language code such as sv or en: \"{lang}\""
                    )),
                }
            }

            let (tpl, tpl_source) = pick("TEMPLATE")
                .unwrap_or_else(|| ("{title}\n\n{link}".to_string(), source("TEMPLATE")));
            // A \n in the value becomes a line break, so that the template can be written on one
            // line in .env.
            let template = tpl.replace("\\n", "\n");
            for m in FIELD.captures_iter(&template) {
                if !TEMPLATE_FIELDS.contains(&&m[1]) {
                    let valid: Vec<String> =
                        TEMPLATE_FIELDS.iter().map(|f| format!("{{{f}}}")).collect();
                    fail(format!(
                        "{tpl_source} has unknown field {{{}}}; valid fields are {}",
                        &m[1],
                        valid.join(", ")
                    ));
                }
            }

            if failed {
                continue;
            }
            cfg.feeds.push(Feed {
                name,
                prefix,
                url,
                token,
                mastodon_url: instance_url.map(|u| weburl::origin(&u)).unwrap_or_default(),
                interval_ms,
                visibility,
                language,
                template,
                quote_policy,
                max_age_ms,
                max_posts_per_poll,
                backfill,
            });
        }

        let mut targets: HashMap<String, &str> = HashMap::new();
        for feed in &cfg.feeds {
            let target = format!("{}\n{}\n{}", feed.url, feed.mastodon_url, feed.token);
            match targets.get(&target) {
                Some(other) => problems.add(format!(
                    "{other} and {} post the same feed to the same account",
                    feed.prefix
                )),
                None => {
                    targets.insert(target, &feed.prefix);
                }
            }
        }

        if cfg.feeds.is_empty() && cfg.paused.is_empty() && problems.0.is_empty() {
            problems.add("No feeds: set at least FEED_<NAME>_URL and FEED_<NAME>_TOKEN".into());
        }

        let mut number_env = |name: &str, fallback: &str, min: f64, max: f64| -> f64 {
            let value = match global(name) {
                "" => fallback,
                v => v,
            };
            let n = number(value);
            if !DIGITS.is_match(value) || n < min || n > max {
                problems.add(format!(
                    "{name} must be an integer between {} and {}: \"{value}\"",
                    js::format_number(min),
                    js::format_number(max)
                ));
            }
            n.min(i32::MAX as f64)
        };
        cfg.fail_notify_after = number_env("FAIL_NOTIFY_AFTER", "3", 1.0, f64::INFINITY) as u32;
        cfg.status_port = number_env("STATUS_PORT", "8080", 0.0, 65535.0).min(65535.0) as u16;

        cfg.signal_url = global("SIGNAL_API_URL").trim_end_matches('/').to_string();
        cfg.signal_number = global("SIGNAL_NUMBER").to_string();
        if !cfg.signal_url.is_empty() && http_url(&cfg.signal_url).is_none() {
            problems.add(format!(
                "SIGNAL_API_URL is not an http(s) URL: \"{}\"",
                cfg.signal_url
            ));
        }
        if cfg.signal_url.is_empty() != cfg.signal_number.is_empty() {
            problems.add(
                "SIGNAL_API_URL and SIGNAL_NUMBER are both required for Signal notifications"
                    .into(),
            );
        }
        cfg.ntfy_url = global("NTFY_URL").trim_end_matches('/').to_string();
        cfg.ntfy_token = global("NTFY_TOKEN").to_string();
        if !cfg.ntfy_url.is_empty() && http_url(&cfg.ntfy_url).is_none() {
            problems.add(format!(
                "NTFY_URL is not an http(s) URL: \"{}\"",
                cfg.ntfy_url
            ));
        }
        if cfg.ntfy_url.is_empty() != cfg.ntfy_token.is_empty() {
            problems.add("NTFY_URL and NTFY_TOKEN are both required for ntfy notifications".into());
        }
        if !cfg.ntfy_url.is_empty() {
            cfg.ntfy_topic = match global("NTFY_TOPIC") {
                "" => "masto-rss".into(),
                t => t.into(),
            };
            if !NTFY_TOPIC.is_match(&cfg.ntfy_topic) {
                problems.add(format!(
                    "NTFY_TOPIC may only contain letters, digits, - and _ (at most 64): \"{}\"",
                    cfg.ntfy_topic
                ));
            }
        }
        if !problems.0.is_empty() {
            return Err(Error {
                problems: problems.0,
            });
        }

        cfg.data_dir = match global("DATA_DIR") {
            "" => "/data".into(),
            d => d.into(),
        };
        cfg.dry_run = flag(global("DRY_RUN"));
        cfg.once = flag(global("ONCE"));
        cfg.debug = global("LOG_LEVEL").to_lowercase() == "debug";
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil;

    #[derive(serde::Deserialize)]
    struct Golden {
        durations: Vec<Duration>,
        configs: Vec<Case>,
    }
    #[derive(serde::Deserialize)]
    struct Duration {
        text: String,
        ms: Option<i64>,
    }
    #[derive(serde::Deserialize)]
    struct Case {
        env: Vec<(String, String)>,
        config: Option<serde_json::Value>,
        problems: Option<Vec<String>>,
    }

    /// The configuration and the errors must be the same as in the TypeScript version, in the
    /// same order.
    #[test]
    fn golden() {
        let golden: Golden = testutil::golden("config.json");
        for d in golden.durations {
            assert_eq!(parse_duration(&d.text), d.ms, "{:?}", d.text);
        }
        for c in golden.configs {
            match (Config::load(c.env.clone()), c.problems) {
                (Err(e), Some(want)) => assert_eq!(e.problems, want, "{:?}", c.env),
                (Ok(cfg), None) => assert_eq!(
                    serde_json::to_value(&cfg).unwrap(),
                    c.config.unwrap(),
                    "{:?}",
                    c.env
                ),
                (got, want) => panic!("{:?}: got {got:?}, want {want:?}", c.env),
            }
        }
    }

    fn with(extra: &[&str]) -> Vec<(String, String)> {
        [
            "MASTODON_URL=https://mastodon.example",
            "FEED_NEWS_URL=https://example.com/feed/",
            "FEED_NEWS_TOKEN=token-1",
        ]
        .iter()
        .chain(extra)
        .map(|kv| {
            let (k, v) = kv.split_once('=').unwrap();
            (k.to_string(), v.to_string())
        })
        .collect()
    }

    #[test]
    fn ntfy() {
        let cfg = Config::load(with(&[])).unwrap();
        assert!(cfg.ntfy_url.is_empty() && cfg.ntfy_token.is_empty() && cfg.ntfy_topic.is_empty());
        let cfg = Config::load(with(&[
            "NTFY_URL=http://ntfy.example:8080/",
            "NTFY_TOKEN=tk_invented",
        ]))
        .unwrap();
        assert_eq!(
            (
                cfg.ntfy_url.as_str(),
                cfg.ntfy_token.as_str(),
                cfg.ntfy_topic.as_str()
            ),
            ("http://ntfy.example:8080", "tk_invented", "masto-rss")
        );
        assert!(!serde_json::to_string(&cfg).unwrap().contains("tk_invented"));
        let cfg = Config::load(with(&[
            "NTFY_URL=https://ntfy.example",
            "NTFY_TOKEN=tk_invented",
            "NTFY_TOPIC=feeds_2",
        ]))
        .unwrap();
        assert_eq!(cfg.ntfy_topic, "feeds_2");
        for (env, want) in [
            (
                &["NTFY_URL=https://ntfy.example"][..],
                "NTFY_URL and NTFY_TOKEN are both required for ntfy notifications",
            ),
            (
                &["NTFY_TOKEN=tk_invented"][..],
                "NTFY_URL and NTFY_TOKEN are both required for ntfy notifications",
            ),
            (
                &["NTFY_URL=ftp://ntfy.example", "NTFY_TOKEN=tk"][..],
                "NTFY_URL is not an http(s) URL: \"ftp://ntfy.example\"",
            ),
            (
                &[
                    "NTFY_URL=https://ntfy.example",
                    "NTFY_TOKEN=x",
                    "NTFY_TOPIC=a/b",
                ][..],
                "NTFY_TOPIC may only contain letters, digits, - and _ (at most 64): \"a/b\"",
            ),
        ] {
            assert_eq!(Config::load(with(env)).unwrap_err().problems, [want]);
        }
    }
}

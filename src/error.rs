//! Errors as the TypeScript version described them in the log: "Name: message (cause)". The names
//! (HttpError, MastodonError, TypeError and so on) are kept so that the log looks the same as
//! before.

use std::fmt;

/// An error with a name and, if there is one, the cause behind it.
#[derive(Clone, Debug, PartialEq)]
pub struct Error {
    pub name: &'static str,
    pub msg: String,
    pub cause: Option<String>,
    pub detail: Detail,
}

/// What some errors carry besides the text.
#[derive(Clone, Debug, PartialEq)]
pub enum Detail {
    None,
    /// A response that is neither 2xx nor 304. `retry_after` is in seconds.
    Http {
        status: u16,
        retry_after: Option<i64>,
    },
    /// An error from Mastodon. `reset_at` is when the rate limit window opens again (ms), on 429.
    Mastodon {
        status: u16,
        reset_at: Option<i64>,
    },
}

/// How a Mastodon error is handled.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MastodonKind {
    /// The token is not accepted.
    Auth,
    /// Mastodon says no for good.
    Rejected,
    /// Try again later.
    Transient,
}

impl Error {
    pub fn named(name: &'static str, msg: impl Into<String>) -> Error {
        Error {
            name,
            msg: msg.into(),
            cause: None,
            detail: Detail::None,
        }
    }

    /// `new Error(...)`.
    pub fn plain(msg: impl Into<String>) -> Error {
        Error::named("Error", msg)
    }

    pub fn with_cause(mut self, cause: impl Into<String>) -> Error {
        self.cause = Some(cause.into());
        self
    }

    /// A network error as fetch reported it in Node: TimeoutError on timeout, otherwise
    /// "TypeError: fetch failed" with the cause.
    pub fn fetch(err: &reqwest::Error) -> Error {
        if err.is_timeout() {
            return Error::named("TimeoutError", "The operation was aborted due to timeout");
        }
        Error::named("TypeError", "fetch failed").with_cause(cause_text(err))
    }

    pub fn http(status: u16, status_text: &str, retry_after: Option<i64>) -> Error {
        Error {
            detail: Detail::Http {
                status,
                retry_after,
            },
            ..Error::named(
                "HttpError",
                format!("HTTP {status} {status_text}").trim_end(),
            )
        }
    }

    pub fn mastodon(status: u16, msg: impl Into<String>, reset_at: Option<i64>) -> Error {
        Error {
            detail: Detail::Mastodon { status, reset_at },
            ..Error::named("MastodonError", msg)
        }
    }

    /// For a Mastodon error: how it is handled.
    pub fn mastodon_kind(&self) -> Option<MastodonKind> {
        let Detail::Mastodon { status, .. } = self.detail else {
            return None;
        };
        Some(match status {
            401 | 403 => MastodonKind::Auth,
            400..=499 if status != 429 && status != 408 => MastodonKind::Rejected,
            _ => MastodonKind::Transient,
        })
    }
}

/// The innermost reasons behind a reqwest error, without the URL that reqwest adds.
fn cause_text(err: &reqwest::Error) -> String {
    let mut parts = Vec::new();
    let mut source = std::error::Error::source(err);
    while let Some(e) = source {
        let text = e.to_string();
        if !parts.last().is_some_and(|p: &String| p.contains(&text)) {
            parts.push(text);
        }
        source = e.source();
    }
    if parts.is_empty() {
        return err.to_string();
    }
    parts.join(": ")
}

impl fmt::Display for Error {
    /// A short description for the log, with the cause if there is one.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.name, self.msg)?;
        match &self.cause {
            Some(c) if !c.is_empty() => write!(f, " ({c})"),
            _ => Ok(()),
        }
    }
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Error {
        Error::plain(e.to_string())
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Error {
        Error::plain(e.to_string())
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

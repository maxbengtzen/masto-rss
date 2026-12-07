//! Notifications via signal-cli-rest-api, to the number itself, and via ntfy, to a topic. Each
//! channel is on by itself: Signal if SIGNAL_API_URL and SIGNAL_NUMBER are set, ntfy if NTFY_URL
//! and NTFY_TOKEN are set. A notification must never bring anything down, and in dry run nothing
//! is sent.

use std::time::Duration;

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde_json::{Value, json};
use tokio::task::JoinSet;

use crate::error::{Error, Result};
use crate::js;
use crate::log::Logger;

/// ntfy's priority for problems that need attention; 0 is ntfy's default.
pub const HIGH: u8 = 4;

/// One notification. Signal only gets the text; ntfy also gets the priority, the tags (emoji
/// short codes) and the link opened when the notification is tapped.
#[derive(Clone, Debug, Default)]
pub struct Message {
    pub text: String,
    pub priority: u8,
    pub tags: Vec<&'static str>,
    pub click: String,
}

impl Message {
    pub fn new(text: impl Into<String>) -> Message {
        Message {
            text: text.into(),
            ..Message::default()
        }
    }

    pub fn high(mut self) -> Message {
        self.priority = HIGH;
        self
    }

    pub fn tag(mut self, tag: &'static str) -> Message {
        self.tags.push(tag);
        self
    }

    pub fn click(mut self, url: impl Into<String>) -> Message {
        self.click = url.into();
        self
    }
}

/// Where notifications go.
#[derive(Clone, Default)]
pub struct Settings {
    /// signal-cli-rest-api and the number it sends from and to.
    pub signal_url: String,
    pub signal_number: String,
    /// The ntfy server, an access token and the topic.
    pub ntfy_url: String,
    pub ntfy_token: String,
    pub ntfy_topic: String,
    pub dry_run: bool,
}

/// Sends notifications in the background.
pub struct Notifier {
    settings: Settings,
    http: reqwest::Client,
    log: Logger,
    tasks: std::sync::Mutex<JoinSet<()>>,
}

impl Notifier {
    pub fn new(settings: Settings, http: reqwest::Client, log: Logger) -> Notifier {
        Notifier {
            settings,
            http,
            log,
            tasks: std::sync::Mutex::new(JoinSet::new()),
        }
    }

    /// Sends the message without waiting for the response.
    pub fn send(&self, m: Message) {
        let s = &self.settings;
        let text = format!("masto-rss: {}", m.text);
        let signal = !s.signal_url.is_empty() && !s.signal_number.is_empty();
        let ntfy = !s.ntfy_url.is_empty() && !s.ntfy_token.is_empty();
        if !signal && !ntfy {
            return;
        }
        if s.dry_run {
            self.log.info(format!("[dry run] would notify: {text}"));
            return;
        }
        if signal {
            let body = json!({"message": text, "number": s.signal_number, "recipients": [s.signal_number]});
            self.background(
                "Signal",
                format!("{}/v2/send", s.signal_url),
                String::new(),
                body,
            );
        }
        if ntfy {
            // Published as JSON, so that the title and the text can hold any UTF-8.
            let mut body = json!({"topic": s.ntfy_topic, "title": "masto-rss", "message": m.text});
            if m.priority != 0 {
                body["priority"] = json!(m.priority);
            }
            if !m.tags.is_empty() {
                body["tags"] = json!(m.tags);
            }
            if !m.click.is_empty() {
                body["click"] = json!(m.click);
            }
            self.background(
                "ntfy",
                format!("{}/", s.ntfy_url),
                s.ntfy_token.clone(),
                body,
            );
        }
    }

    fn background(&self, channel: &'static str, url: String, token: String, body: Value) {
        let (http, log) = (self.http.clone(), self.log.clone());
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        // Finished tasks are cleared out as new ones start.
        while tasks.try_join_next().is_some() {}
        tasks.spawn(async move {
            if let Err(e) = post(&http, &url, &token, &body).await {
                log.info(format!("Could not send {channel} notification: {e}"));
            }
        });
    }

    /// Waits until all notifications have been sent (or given up).
    pub async fn wait(&self) {
        let mut tasks = std::mem::take(&mut *self.tasks.lock().unwrap_or_else(|e| e.into_inner()));
        while tasks.join_next().await.is_some() {}
    }
}

async fn post(http: &reqwest::Client, url: &str, token: &str, body: &Value) -> Result<()> {
    let mut req = http
        .post(url)
        .timeout(Duration::from_secs(30))
        .header(CONTENT_TYPE, "application/json")
        .body(body.to_string());
    if !token.is_empty() {
        req = req.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    let res = req.send().await.map_err(|e| Error::fetch(&e))?;
    let status = res.status().as_u16();
    if !(200..=299).contains(&status) {
        let b = res.bytes().await.unwrap_or_default();
        return Err(Error::plain(format!(
            "HTTP {status} {}",
            js::slice16(&String::from_utf8_lossy(&b), 0, 200)
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http;
    use crate::testutil::{FakeServer, Req, buffer_text, log_buffer, reply};
    use std::collections::HashMap;

    /// Both signal-cli-rest-api and ntfy. `ntfy_status` is what ntfy answers (0: 201).
    async fn fake(ntfy_status: u16) -> FakeServer {
        FakeServer::start(move |r| {
            if r.path == "/" && ntfy_status != 0 {
                return reply(ntfy_status, &[], r#"{"error":"forbidden"}"#);
            }
            reply(201, &[], "")
        })
        .await
    }

    fn by_path(reqs: Vec<Req>) -> HashMap<String, Req> {
        reqs.into_iter().map(|r| (r.path.clone(), r)).collect()
    }

    fn message() -> Message {
        Message::new("nyheter: the feed works again åäö <&>")
            .high()
            .tag("warning")
            .click("https://example.com/a?b=1&c=2")
    }

    fn ntfy_settings(url: &str) -> Settings {
        Settings {
            ntfy_url: url.into(),
            ntfy_token: "tk_invented".into(),
            ntfy_topic: "masto-rss".into(),
            ..Settings::default()
        }
    }

    #[tokio::test]
    async fn channels() {
        let cases: [(&str, bool, bool, &[&str]); 4] = [
            ("both", true, true, &["/", "/v2/send"]),
            ("only ntfy", false, true, &["/"]),
            ("only Signal", true, false, &["/v2/send"]),
            ("neither", false, false, &[]),
        ];
        for (name, signal, ntfy, want_paths) in cases {
            let srv = fake(0).await;
            let (log, buf) = log_buffer();
            let mut s = Settings::default();
            if signal {
                s.signal_url = srv.url.clone();
                s.signal_number = "+46700000000".into();
            }
            if ntfy {
                s = Settings {
                    signal_url: s.signal_url,
                    signal_number: s.signal_number,
                    ..ntfy_settings(&srv.url)
                };
            }
            let n = Notifier::new(s, http::client(), log);
            let m = message();
            n.send(m.clone());
            n.wait().await;
            let got = by_path(srv.requests());
            assert_eq!(got.len(), want_paths.len(), "{name}: {got:?}");
            for p in want_paths {
                assert!(got.contains_key(*p), "{name}: no request to {p}");
            }
            if let Some(r) = got.get("/v2/send") {
                let b = r.json();
                assert_eq!(r.header("Authorization"), "", "{name}: Signal");
                assert_eq!(b["message"], format!("masto-rss: {}", m.text), "{name}");
                assert_eq!(b["number"], "+46700000000", "{name}");
            }
            if let Some(r) = got.get("/") {
                let want = json!({"topic": "masto-rss", "title": "masto-rss", "message": m.text,
                    "priority": 4, "tags": ["warning"], "click": m.click});
                assert_eq!(r.header("Authorization"), "Bearer tk_invented", "{name}");
                assert_eq!(r.header("Content-Type"), "application/json", "{name}");
                assert_eq!(r.json(), want, "{name}");
                let raw = r.text();
                assert!(
                    raw.contains("åäö <&>") && raw.contains("?b=1&c=2"),
                    "{name}: ntfy body should not be escaped: {raw}"
                );
            }
            assert_eq!(buffer_text(&buf), "", "{name}: log");
        }
    }

    #[tokio::test]
    async fn ntfy_omits_empty_fields() {
        let srv = fake(0).await;
        let (log, _) = log_buffer();
        let n = Notifier::new(ntfy_settings(&srv.url), http::client(), log);
        n.send(Message::new("hello"));
        n.wait().await;
        let got = srv.requests();
        assert_eq!(got.len(), 1);
        assert_eq!(
            got[0].json(),
            json!({"topic": "masto-rss", "title": "masto-rss", "message": "hello"})
        );
    }

    #[tokio::test]
    async fn ntfy_failure_does_not_stop_signal() {
        let srv = fake(403).await;
        let (log, buf) = log_buffer();
        let s = Settings {
            signal_url: srv.url.clone(),
            signal_number: "+46700000000".into(),
            ..ntfy_settings(&srv.url)
        };
        let n = Notifier::new(s, http::client(), log);
        n.send(message());
        n.wait().await;
        assert_eq!(by_path(srv.requests()).len(), 2);
        let out = buffer_text(&buf);
        assert!(
            out.contains("Could not send ntfy notification: Error: HTTP 403")
                && !out.contains("Signal"),
            "log: {out}"
        );
        assert!(
            !out.contains("tk_invented"),
            "the token must not be logged: {out}"
        );
    }

    #[tokio::test]
    async fn unreachable() {
        let (log, buf) = log_buffer();
        let n = Notifier::new(ntfy_settings("http://127.0.0.1:1"), http::client(), log);
        n.send(message());
        n.wait().await;
        let out = buffer_text(&buf);
        assert!(
            out.contains("Could not send ntfy notification: TypeError: fetch failed")
                && !out.contains("tk_invented"),
            "log: {out}"
        );
    }

    #[tokio::test]
    async fn dry_run() {
        let srv = fake(0).await;
        let (log, buf) = log_buffer();
        let s = Settings {
            dry_run: true,
            ..ntfy_settings(&srv.url)
        };
        let n = Notifier::new(s, http::client(), log);
        n.send(Message::new("hello"));
        n.wait().await;
        assert!(srv.requests().is_empty());
        let out = buffer_text(&buf);
        assert!(
            out.contains("[dry run] would notify: masto-rss: hello"),
            "log: {out}"
        );
    }
}

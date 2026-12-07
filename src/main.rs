//! masto-rss reads RSS, Atom, RDF and JSON feeds and posts new items to Mastodon.
//! `masto-rss healthcheck` is Docker's health check: it succeeds if the main loop has written its
//! health file within the last three minutes.

mod app;
#[cfg(test)]
mod app_tests;
mod clock;
mod config;
mod deliver;
mod error;
mod feed;
mod format;
#[cfg(test)]
mod golden_tests;
mod http;
mod js;
mod log;
mod mastodon;
mod notify;
mod poll;
mod status;
mod store;
#[cfg(test)]
mod testutil;
mod weburl;

use std::time::SystemTime;

fn main() {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    if args.first().map(String::as_str) == Some("healthcheck") {
        std::process::exit(healthcheck(app::HEARTBEAT_FILE, SystemTime::now()));
    }
    let environ = std::env::vars_os()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let code = runtime.block_on(app::main(
        args,
        environ,
        log::Out::Stdout,
        log::Out::Stderr,
        app::Options::default(),
    ));
    std::process::exit(code);
}

/// Does the same as `find /tmp/masto-rss.alive -mmin -3` did: the file must exist and be younger
/// than three minutes, counted in whole seconds.
fn healthcheck(path: &str, now: SystemTime) -> i32 {
    let modified = match std::fs::metadata(path).and_then(|m| m.modified()) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("{path}: {e}");
            return 1;
        }
    };
    let secs = |t: SystemTime| {
        t.duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64)
    };
    let age = secs(now) - secs(modified);
    if age >= 180 {
        eprintln!("{path} was written {age} s ago; the main loop is stuck");
        return 1;
    }
    0
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn healthcheck_reads_the_age() {
        let dir = std::env::temp_dir().join(format!("masto-rss-hc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("alive");
        let path = file.to_str().unwrap();
        assert_eq!(healthcheck(path, SystemTime::now()), 1);
        std::fs::write(&file, b"").unwrap();
        assert_eq!(healthcheck(path, SystemTime::now()), 0);
        assert_eq!(
            healthcheck(path, SystemTime::now() + Duration::from_secs(200)),
            1
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

//! Log lines with the time in the container's time zone (TZ).

use std::io::Write;
#[cfg(test)]
use std::sync::{Arc, Mutex};

use crate::clock;

/// Where the lines go: stdout or stderr, or a buffer in tests.
#[derive(Clone)]
pub enum Out {
    Stdout,
    Stderr,
    #[cfg(test)]
    Buffer(Arc<Mutex<Vec<u8>>>),
}

/// Writes log lines.
#[derive(Clone)]
pub struct Logger {
    out: Out,
    pub debug: bool,
}

impl Logger {
    pub fn new(out: Out, debug: bool) -> Logger {
        Logger { out, debug }
    }

    /// Writes a line with a timestamp, like "2026-10-26 13:59:00 text".
    pub fn info(&self, text: impl AsRef<str>) {
        let line = format!(
            "{} {}\n",
            clock::format_local(clock::now_ms(), "%Y-%m-%d %H:%M:%S"),
            text.as_ref()
        );
        match &self.out {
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

    /// Only writes with LOG_LEVEL=debug.
    pub fn debug(&self, text: impl AsRef<str>) {
        if self.debug {
            self.info(text);
        }
    }
}

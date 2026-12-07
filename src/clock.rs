//! The clock and local time (TZ). The tests replace the time zone with Europe/Stockholm, as when
//! the golden files were recorded.

use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

use jiff::Timestamp;
use jiff::tz::TimeZone;

static LOCAL: RwLock<Option<TimeZone>> = RwLock::new(None);

/// The local time zone: TZ, otherwise UTC (the scratch image has no /etc/localtime).
pub fn local() -> TimeZone {
    if let Some(tz) = LOCAL.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
        return tz.clone();
    }
    let tz = TimeZone::system();
    *LOCAL.write().unwrap_or_else(|e| e.into_inner()) = Some(tz.clone());
    tz
}

/// Replaces the local time zone (tests).
#[cfg(test)]
pub fn set_local(tz: TimeZone) {
    *LOCAL.write().unwrap_or_else(|e| e.into_inner()) = Some(tz);
}

/// Now, in milliseconds since 1970.
pub fn now_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(e) => -(e.duration().as_millis() as i64),
    }
}

/// 400 Gregorian years, which repeat both the calendar and every daylight saving time rule.
const CYCLE_MS: i64 = 146_097 * 86_400_000;

/// The timestamp for `ms`, moved by whole 400-year cycles into the range jiff can represent.
fn timestamp(ms: i64) -> Timestamp {
    let min = Timestamp::MIN.as_millisecond() + CYCLE_MS;
    let max = Timestamp::MAX.as_millisecond() - CYCLE_MS;
    let mut ms = ms;
    if ms < min {
        ms += (min - ms + CYCLE_MS - 1) / CYCLE_MS * CYCLE_MS;
    } else if ms > max {
        ms -= (ms - max + CYCLE_MS - 1) / CYCLE_MS * CYCLE_MS;
    }
    Timestamp::from_millisecond(ms).unwrap_or(Timestamp::UNIX_EPOCH)
}

/// The local time zone's offset from UTC at the moment `ms`, in milliseconds.
pub fn local_offset_ms(ms: i64) -> i64 {
    local().to_offset(timestamp(ms)).seconds() as i64 * 1000
}

/// `ms` as local time in a strftime format.
pub fn format_local(ms: i64, format: &str) -> String {
    timestamp(ms)
        .to_zoned_datetime(local())
        .strftime(format)
        .to_string()
}

/// `ms` as UTC in ISO 8601 with milliseconds, like Date.prototype.toISOString.
pub fn iso_utc(ms: i64) -> String {
    timestamp(ms)
        .to_zoned_datetime(TimeZone::UTC)
        .strftime("%Y-%m-%dT%H:%M:%S.%3fZ")
        .to_string()
}

/// A random number in [0, 1), for jitter. Each call hashes a counter with a new random key.
pub fn random() -> f64 {
    use std::hash::{BuildHasher, RandomState};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let h = RandomState::new().hash_one(COUNTER.fetch_add(1, Ordering::Relaxed));
    (h >> 11) as f64 / (1u64 << 53) as f64
}

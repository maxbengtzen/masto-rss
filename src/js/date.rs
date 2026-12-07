//! Date.parse in V8 (Node): first the ES format (ISO 8601), then V8's forgiving legacy parser,
//! which handles RFC 822 and most things in between. Without a time zone, local time (TZ) applies,
//! except for an ISO date without a time of day, which is UTC.
//!
//! This is a translation of V8's dateparser-inl.h, so that feeds with odd dates are parsed the same
//! way as before.

use crate::clock;

const NONE: i64 = i32::MAX as i64;

/// Date.parse: milliseconds since 1970, or `None` where JavaScript returns NaN.
pub fn parse_date(s: &str) -> Option<i64> {
    let mut sc = Scanner {
        input: s.encode_utf16().collect(),
        pos: 0,
        next: Token::END,
    };
    sc.next = sc.scan();
    let mut day = DayComposer {
        comp: [0; 3],
        index: 0,
        named_month: NONE,
        iso: false,
    };
    let mut tm = TimeComposer {
        comp: [0; 4],
        index: 0,
        hour_offset: NONE,
    };
    let mut tz = TzComposer {
        sign: NONE,
        hour: NONE,
        minute: NONE,
    };

    let mut tok = parse_es5(&mut sc, &mut day, &mut tm, &mut tz);
    if tok.kind == Kind::Invalid {
        return None;
    }
    let mut has_read_number = day.index > 0;
    while tok.kind != Kind::End {
        if tok.kind == Kind::Number {
            has_read_number = true;
            let n = tok.value;
            if sc.skip_symbol(':') {
                if sc.skip_symbol(':') {
                    // n + "::"
                    if tm.index != 0 {
                        return None;
                    }
                    tm.add(n);
                    tm.add(0);
                } else {
                    // n + ":"
                    if !tm.add(n) {
                        return None;
                    }
                    if sc.peek().is_symbol('.') {
                        sc.next();
                    }
                }
            } else if sc.skip_symbol('.') && tm.is_expecting(n) {
                tm.add(n);
                if sc.peek().kind != Kind::Number {
                    return None;
                }
                let ms = read_milliseconds(sc.next());
                if ms < 0 {
                    return None;
                }
                tm.add_final(ms);
            } else if tz.is_expecting(n) {
                tz.minute = n;
            } else if tm.is_expecting(n) {
                tm.add_final(n);
                // A time of day must be followed by the end, whitespace, Z, + or -.
                let p = sc.peek();
                if p.kind != Kind::End && p.kind != Kind::Space && !p.is_keyword_z() && !p.is_sign()
                {
                    return None;
                }
            } else {
                if !day.add(n) {
                    return None;
                }
                sc.skip_symbol('-');
            }
        } else if tok.kind == Kind::Keyword {
            if tok.keyword == Keyword::AmPm && tm.index != 0 {
                tm.hour_offset = tok.value;
            } else if tok.keyword == Keyword::Month {
                day.named_month = tok.value;
                sc.skip_symbol('-');
            } else if tok.keyword == Keyword::Zone && has_read_number {
                tz.set(tok.value);
            } else {
                // Unknown words are fine before the first number, but not directly adjacent to it.
                if has_read_number || sc.peek().kind == Kind::Number {
                    return None;
                }
            }
        } else if tok.is_sign() && (tz.is_utc() || tm.index != 0) {
            // Time zone after UTC/GMT or after a time of day.
            tz.set_sign(tok.sign());
            let (mut n, mut length) = (0, 0);
            if sc.peek().kind == Kind::Number {
                let t = sc.next();
                (n, length) = (t.value, t.length);
            }
            has_read_number = true;
            if sc.peek().is_symbol(':') {
                tz.hour = n;
                tz.minute = NONE;
            } else if length == 1 || length == 2 {
                (tz.hour, tz.minute) = (n, 0);
            } else if length == 3 || length == 4 {
                (tz.hour, tz.minute) = (n / 100, n % 100);
            } else {
                return None;
            }
        } else if (tok.is_sign() || tok.is_symbol(')')) && has_read_number {
            return None;
        }
        tok = sc.next();
    }

    let (year, month, d) = day.write()?;
    let (hour, minute, second, ms) = tm.write()?;
    let (offset, local) = tz.write()?;
    make_date(year, month, d, hour, minute, second, ms, offset, local)
}

/// Milliseconds since 1970 like MakeDay/MakeTime/UTC in ECMAScript.
#[allow(clippy::too_many_arguments)]
fn make_date(
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    minute: i64,
    second: i64,
    ms: i64,
    offset: i64,
    local: bool,
) -> Option<i64> {
    // Months outside 0–11 and days outside the month roll over, as in JavaScript.
    let y = year + month / 12;
    let m = month % 12;
    let days = days_from_civil(y, m + 1, 1) + day - 1;
    // Overflow wraps, as with Go's int in the previous version (only for absurd years).
    let mut t = days
        .wrapping_mul(86_400_000)
        .wrapping_add(hour * 3_600_000 + minute * 60_000 + second * 1000 + ms);
    if local {
        if !(-200000..=300000).contains(&y) {
            return None;
        }
        t = local_to_utc(t);
    } else {
        t = t.wrapping_sub(offset * 1000);
    }
    if !(-8_640_000_000_000_000..=8_640_000_000_000_000).contains(&t) {
        return None;
    }
    Some(t)
}

/// Converts local time (ms computed as if it were UTC) to UTC, like V8 with ICU: a time that occurs
/// twice (when daylight saving time ends) becomes the first one, and a time that does not exist
/// (when it begins) uses the offset from before the change.
fn local_to_utc(local: i64) -> i64 {
    let offset = clock::local_offset_ms;
    const DAY: i64 = 86_400_000;
    let (before, after) = (offset(local - DAY), offset(local + DAY));
    let (c1, c2) = (local - before, local - after);
    let (ok1, ok2) = (offset(c1) == before, offset(c2) == after);
    if ok1 && ok2 {
        c1.min(c2)
    } else if ok2 {
        c2
    } else {
        c1
    }
}

/// The number of days from 1970-01-01 to the date (proleptic Gregorian calendar).
fn days_from_civil(mut y: i64, m: i64, d: i64) -> i64 {
    if m <= 2 {
        y -= 1;
    }
    let mut era = y / 400;
    if y < 0 && y % 400 != 0 {
        era = (y - 399) / 400;
    }
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn parse_es5(
    sc: &mut Scanner,
    day: &mut DayComposer,
    tm: &mut TimeComposer,
    tz: &mut TzComposer,
) -> Token {
    // Date: [('-'|'+')yy]yyyy[-MM[-DD]]
    if sc.peek().is_sign() {
        let sign = sc.next();
        if !sc.peek().is_fixed_number(6) {
            return sign;
        }
        let year = sc.next().value;
        if sign.sign() < 0 && year == 0 {
            return sign;
        }
        day.add(sign.sign() * year);
    } else if sc.peek().is_fixed_number(4) {
        day.add(sc.next().value);
    } else {
        return sc.next();
    }
    if sc.skip_symbol('-') {
        let p = sc.peek();
        if !p.is_fixed_number(2) || p.value < 1 || p.value > 12 {
            return sc.next();
        }
        day.add(sc.next().value);
        if sc.skip_symbol('-') {
            let p = sc.peek();
            if !p.is_fixed_number(2) || p.value < 1 || p.value > 31 {
                return sc.next();
            }
            day.add(sc.next().value);
        }
    }
    // Time of day: THH:mm[:ss[.sss]] and time zone Z or ±hh:mm.
    let p = sc.peek();
    if !(p.kind == Kind::Keyword && p.keyword == Keyword::TimeSep) {
        if p.kind != Kind::End {
            return sc.next();
        }
    } else {
        sc.next();
        let p = sc.peek();
        if !p.is_fixed_number(2) || p.value > 24 {
            return Token::INVALID;
        }
        let hour_is_24 = sc.peek().value == 24;
        tm.add(sc.next().value);
        if !sc.skip_symbol(':') {
            return Token::INVALID;
        }
        let p = sc.peek();
        if !p.is_fixed_number(2) || p.value > 59 || hour_is_24 && p.value > 0 {
            return Token::INVALID;
        }
        tm.add(sc.next().value);
        if sc.skip_symbol(':') {
            let p = sc.peek();
            if !p.is_fixed_number(2) || p.value > 59 || hour_is_24 && p.value > 0 {
                return Token::INVALID;
            }
            tm.add(sc.next().value);
            if sc.skip_symbol('.') {
                let p = sc.peek();
                if p.kind != Kind::Number || hour_is_24 && p.value > 0 {
                    return Token::INVALID;
                }
                tm.add(read_milliseconds(sc.next()));
            }
        }
        if sc.peek().is_keyword_z() {
            sc.next();
            tz.set(0);
        } else if sc.peek().is_symbol('+') || sc.peek().is_symbol('-') {
            tz.set_sign(sc.next().sign());
            if sc.peek().is_fixed_number(4) {
                let hm = sc.next().value;
                let (hour, minute) = (hm / 100, hm % 100);
                if hour > 23 || minute > 59 {
                    return Token::INVALID;
                }
                (tz.hour, tz.minute) = (hour, minute);
            } else {
                let p = sc.peek();
                if !p.is_fixed_number(2) || p.value > 23 {
                    return Token::INVALID;
                }
                tz.hour = sc.next().value;
                if !sc.skip_symbol(':') {
                    return Token::INVALID;
                }
                let p = sc.peek();
                if !p.is_fixed_number(2) || p.value > 59 {
                    return Token::INVALID;
                }
                tz.minute = sc.next().value;
            }
        }
        if sc.peek().kind != Kind::End {
            return Token::INVALID;
        }
    }
    // An ISO date without time of day and time zone is UTC; with a time of day, it is local time.
    if tz.hour == NONE && tm.index == 0 {
        tz.set(0);
    }
    day.iso = true;
    Token::END
}

fn read_milliseconds(t: Token) -> i64 {
    let (mut n, mut length) = (t.value, t.length);
    if length == 1 {
        n *= 100;
    } else if length == 2 {
        n *= 10;
    } else if length > 3 {
        if length > 9 {
            length = 9;
        }
        let mut factor = 1;
        while length > 3 {
            factor *= 10;
            length -= 1;
        }
        n /= factor;
    }
    n
}

struct DayComposer {
    comp: [i64; 3],
    index: usize,
    named_month: i64,
    iso: bool,
}

fn is_day(n: i64) -> bool {
    (1..=31).contains(&n)
}

impl DayComposer {
    fn add(&mut self, n: i64) -> bool {
        if self.index == self.comp.len() {
            return false;
        }
        self.comp[self.index] = n;
        self.index += 1;
        true
    }

    fn write(&mut self) -> Option<(i64, i64, i64)> {
        if self.index < 1 {
            return None;
        }
        while self.index < self.comp.len() {
            self.comp[self.index] = 1;
            self.index += 1;
        }
        let (mut year, month, day);
        if self.named_month == NONE {
            if self.iso || !is_day(self.comp[0]) {
                (year, month, day) = (self.comp[0], self.comp[1], self.comp[2]);
            } else {
                (month, day, year) = (self.comp[0], self.comp[1], self.comp[2]);
            }
        } else {
            month = self.named_month;
            if !is_day(self.comp[0]) {
                (year, day) = (self.comp[0], self.comp[1]);
            } else {
                (day, year) = (self.comp[0], self.comp[1]);
            }
        }
        if !self.iso {
            if (0..=49).contains(&year) {
                year += 2000;
            } else if (50..=99).contains(&year) {
                year += 1900;
            }
        }
        if !(1..=12).contains(&month) || !is_day(day) {
            return None;
        }
        Some((year, month - 1, day))
    }
}

struct TimeComposer {
    comp: [i64; 4],
    index: usize,
    hour_offset: i64,
}

impl TimeComposer {
    fn add(&mut self, n: i64) -> bool {
        if self.index == self.comp.len() {
            return false;
        }
        self.comp[self.index] = n;
        self.index += 1;
        true
    }

    fn add_final(&mut self, n: i64) -> bool {
        if !self.add(n) {
            return false;
        }
        while self.index < self.comp.len() {
            self.comp[self.index] = 0;
            self.index += 1;
        }
        true
    }

    fn is_expecting(&self, n: i64) -> bool {
        self.index == 1 && (0..=59).contains(&n)
            || self.index == 2 && (0..=59).contains(&n)
            || self.index == 3 && (0..=999).contains(&n)
    }

    fn write(&mut self) -> Option<(i64, i64, i64, i64)> {
        while self.index < self.comp.len() {
            self.comp[self.index] = 0;
            self.index += 1;
        }
        let [mut hour, minute, second, ms] = self.comp;
        if self.hour_offset != NONE {
            if !(0..=12).contains(&hour) {
                return None;
            }
            hour = hour % 12 + self.hour_offset;
        }
        if !(0..=23).contains(&hour)
            || !(0..=59).contains(&minute)
            || !(0..=59).contains(&second)
            || !(0..=999).contains(&ms)
        {
            // Hour 24 is only allowed if the rest is zero.
            if hour != 24 || minute != 0 || second != 0 || ms != 0 {
                return None;
            }
        }
        Some((hour, minute, second, ms))
    }
}

struct TzComposer {
    sign: i64,
    hour: i64,
    minute: i64,
}

impl TzComposer {
    fn set(&mut self, hours: i64) {
        self.sign = if hours < 0 { -1 } else { 1 };
        self.hour = hours * self.sign;
        self.minute = 0;
    }

    fn set_sign(&mut self, sign: i64) {
        self.sign = if sign < 0 { -1 } else { 1 };
    }

    fn is_expecting(&self, n: i64) -> bool {
        self.hour != NONE && self.minute == NONE && (0..=59).contains(&n)
    }

    fn is_utc(&self) -> bool {
        self.hour == 0 && self.minute == 0
    }

    /// The offset in seconds, and true if no time zone was given (local time).
    fn write(&mut self) -> Option<(i64, bool)> {
        if self.sign == NONE {
            return Some((0, true));
        }
        if self.hour == NONE {
            self.hour = 0;
        }
        if self.minute == NONE {
            self.minute = 0;
        }
        let mut total = self.hour * 3600 + self.minute * 60;
        if total > (i32::MAX >> 1) as i64 {
            return None;
        }
        if self.sign < 0 {
            total = -total;
        }
        Some((total, false))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Invalid,
    Unknown,
    Number,
    Symbol,
    Space,
    Keyword,
    End,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Keyword {
    Invalid,
    Month,
    TimeSep,
    AmPm,
    Zone,
}

#[derive(Clone, Copy, Debug)]
struct Token {
    kind: Kind,
    keyword: Keyword,
    /// The number, the character (for symbols) or the keyword's value.
    value: i64,
    length: usize,
}

impl Token {
    const END: Token = Token::of(Kind::End);
    const INVALID: Token = Token::of(Kind::Invalid);

    const fn of(kind: Kind) -> Token {
        Token {
            kind,
            keyword: Keyword::Invalid,
            value: 0,
            length: 0,
        }
    }

    fn is_symbol(&self, c: char) -> bool {
        self.kind == Kind::Symbol && self.value == c as i64
    }

    fn is_sign(&self) -> bool {
        self.kind == Kind::Symbol && (self.value == '+' as i64 || self.value == '-' as i64)
    }

    /// 1 for + and -1 for -.
    fn sign(&self) -> i64 {
        if self.value == '-' as i64 { -1 } else { 1 }
    }

    fn is_fixed_number(&self, n: usize) -> bool {
        self.kind == Kind::Number && self.length == n
    }

    fn is_keyword_z(&self) -> bool {
        self.kind == Kind::Keyword
            && self.keyword == Keyword::Zone
            && self.length == 1
            && self.value == 0
    }
}

const KEYWORDS: &[(&str, Keyword, i64)] = &[
    ("jan", Keyword::Month, 1),
    ("feb", Keyword::Month, 2),
    ("mar", Keyword::Month, 3),
    ("apr", Keyword::Month, 4),
    ("may", Keyword::Month, 5),
    ("jun", Keyword::Month, 6),
    ("jul", Keyword::Month, 7),
    ("aug", Keyword::Month, 8),
    ("sep", Keyword::Month, 9),
    ("oct", Keyword::Month, 10),
    ("nov", Keyword::Month, 11),
    ("dec", Keyword::Month, 12),
    ("am", Keyword::AmPm, 0),
    ("pm", Keyword::AmPm, 12),
    ("ut", Keyword::Zone, 0),
    ("utc", Keyword::Zone, 0),
    ("z", Keyword::Zone, 0),
    ("gmt", Keyword::Zone, 0),
    ("cdt", Keyword::Zone, -5),
    ("cst", Keyword::Zone, -6),
    ("edt", Keyword::Zone, -4),
    ("est", Keyword::Zone, -5),
    ("mdt", Keyword::Zone, -6),
    ("mst", Keyword::Zone, -7),
    ("pdt", Keyword::Zone, -7),
    ("pst", Keyword::Zone, -8),
    ("t", Keyword::TimeSep, 0),
];

struct Scanner {
    input: Vec<u16>,
    pos: usize,
    next: Token,
}

fn is_space16(c: u16) -> bool {
    char::from_u32(c as u32).is_some_and(super::is_space)
}

impl Scanner {
    fn peek(&self) -> Token {
        self.next
    }

    fn next(&mut self) -> Token {
        let t = self.next;
        self.next = self.scan();
        t
    }

    fn skip_symbol(&mut self, c: char) -> bool {
        if self.next.is_symbol(c) {
            self.next();
            return true;
        }
        false
    }

    fn ch(&self) -> u16 {
        self.input.get(self.pos).copied().unwrap_or(0)
    }

    fn at_end(&self) -> bool {
        self.pos >= self.input.len()
    }

    fn scan(&mut self) -> Token {
        let start = self.pos;
        if self.at_end() {
            return Token::END;
        }
        let c = self.ch();
        if (b'0' as u16..=b'9' as u16).contains(&c) {
            // At most nine digits count; leading zeros don't count but show in the length.
            let (mut n, mut digits) = (0i64, 0);
            while self.ch() == b'0' as u16 && !self.at_end() {
                self.pos += 1;
            }
            while !self.at_end() && (b'0' as u16..=b'9' as u16).contains(&self.ch()) {
                if digits < 9 {
                    n = n * 10 + (self.ch() - b'0' as u16) as i64;
                }
                digits += 1;
                self.pos += 1;
            }
            return Token {
                kind: Kind::Number,
                keyword: Keyword::Invalid,
                value: n,
                length: self.pos - start,
            };
        }
        if c == b':' as u16
            || c == b'.' as u16
            || c == b')' as u16
            || c == b'-' as u16
            || c == b'+' as u16
        {
            self.pos += 1;
            return Token {
                kind: Kind::Symbol,
                keyword: Keyword::Invalid,
                value: c as i64,
                length: 1,
            };
        }
        if c >= b'A' as u16 && !is_space16(c) {
            let mut prefix = [0u16; 3];
            let mut length = 0;
            while !self.at_end() && self.ch() >= b'A' as u16 && !is_space16(self.ch()) {
                if length < 3 {
                    prefix[length] = self.ch() | 0x20;
                }
                length += 1;
                self.pos += 1;
            }
            for &(word, keyword, value) in KEYWORDS {
                let w = word.as_bytes();
                let mut j = 0;
                while j < 3
                    && (j < w.len() && prefix[j] == w[j] as u16 || j >= w.len() && prefix[j] == 0)
                {
                    j += 1;
                }
                if j == 3 && (length <= 3 || keyword == Keyword::Month) {
                    return Token {
                        kind: Kind::Keyword,
                        keyword,
                        value,
                        length,
                    };
                }
            }
            return Token {
                kind: Kind::Keyword,
                keyword: Keyword::Invalid,
                value: 0,
                length,
            };
        }
        if is_space16(c) {
            while !self.at_end() && is_space16(self.ch()) {
                self.pos += 1;
            }
            return Token {
                kind: Kind::Space,
                keyword: Keyword::Invalid,
                value: 0,
                length: self.pos - start,
            };
        }
        if c == b'(' as u16 {
            // Parentheses are skipped, with nesting.
            let mut balance = 0;
            loop {
                match self.ch() {
                    0x29 => balance -= 1,
                    0x28 => balance += 1,
                    _ => {}
                }
                self.pos += 1;
                if balance <= 0 || self.at_end() {
                    break;
                }
            }
            return Token::of(Kind::Unknown);
        }
        self.pos += 1;
        Token::of(Kind::Unknown)
    }
}

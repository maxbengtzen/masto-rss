//! URLSearchParams (application/x-www-form-urlencoded) and UTF-8 decoding as in the WHATWG
//! Encoding Standard.

use super::{HEX_UPPER, percent_decode};

/// A name and a value from a query.
#[derive(Clone, Debug, PartialEq)]
pub struct Param {
    pub name: String,
    pub value: String,
}

/// Parses a query like URLSearchParams: `+` is a space, %XX is decoded and invalid UTF-8 becomes
/// replacement characters.
pub fn parse_query(query: &str) -> Vec<Param> {
    query
        .split('&')
        .filter(|seq| !seq.is_empty())
        .map(|seq| {
            let (name, value) = seq.split_once('=').unwrap_or((seq, ""));
            Param {
                name: decode_form(name),
                value: decode_form(value),
            }
        })
        .collect()
}

fn decode_form(s: &str) -> String {
    decode_utf8(&percent_decode(&s.replace('+', " ")))
}

/// Serializes the parameters the way URLSearchParams does.
pub fn encode_query(params: &[Param]) -> String {
    let mut b = String::new();
    for (i, p) in params.iter().enumerate() {
        if i > 0 {
            b.push('&');
        }
        encode_form(&mut b, &p.name);
        b.push('=');
        encode_form(&mut b, &p.value);
    }
    b
}

fn encode_form(b: &mut String, s: &str) {
    for &c in s.as_bytes() {
        if c == b' ' {
            b.push('+');
        } else if c.is_ascii_alphanumeric() || matches!(c, b'*' | b'-' | b'.' | b'_') {
            b.push(c as char);
        } else {
            b.push('%');
            b.push(HEX_UPPER[(c >> 4) as usize] as char);
            b.push(HEX_UPPER[(c & 15) as usize] as char);
        }
    }
}

/// Decodes UTF-8 like the WHATWG Encoding Standard: each invalid sequence becomes a replacement
/// character, and a truncated sequence counts as one sequence (not one per byte).
pub fn decode_utf8(b: &[u8]) -> String {
    let mut out = String::with_capacity(b.len());
    let (mut needed, mut seen) = (0, 0);
    let mut cp: u32 = 0;
    let (mut lower, mut upper) = (0x80u8, 0xBFu8);
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        i += 1;
        if needed == 0 {
            match c {
                0..=0x7F => out.push(c as char),
                0xC2..=0xDF => (needed, cp) = (1, (c & 0x1F) as u32),
                0xE0..=0xEF => {
                    if c == 0xE0 {
                        lower = 0xA0;
                    }
                    if c == 0xED {
                        upper = 0x9F;
                    }
                    (needed, cp) = (2, (c & 0xF) as u32);
                }
                0xF0..=0xF4 => {
                    if c == 0xF0 {
                        lower = 0x90;
                    }
                    if c == 0xF4 {
                        upper = 0x8F;
                    }
                    (needed, cp) = (3, (c & 0x7) as u32);
                }
                _ => out.push('\u{FFFD}'),
            }
            continue;
        }
        if c < lower || c > upper {
            (needed, seen, cp) = (0, 0, 0);
            (lower, upper) = (0x80, 0xBF);
            out.push('\u{FFFD}');
            i -= 1; // the byte is read again
            continue;
        }
        (lower, upper) = (0x80, 0xBF);
        cp = cp << 6 | (c & 0x3F) as u32;
        seen += 1;
        if seen == needed {
            out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
            (needed, seen, cp) = (0, 0, 0);
        }
    }
    if needed != 0 {
        out.push('\u{FFFD}');
    }
    out
}

//! The host: IPv6 in square brackets, an opaque host for schemes that aren't special, and
//! otherwise a domain name (with IDN as Punycode) or an IPv4 address.

use super::{Invalid, in_c0_control_set, percent_decode, percent_encode_string};

pub(super) fn parse_host(input: &str, not_special: bool) -> Result<String, Invalid> {
    if let Some(rest) = input.strip_prefix('[') {
        let inner = rest.strip_suffix(']').ok_or(Invalid)?;
        let addr = parse_ipv6(inner).ok_or(Invalid)?;
        return Ok(format!("[{}]", serialize_ipv6(addr)));
    }
    if not_special {
        if input.chars().any(is_forbidden_host) {
            return Err(Invalid);
        }
        return Ok(percent_encode_string(input, in_c0_control_set));
    }
    let domain = to_valid_utf8(&percent_decode(input));
    let ascii = domain_to_ascii(&domain).ok_or(Invalid)?;
    if ascii
        .chars()
        .any(|r| is_forbidden_host(r) || r < '\u{20}' || r == '%' || r == '\u{7F}')
    {
        return Err(Invalid);
    }
    if ends_in_number(&ascii) {
        return parse_ipv4(&ascii).map(serialize_ipv4).ok_or(Invalid);
    }
    Ok(ascii)
}

/// The width of the UTF-8 sequence at the start of `b`, or 1 if it is invalid (like Go's
/// utf8.DecodeRune).
pub(crate) fn utf8_width(b: &[u8]) -> (Option<char>, usize) {
    let n = match b.first() {
        None => return (None, 0),
        Some(0..=0x7F) => return (Some(b[0] as char), 1),
        Some(0xC2..=0xDF) => 2,
        Some(0xE0..=0xEF) => 3,
        Some(0xF0..=0xF4) => 4,
        _ => return (None, 1),
    };
    match b.get(..n).and_then(|s| std::str::from_utf8(s).ok()) {
        Some(s) => (s.chars().next(), n),
        None => (None, 1),
    }
}

/// Go's strings.ToValidUTF8(s, "�"): every run of invalid bytes becomes one replacement
/// character.
fn to_valid_utf8(b: &[u8]) -> String {
    let mut out = String::with_capacity(b.len());
    let mut invalid = false;
    let mut i = 0;
    while i < b.len() {
        let (c, width) = utf8_width(&b[i..]);
        match c {
            Some(c) => {
                invalid = false;
                out.push(c);
            }
            None => {
                if !invalid {
                    invalid = true;
                    out.push('\u{FFFD}');
                }
            }
        }
        i += width;
    }
    out
}

fn is_forbidden_host(r: char) -> bool {
    matches!(
        r,
        '\0' | '\t'
            | '\n'
            | '\r'
            | ' '
            | '#'
            | '/'
            | ':'
            | '<'
            | '>'
            | '?'
            | '@'
            | '['
            | '\\'
            | ']'
            | '^'
            | '|'
    )
}

/// A character's simple lowercase mapping (one character, like Go's unicode.ToLower).
fn simple_lower(c: char) -> char {
    if c == '\u{130}' {
        return 'i';
    }
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(l), None) => l,
        _ => c,
    }
}

/// Lowercases the domain and turns every label with non-ASCII characters into Punycode (xn--). It
/// is a simplification of UTS #46: normalization (NFC) and the less common character mappings are
/// not done.
fn domain_to_ascii(domain: &str) -> Option<String> {
    let mapped: String = domain
        .chars()
        .filter_map(|r| match r {
            '\u{3002}' | '\u{FF0E}' | '\u{FF61}' => Some('.'), // full stops in other scripts
            '\u{AD}' | '\u{200B}' | '\u{2060}' | '\u{FEFF}' => None, // removed by UTS #46
            _ => Some(simple_lower(r)),
        })
        .collect();
    let mut labels = Vec::new();
    for label in mapped.split('.') {
        if label.is_ascii() {
            labels.push(label.to_string());
        } else {
            labels.push(format!("xn--{}", punycode(label)));
        }
    }
    let out = labels.join(".");
    if out.is_empty() { None } else { Some(out) }
}

/// Encodes a label according to RFC 3492.
fn punycode(s: &str) -> String {
    const BASE: i64 = 36;
    const TMIN: i64 = 1;
    const TMAX: i64 = 26;
    const SKEW: i64 = 38;
    const DAMP: i64 = 700;
    let runes: Vec<i64> = s.chars().map(|c| c as i64).collect();
    let mut out: Vec<u8> = runes
        .iter()
        .filter(|&&r| r < 0x80)
        .map(|&r| r as u8)
        .collect();
    let b = out.len();
    let mut h = b;
    if b > 0 {
        out.push(b'-');
    }
    let digit = |d: i64| -> u8 {
        if d < 26 {
            b'a' + d as u8
        } else {
            b'0' + (d - 26) as u8
        }
    };
    let adapt = |mut delta: i64, num_points: i64, first: bool| -> i64 {
        delta /= if first { DAMP } else { 2 };
        delta += delta / num_points;
        let mut k = 0;
        while delta > ((BASE - TMIN) * TMAX) / 2 {
            delta /= BASE - TMIN;
            k += BASE;
        }
        k + (BASE - TMIN + 1) * delta / (delta + SKEW)
    };
    let (mut n, mut delta, mut bias) = (128i64, 0i64, 72i64);
    while h < runes.len() {
        let m = runes
            .iter()
            .copied()
            .filter(|&r| r >= n)
            .min()
            .unwrap_or(0x110000);
        delta += (m - n) * (h as i64 + 1);
        n = m;
        for &r in &runes {
            if r < n {
                delta += 1;
            }
            if r == n {
                let mut q = delta;
                let mut k = BASE;
                loop {
                    let t = (k - bias).clamp(TMIN, TMAX);
                    if q < t {
                        break;
                    }
                    out.push(digit(t + (q - t) % (BASE - t)));
                    q = (q - t) / (BASE - t);
                    k += BASE;
                }
                out.push(digit(q));
                bias = adapt(delta, h as i64 + 1, h == b);
                delta = 0;
                h += 1;
            }
        }
        delta += 1;
        n += 1;
    }
    String::from_utf8(out).unwrap_or_default()
}

fn ends_in_number(s: &str) -> bool {
    let mut parts: Vec<&str> = s.split('.').collect();
    if parts.last() == Some(&"") {
        if parts.len() == 1 {
            return false;
        }
        parts.pop();
    }
    let last = parts[parts.len() - 1];
    if !last.is_empty() && last.bytes().all(|c| c.is_ascii_digit()) {
        return true;
    }
    parse_ipv4_number(last).is_some()
}

fn parse_ipv4_number(s: &str) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    let (digits, radix) = if s.len() >= 2 && (s.starts_with("0x") || s.starts_with("0X")) {
        (&s[2..], 16)
    } else if s.len() >= 2 && s.starts_with('0') {
        (&s[1..], 8)
    } else {
        (s, 10)
    };
    if digits.is_empty() {
        return Some(0);
    }
    if !digits.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    // Numbers that are too large count as too large, not as errors.
    Some(u64::from_str_radix(digits, radix).unwrap_or(1 << 40))
}

fn parse_ipv4(s: &str) -> Option<u32> {
    let mut parts: Vec<&str> = s.split('.').collect();
    if parts.last() == Some(&"") && parts.len() > 1 {
        parts.pop();
    }
    if parts.len() > 4 {
        return None;
    }
    let nums: Vec<u64> = parts
        .iter()
        .map(|p| parse_ipv4_number(p))
        .collect::<Option<_>>()?;
    let (last, init) = nums.split_last()?;
    if init.iter().any(|&v| v > 255) {
        return None;
    }
    if *last >= 1u64 << (8 * (5 - nums.len())) {
        return None;
    }
    let mut ipv4 = *last;
    for (i, &v) in init.iter().enumerate() {
        ipv4 += v << (8 * (3 - i));
    }
    Some(ipv4 as u32)
}

fn serialize_ipv4(v: u32) -> String {
    format!("{}.{}.{}.{}", v >> 24, v >> 16 & 255, v >> 8 & 255, v & 255)
}

fn parse_ipv6(s: &str) -> Option<[u16; 8]> {
    let mut addr = [0u16; 8];
    let input: Vec<char> = s.chars().collect();
    let at = |i: usize| input.get(i).copied();
    let (mut piece, mut compress, mut p) = (0usize, None::<usize>, 0usize);
    if at(p) == Some(':') {
        if at(p + 1) != Some(':') {
            return None;
        }
        p += 2;
        piece += 1;
        compress = Some(piece);
    }
    while at(p).is_some() {
        if piece == 8 {
            return None;
        }
        if at(p) == Some(':') {
            if compress.is_some() {
                return None;
            }
            p += 1;
            piece += 1;
            compress = Some(piece);
            continue;
        }
        let (mut value, mut length) = (0u32, 0usize);
        while length < 4
            && let Some(d) = at(p).and_then(|c| c.to_digit(16))
        {
            value = value * 16 + d;
            p += 1;
            length += 1;
        }
        if at(p) == Some('.') {
            if length == 0 {
                return None;
            }
            p -= length;
            if piece > 6 {
                return None;
            }
            let mut seen = 0;
            while at(p).is_some() {
                let mut ipv4: i32 = -1;
                if seen > 0 {
                    if at(p) == Some('.') && seen < 4 {
                        p += 1;
                    } else {
                        return None;
                    }
                }
                if !at(p).is_some_and(|c| c.is_ascii_digit()) {
                    return None;
                }
                while let Some(d) = at(p).filter(char::is_ascii_digit) {
                    let n = d as i32 - '0' as i32;
                    if ipv4 == -1 {
                        ipv4 = n;
                    } else if ipv4 == 0 {
                        return None;
                    } else {
                        ipv4 = ipv4 * 10 + n;
                    }
                    if ipv4 > 255 {
                        return None;
                    }
                    p += 1;
                }
                addr[piece] = addr[piece].wrapping_mul(0x100).wrapping_add(ipv4 as u16);
                seen += 1;
                if seen == 2 || seen == 4 {
                    piece += 1;
                }
            }
            if seen != 4 {
                return None;
            }
            break;
        } else if at(p) == Some(':') {
            p += 1;
            at(p)?;
        } else if at(p).is_some() {
            return None;
        }
        addr[piece] = value as u16;
        piece += 1;
    }
    if let Some(compress) = compress {
        let mut swaps = piece - compress;
        piece = 7;
        while piece != 0 && swaps > 0 {
            addr.swap(piece, compress + swaps - 1);
            piece -= 1;
            swaps -= 1;
        }
    } else if piece != 8 {
        return None;
    }
    Some(addr)
}

fn serialize_ipv6(addr: [u16; 8]) -> String {
    // The longest run of at least two zeros is written as ::.
    let (mut best, mut best_len) = (None, 1);
    let mut i = 0;
    while i < 8 {
        if addr[i] != 0 {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < 8 && addr[j] == 0 {
            j += 1;
        }
        if j - i > best_len {
            (best, best_len) = (Some(i), j - i);
        }
        i = j;
    }
    let mut b = String::new();
    let mut ignore0 = false;
    for (i, &v) in addr.iter().enumerate() {
        if ignore0 && v == 0 {
            continue;
        }
        ignore0 = false;
        if best == Some(i) {
            b.push_str(if i == 0 { "::" } else { ":" });
            ignore0 = true;
            continue;
        }
        b.push_str(&format!("{v:x}"));
        if i != 7 {
            b.push(':');
        }
    }
    b
}

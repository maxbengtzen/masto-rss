//! The parts of JavaScript's semantics that the TypeScript version relied on, so that this version
//! produces the same text: trim(), \s in regular expressions, String(number), encodeURIComponent,
//! slice() on UTF-16 units and Date.parse (in `date`).

mod date;

pub use date::parse_date;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

/// JavaScript whitespace: WhiteSpace and LineTerminator, the same as \s and trim().
pub fn is_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{B}' | '\u{C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// The same characters as a regular expression class body, for `regex` patterns.
pub const SPACE_CLASS: &str = r"\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}";

/// String.prototype.trim.
pub fn trim(s: &str) -> &str {
    s.trim_matches(is_space)
}

/// String.prototype.trimEnd.
pub fn trim_end(s: &str) -> &str {
    s.trim_end_matches(is_space)
}

/// s.replace(/\s+/g, " ").
pub fn collapse_space(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_space = false;
    for c in s.chars() {
        if is_space(c) {
            if !in_space {
                out.push(' ');
            }
            in_space = true;
            continue;
        }
        in_space = false;
        out.push(c);
    }
    out
}

/// s.slice(start, end) counted in UTF-16 units, as in JavaScript. A surrogate pair that is split
/// becomes a replacement character (JavaScript would keep a lone surrogate, which cannot be written
/// in UTF-8).
pub fn slice16(s: &str, start: usize, end: usize) -> String {
    if start == 0 && s.chars().count() <= end / 2 {
        return s.to_string(); // fast path: fits regardless
    }
    let units: Vec<u16> = s.encode_utf16().collect();
    let end = end.min(units.len());
    if start > end {
        return String::new();
    }
    String::from_utf16_lossy(&units[start..end])
}

/// String(n) for a number.
pub fn format_number(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if f == 0.0 {
        return "0".into();
    }
    let abs = f.abs();
    if !(1e-6..1e21).contains(&abs) {
        // Exponential form as in JavaScript: 1.5e+21, 1e-7.
        let s = format!("{f:e}");
        let (mant, exp) = s.split_once('e').unwrap_or((&s, "0"));
        return match exp.strip_prefix('-') {
            Some(digits) => format!("{mant}e-{digits}"),
            None => format!("{mant}e+{exp}"),
        };
    }
    format!("{f}")
}

/// What encodeURIComponent leaves as is: ASCII letters, digits and `-_.!~*'()`.
const URI_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

/// JavaScript's encodeURIComponent.
pub fn encode_uri_component(s: &str) -> String {
    utf8_percent_encode(s, URI_COMPONENT).to_string()
}

/// Compares two strings the way JavaScript's < does: by UTF-16 units, not by bytes.
pub fn less(a: &str, b: &str) -> bool {
    a.encode_utf16().lt(b.encode_utf16())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        for (f, want) in [
            (0.0, "0"),
            (1.0, "1"),
            (-2.5, "-2.5"),
            (0.1, "0.1"),
            (1e21, "1e+21"),
            (1.5e21, "1.5e+21"),
            (1e-7, "1e-7"),
            (123456789012345680000.0, "123456789012345680000"),
            (f64::INFINITY, "Infinity"),
            (f64::NEG_INFINITY, "-Infinity"),
            (f64::NAN, "NaN"),
            (2147483647.0, "2147483647"),
        ] {
            assert_eq!(format_number(f), want, "{f}");
        }
    }

    #[test]
    fn slices_and_order() {
        assert_eq!(slice16("abc", 0, 2), "ab");
        assert_eq!(slice16("a😀b", 0, 2), "a\u{FFFD}");
        assert_eq!(slice16("a😀b", 0, 3), "a😀");
        assert_eq!(slice16("ab", 3, 5), "");
        assert!(!less("\u{FFFF}", "😀"));
        assert!(less("😀", "\u{FFFF}"));
        assert!(less("B", "a"));
        assert_eq!(encode_uri_component("å b/~"), "%C3%A5%20b%2F~");
        assert_eq!(trim("\u{FEFF} x\u{3000}"), "x");
        assert_eq!(collapse_space("a \n\t b"), "a b");
    }
}

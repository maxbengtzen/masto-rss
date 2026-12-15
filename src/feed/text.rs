//! How a field is read (feedsmith's parseString), HTML as text, and links as keys.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;
use url::form_urlencoded;

use super::entities::{ENTITY, ENTITY2};
use crate::{js, weburl};

// --- How feedsmith reads a field ------------------------------------------------------------

/// feedsmith's parseString: comments removed, CDATA as is, HTML entities outside CDATA decoded
/// (only if there is an & followed by a ;), and surrounding whitespace trimmed.
pub fn parse_string(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    js::trim(&decode_with_cdata(&strip_comments(s))).to_string()
}

fn has_entities(s: &str) -> bool {
    s.find('&').is_some_and(|amp| s[amp..].contains(';'))
}

fn decode_html(s: &str) -> String {
    if has_entities(s) {
        unescape_html(s)
    } else {
        s.to_string()
    }
}

fn strip_comments(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("<!--") {
        let Some(end) = rest[i + 4..].find("-->") else {
            return s.to_string(); // a comment that never ends: everything is left as is
        };
        out.push_str(&rest[..i]);
        rest = &rest[i + 4 + end + 3..];
    }
    out.push_str(rest);
    out
}

fn decode_with_cdata(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("<![CDATA[") {
        let Some(end) = rest[i + 9..].find("]]>") else {
            return decode_html(s);
        };
        out.push_str(&decode_html(&rest[..i]));
        out.push_str(&rest[i + 9..i + 9 + end]);
        rest = &rest[i + 9 + end + 3..];
    }
    out.push_str(&decode_html(rest));
    out
}

/// Windows-1252 for the numeric references 0x80–0x9F, as HTML5 says.
const REPLACEMENT: [char; 32] = [
    '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}',
    '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
];

/// The longest legacy entity name without a semicolon.
const LONGEST_WITHOUT_SEMICOLON: usize = 6;

fn entity(name: &[u8]) -> Option<char> {
    ENTITY
        .binary_search_by(|(k, _)| k.as_bytes().cmp(name))
        .ok()
        .map(|i| ENTITY[i].1)
}

fn entity2(name: &[u8]) -> Option<[char; 2]> {
    ENTITY2
        .binary_search_by(|(k, _)| k.as_bytes().cmp(name))
        .ok()
        .map(|i| ENTITY2[i].1)
}

/// Decodes HTML character references the way Go's html.UnescapeString does (the HTML5
/// tokenizer's rules outside attributes), which is what the previous version used.
pub fn unescape_html(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    let mut src = 0;
    while let Some(off) = s[src..].find('&') {
        let at = src + off;
        out.push_str(&s[last..at]);
        let (decoded, used) = unescape_entity(&b[at..]);
        match decoded {
            Some(chars) => chars.iter().flatten().for_each(|&c| out.push(c)),
            None => out.push_str(&s[at..at + used]),
        }
        src = at + used;
        last = src;
    }
    out.push_str(&s[last..]);
    out
}

/// One reference at the start of `s` (which starts with &): the characters, or None if it is left
/// as is, and how many bytes it covers.
fn unescape_entity(s: &[u8]) -> (Option<[Option<char>; 2]>, usize) {
    let one = |c: char| Some([Some(c), None]);
    if s.len() <= 1 {
        return (None, 1);
    }
    let mut i = 1;
    if s[i] == b'#' {
        if s.len() <= 3 {
            return (None, 1);
        }
        i += 1;
        let hex = matches!(s[i], b'x' | b'X');
        if hex {
            i += 1;
        }
        let mut x: i32 = 0;
        while i < s.len() {
            let c = s[i];
            i += 1;
            let digit = match c {
                b'0'..=b'9' => Some(c - b'0'),
                b'a'..=b'f' if hex => Some(c - b'a' + 10),
                b'A'..=b'F' if hex => Some(c - b'A' + 10),
                _ => None,
            };
            if let Some(d) = digit {
                x = x
                    .wrapping_mul(if hex { 16 } else { 10 })
                    .wrapping_add(d as i32);
                continue;
            }
            if c != b';' {
                i -= 1;
            }
            break;
        }
        if i <= 3 {
            return (None, 1);
        }
        let c = match x {
            0x80..=0x9F => REPLACEMENT[(x - 0x80) as usize],
            _ => u32::try_from(x)
                .ok()
                .filter(|&x| x != 0)
                .and_then(char::from_u32)
                .unwrap_or('\u{FFFD}'),
        };
        return (one(c), i);
    }
    while i < s.len() {
        let c = s[i];
        i += 1;
        if c.is_ascii_alphanumeric() {
            continue;
        }
        if c != b';' {
            i -= 1;
        }
        break;
    }
    let name = &s[1..i];
    if !name.is_empty() {
        if let Some(c) = entity(name) {
            return (one(c), i);
        }
        if let Some([a, b]) = entity2(name) {
            return (Some([Some(a), Some(b)]), i);
        }
        let max = (name.len() - 1).min(LONGEST_WITHOUT_SEMICOLON);
        for j in (2..=max).rev() {
            if let Some(c) = entity(&name[..j]) {
                return (one(c), j + 1);
            }
        }
    }
    (None, i)
}

// --- Text and links ------------------------------------------------------------------------

/// The named entities that summaries and titles are decoded with (a short list, as in the
/// TypeScript version).
const ENTITIES: &[(&str, &str)] = &[
    ("AElig", "Æ"),
    ("Aring", "Å"),
    ("Auml", "Ä"),
    ("Eacute", "É"),
    ("Egrave", "È"),
    ("Oslash", "Ø"),
    ("Ouml", "Ö"),
    ("Uuml", "Ü"),
    ("aacute", "á"),
    ("aelig", "æ"),
    ("agrave", "à"),
    ("amp", "&"),
    ("apos", "'"),
    ("aring", "å"),
    ("auml", "ä"),
    ("bdquo", "„"),
    ("bull", "•"),
    ("ccedil", "ç"),
    ("copy", "©"),
    ("deg", "°"),
    ("divide", "÷"),
    ("eacute", "é"),
    ("ecirc", "ê"),
    ("egrave", "è"),
    ("emsp", "\u{2003}"),
    ("ensp", "\u{2002}"),
    ("euro", "€"),
    ("frac12", "½"),
    ("frac14", "¼"),
    ("frac34", "¾"),
    ("gt", ">"),
    ("hellip", "…"),
    ("iacute", "í"),
    ("laquo", "«"),
    ("ldquo", "“"),
    ("lsaquo", "‹"),
    ("lsquo", "‘"),
    ("lt", "<"),
    ("mdash", "—"),
    ("middot", "·"),
    ("nbsp", "\u{A0}"),
    ("ndash", "–"),
    ("ntilde", "ñ"),
    ("oacute", "ó"),
    ("oslash", "ø"),
    ("ouml", "ö"),
    ("para", "¶"),
    ("plusmn", "±"),
    ("pound", "£"),
    ("quot", "\""),
    ("raquo", "»"),
    ("rdquo", "”"),
    ("reg", "®"),
    ("rsaquo", "›"),
    ("rsquo", "’"),
    ("sbquo", "‚"),
    ("sect", "§"),
    ("shy", ""),
    ("szlig", "ß"),
    ("thinsp", "\u{2009}"),
    ("times", "×"),
    ("trade", "™"),
    ("uacute", "ú"),
    ("uuml", "ü"),
];

static ENTITY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"&(#[xX][0-9a-fA-F]+|#[0-9]+|[a-zA-Z][a-zA-Z0-9]*);").expect("entity regex")
});

/// A piece of decoded text: characters, or a UTF-16 surrogate that waits for its partner (as
/// when JavaScript writes them in sequence).
enum Piece<'a> {
    Text(&'a str),
    Char(char),
    Surrogate(u32),
}

/// Turns HTML entities into characters. Unknown named entities are left as they are.
pub fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    fn push_text<'a>(pieces: &mut Vec<Piece<'a>>, s: &'a str) {
        if !s.is_empty() {
            pieces.push(Piece::Text(s));
        }
    }
    let mut pieces = Vec::new();
    let mut last = 0;
    for m in ENTITY_RE.captures_iter(text) {
        let whole = m.get(0).expect("match");
        push_text(&mut pieces, &text[last..whole.start()]);
        last = whole.end();
        let name = &m[1];
        let Some(num) = name.strip_prefix('#') else {
            match ENTITIES.binary_search_by(|(k, _)| k.cmp(&name)) {
                Ok(i) => push_text(&mut pieces, ENTITIES[i].1),
                Err(_) => pieces.push(Piece::Text(whole.as_str())),
            }
            continue;
        };
        // parseInt: numbers that are too large are large, not errors.
        let code = match num.strip_prefix(['x', 'X']) {
            Some(hex) => u64::from_str_radix(hex, 16),
            None => num.parse::<u64>(),
        }
        .unwrap_or(u64::MAX);
        match code {
            0xD800..=0xDFFF => pieces.push(Piece::Surrogate(code as u32)),
            1..=0x10FFFF => pieces.push(Piece::Char(
                char::from_u32(code as u32).unwrap_or('\u{FFFD}'),
            )),
            _ => pieces.push(Piece::Text(whole.as_str())),
        }
    }
    push_text(&mut pieces, &text[last..]);

    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < pieces.len() {
        match pieces[i] {
            Piece::Text(s) => out.push_str(s),
            Piece::Char(c) => out.push(c),
            Piece::Surrogate(hi) => {
                // References that end up next to each other combine.
                if let (0xD800..=0xDBFF, Some(Piece::Surrogate(lo @ 0xDC00..=0xDFFF))) =
                    (hi, pieces.get(i + 1))
                {
                    let c = 0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00);
                    out.push(char::from_u32(c).unwrap_or('\u{FFFD}'));
                    i += 1;
                } else {
                    out.push('\u{FFFD}'); // a lone surrogate cannot be written in UTF-8
                }
            }
        }
        i += 1;
    }
    out
}

/// Makes the letters in a pattern case-insensitive for ASCII only, like /i in JavaScript (the
/// regex crate's (?i) also counts, for example, ſ as s).
pub fn ci(pattern: &str) -> String {
    let mut b = String::with_capacity(pattern.len() * 3);
    let mut escaped = false;
    for r in pattern.chars() {
        if escaped || r == '\\' {
            escaped = !escaped && r == '\\';
            b.push(r);
            continue;
        }
        if r.is_ascii_lowercase() {
            b.push('[');
            b.push(r);
            b.push(r.to_ascii_uppercase());
            b.push(']');
        } else {
            b.push(r);
        }
    }
    b
}

/// Tags that separate blocks and therefore become a space.
static BLOCK_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"</?(?:{})(?-u:\b)[^>]*>",
        ci("p|div|br|hr|li|ul|ol|h[1-6]|blockquote|pre|table|tr|td|th|section|article|figure|figcaption|header|footer")
    ))
        .expect("block tag regex")
});
static COMMENT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<!--[\s\S]*?-->").expect("comment regex"));
static TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]*>").expect("tag regex"));

/// Turns HTML into a line of text: tags removed, entities decoded, whitespace collapsed.
pub fn html_to_text(s: &str) -> String {
    let s = remove_scripts(s);
    let s = COMMENT_RE.replace_all(&s, " ");
    let s = BLOCK_TAG.replace_all(&s, " ");
    let s = TAG_RE.replace_all(&s, "");
    js::trim(&js::collapse_space(&decode_entities(&s))).to_string()
}

/// s.replace(/<(script|style)\b[\s\S]*?<\/\1\s*>/gi, " ") (the regex crate has no backreferences).
fn remove_scripts(s: &str) -> String {
    let lower = s.to_ascii_lowercase();
    if !lower.contains("<script") && !lower.contains("<style") {
        return s.to_string();
    }
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'<' {
            for tag in ["script", "style"] {
                let open = i + 1 + tag.len();
                if !lower[i + 1..].starts_with(tag) || open < b.len() && is_word_byte(b[open]) {
                    continue;
                }
                let Some(end) = closing_tag(&lower, open, tag) else {
                    continue;
                };
                out.push_str(&s[last..i]);
                out.push(' ');
                last = end;
                i = end - 1;
                break;
            }
        }
        i += 1;
    }
    out.push_str(&s[last..]);
    out
}

/// Looks for </tag followed by whitespace and >, and returns the position after >.
fn closing_tag(lower: &str, mut from: usize, tag: &str) -> Option<usize> {
    let needle = format!("</{tag}");
    loop {
        let j = lower[from..].find(&needle)?;
        let after = from + j + needle.len();
        let rest = &lower[after..];
        let spaces = rest.len() - rest.trim_start_matches(js::is_space).len();
        if rest[spaces..].starts_with('>') {
            return Some(after + spaces + 1);
        }
        from += j + 1;
    }
}

fn is_word_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// Tracking parameters that must not affect whether two links count as the same.
static TRACKING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        "^(?:{}[0-9A-Za-z_]+|{})$",
        ci("utm_"),
        ci("fbclid|gclid|dclid|gbraid|wbraid|msclkid|yclid|mc_cid|mc_eid|_hsenc|_hsmi|igshid")
    ))
    .expect("tracking regex")
});

/// Turns the link into a key: without scheme, `www.`, tracking parameters, fragment and trailing
/// slash, and with the remaining parameters in alphabetical order. Two links that differ only in
/// these ways count as the same item.
pub fn normalize_link(link: &str) -> String {
    let raw = js::trim(link);
    let u = match weburl::parse(raw) {
        Ok(u) if u.scheme() == "http" || u.scheme() == "https" => u,
        _ => return raw.to_string(),
    };
    // Parsed and serialized like URLSearchParams.
    let mut params: Vec<(Cow<str>, Cow<str>)> = u
        .query_pairs()
        .filter(|(name, _)| !TRACKING.is_match(name))
        .collect();
    params.sort_by(|(a, _), (b, _)| {
        if js::less(a, b) {
            std::cmp::Ordering::Less
        } else if js::less(b, a) {
            std::cmp::Ordering::Greater
        } else {
            std::cmp::Ordering::Equal
        }
    });
    let query = if params.is_empty() {
        String::new()
    } else {
        let mut s = form_urlencoded::Serializer::for_suffix(String::from("?"), 1);
        s.extend_pairs(params);
        s.finish()
    };
    let host = weburl::host_port(&u);
    let host = host.strip_prefix("www.").unwrap_or(host);
    format!("{host}{}{query}", u.path().trim_end_matches('/'))
}

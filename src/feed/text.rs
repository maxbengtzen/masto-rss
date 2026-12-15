//! How a field is read (feedsmith's parseString), HTML as text, and links as keys.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;
use url::form_urlencoded;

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

/// Decodes HTML character references by the HTML5 tokenizer's rules outside attributes, as Go's
/// html.UnescapeString in the previous version did.
fn decode_html(s: &str) -> String {
    if has_entities(s) {
        htmlize::unescape(s).into_owned()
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

#[cfg(test)]
mod tests {
    use super::parse_string;

    /// Character references in feed fields, checked against Go's html.UnescapeString.
    #[test]
    fn character_references() {
        for (input, want) in [
            ("a &amp; b", "a & b"),
            ("&copy 2026;", "© 2026;"),
            ("&notit;", "¬it;"),
            ("&notin;", "∉"),
            ("&NotEqualTilde;", "\u{2242}\u{338}"),
            ("&#150;&#x80;&#x9F;", "–€Ÿ"),
            ("&#0;&#xD800;&#x110000;", "\u{FFFD}\u{FFFD}\u{FFFD}"),
            ("&#65&#x42;", "AB"),
            ("&unknown; &", "&unknown; &"),
            ("<![CDATA[&amp;]]>&amp;", "&amp;&"),
        ] {
            assert_eq!(parse_string(input), want, "{input}");
        }
    }
}

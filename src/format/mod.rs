//! The post text: the template is filled in, `@` in text from the feed is defused, and the text is
//! shortened until it fits the way Mastodon counts: what you see as one character (a grapheme
//! cluster) counts as one, and every link as a fixed number of characters. Links are never
//! shortened.

mod grapheme;
mod tables;

use std::sync::LazyLock;

use regex::Regex;

use crate::js;

pub use grapheme::{count as grapheme_count, graphemes};

/// The instance's limits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    pub max_characters: usize,
    /// The number of characters per link. 0 = unknown: links are then counted at full length,
    /// which is the cautious choice.
    pub characters_per_url: usize,
}

/// What can appear in the template.
#[derive(Clone, Debug, Default)]
pub struct Fields {
    pub title: String,
    pub link: String,
    pub summary: String,
    pub author: String,
    pub feed: String,
}

/// /https?:\/\/[^\s<>"]+/g, with JavaScript's \s.
static URL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r#"https?://[^{}<>"]+"#, js::SPACE_CLASS)).expect("url regex")
});

/// Counts the way Mastodon does.
pub fn length(text: &str, limits: Limits) -> usize {
    let (mut length, mut last) = (0, 0);
    for m in URL_RE.find_iter(text) {
        length += grapheme_count(&text[last..m.start()]);
        length += if limits.characters_per_url > 0 {
            limits.characters_per_url
        } else {
            grapheme_count(m.as_str())
        };
        last = m.end();
    }
    length + grapheme_count(&text[last..])
}

fn is_word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// Inserts an invisible character after `@`, so that Mastodon doesn't interpret `@name` in the
/// feed text as a mention. An `@` directly after a word character, `/` or `=` (email addresses,
/// links) is left alone, since Mastodon doesn't interpret those either.
pub fn defuse_mentions(text: &str) -> String {
    if !text.contains('@') {
        return text.to_string();
    }
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len() + 6);
    let mut last = 0;
    for i in 0..b.len() {
        if b[i] != b'@' || i + 1 >= b.len() || !is_word(b[i + 1]) {
            continue;
        }
        if i == 0 || !is_word(b[i - 1]) && b[i - 1] != b'/' && b[i - 1] != b'=' {
            out.push_str(&text[last..=i]);
            out.push('\u{200B}');
            last = i + 1;
        }
    }
    out.push_str(&text[last..]);
    out
}

/// At most `max` characters, ending in "…" if anything was cut.
fn shorten(chars: &[&str], full: &str, max: usize) -> String {
    if chars.len() <= max {
        return full.to_string();
    }
    if max <= 1 {
        return String::new();
    }
    format!("{}…", js::trim_end(&chars[..max - 1].concat()))
}

static MANY_NEWLINES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\n{3,}").expect("newline regex"));

/// Removes blank lines at the start and end, and allows at most one blank line in a row.
fn tidy(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').map(js::trim_end).collect();
    js::trim(&MANY_NEWLINES.replace_all(&lines.join("\n"), "\n\n")).to_string()
}

const FIELDS: [&str; 5] = ["title", "link", "summary", "author", "feed"];

/// Fills in the template and shortens until the text fits.
pub fn render(template: &str, fields: &Fields, limits: Limits) -> String {
    let mut values = [
        defuse_mentions(&fields.title),
        fields.link.clone(),
        defuse_mentions(&fields.summary),
        defuse_mentions(&fields.author),
        defuse_mentions(&fields.feed),
    ];
    let render = |values: &[String; 5]| {
        tidy(
            &crate::config::FIELD.replace_all(template, |m: &regex::Captures| {
                FIELDS
                    .iter()
                    .position(|f| *f == &m[1])
                    .map(|i| values[i].clone())
                    .unwrap_or_default()
            }),
        )
    };
    let fits = |values: &[String; 5]| length(&render(values), limits) <= limits.max_characters;

    // Shorten in this order until the text fits. Each field gets the greatest length that works.
    for field in [2, 0, 3, 4] {
        if fits(&values) {
            break;
        }
        let full = values[field].clone();
        let chars = graphemes(&full);
        let (mut low, mut high) = (0, chars.len());
        while low < high {
            let mid = (low + high).div_ceil(2);
            values[field] = shorten(&chars, &full, mid);
            if fits(&values) {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        values[field] = shorten(&chars, &full, low);
    }
    render(&values)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The summary is shortened first, then the title, never the link. (The golden file covers
    /// the other cases; this link is not in it.)
    #[test]
    fn render_shortens() {
        let link = "https://example.com/en/lang/adress";
        let small = Limits {
            max_characters: 60,
            characters_per_url: 23,
        };
        let text = render(
            "{title}\n{summary}\n{link}",
            &Fields {
                title: "Rubrik".into(),
                summary: "x".repeat(100),
                link: link.into(),
                ..Fields::default()
            },
            small,
        );
        assert!(
            text.ends_with(&format!("…\n{link}"))
                && text.starts_with("Rubrik\nxxx")
                && length(&text, small) == 60,
            "the summary is shortened first: {text:?} ({})",
            length(&text, small)
        );
        let long = render(
            "{title}\n{link}",
            &Fields {
                title: "Ord ".repeat(30),
                link: link.into(),
                ..Fields::default()
            },
            small,
        );
        assert!(
            long.ends_with(&format!("…\n{link}")) && length(&long, small) <= 60,
            "then the title, never the link: {long:?}"
        );
    }
}

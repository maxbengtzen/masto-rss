//! RSS, Atom, RDF and JSON Feed, turned into the same shape.
//!
//! Parsing gives the same result as the TypeScript version, which used feedsmith: the same formats
//! are recognized in the same order (RSS, Atom, RDF, JSON Feed), and the same fields are read the
//! same way.

use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value};

use super::FeedError;
use super::tables::{STOP_PATHS_ATOM, STOP_PATHS_RDF, STOP_PATHS_RSS};
use super::text::{ci, html_to_text, normalize_link, parse_string};
use super::xml::{Node, build_tree, str_of};
use crate::{js, weburl};

/// An item in the feed.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Item {
    /// The keys for the duplicate check: "g:" + GUID and "l:" + normalized link.
    pub keys: Vec<String>,
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub link: String,
    pub summary: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub author: String,
    /// The publication time in ms, if the feed gives a valid one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published: Option<i64>,
}

/// A parsed feed.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Parsed {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub title: String,
    /// The feed's language as an ISO 639 code, for example "sv".
    #[serde(skip_serializing_if = "String::is_empty")]
    pub language: String,
    pub items: Vec<Item>,
    /// Items with neither id nor link. They cannot be recognized and are skipped.
    pub skipped: usize,
}

/// An item as the format describes it, before it is turned into an Item.
#[derive(Default)]
struct Raw {
    id: String,
    link: String,
    title: String,
    summary: String,
    author: String,
    date: String,
}

/// What a format gives: title, language and items.
type Format = (String, String, Vec<Raw>);

/// Parses a feed in any format. `base` is the address that relative links are resolved against.
pub fn parse(text: &str, base: &str) -> Result<Parsed, FeedError> {
    let (title, language, raws) = if detect_rss(text) {
        parse_rss(text)?
    } else if detect_atom(text) {
        parse_atom(text)?
    } else if detect_rdf(text) {
        parse_rdf(text)?
    } else {
        match json_object(text) {
            Some(obj) if detect_json(&obj) => parse_json(&obj)?,
            _ => return Err(FeedError::named("DetectError", "Unrecognized feed format")),
        }
    };
    let total = raws.len();
    let items: Vec<Item> = raws.into_iter().filter_map(|r| to_item(r, base)).collect();
    Ok(Parsed {
        title: if title.is_empty() {
            title
        } else {
            html_to_text(&title)
        },
        language: language_code(&language),
        skipped: total - items.len(),
        items,
    })
}

fn invalid() -> FeedError {
    FeedError::named("ParseError", "Invalid feed format")
}

fn to_item(r: Raw, base: &str) -> Option<Item> {
    let id = js::trim(&r.id);
    let mut link = js::trim(&r.link).to_string();
    if !link.is_empty()
        && let Ok(u) = weburl::parse_ref(&link, base)
    {
        link = u.href();
    }
    let mut keys = Vec::new();
    if !id.is_empty() {
        keys.push(format!("g:{id}"));
    }
    if !link.is_empty() {
        keys.push(format!("l:{}", normalize_link(&link)));
    }
    if keys.is_empty() {
        return None;
    }
    Some(Item {
        keys,
        title: html_to_text(&r.title),
        summary: html_to_text(&r.summary),
        author: if r.author.is_empty() {
            String::new()
        } else {
            html_to_text(&r.author)
        },
        published: if r.date.is_empty() {
            None
        } else {
            js::parse_date(&r.date)
        },
        link,
    })
}

static LANGUAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([a-zA-Z]{2,3})(?:[-_][a-zA-Z0-9]{1,8})*$").expect("language regex")
});

fn language_code(value: &str) -> String {
    LANGUAGE
        .captures(js::trim(value))
        .map(|m| m[1].to_ascii_lowercase())
        .unwrap_or_default()
}

// --- Detection, like feedsmith's detect ---------------------------------------------------

fn re(pattern: &str) -> Regex {
    Regex::new(&pattern.replace("{s}", js::SPACE_CLASS)).expect("detection regex")
}

const W: &str = "[0-9A-Za-z_]";

static RSS_ELEMENT: LazyLock<Regex> =
    LazyLock::new(|| re(&format!(r"(?:^|[{{s}}>])<(?:{W}+:)?{}[{{s}}>]", ci("rss"))));
static VERSION_ATTR: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r#"{}[{{s}}]*=[{{s}}]*["'][^"']*["']"#,
        ci("version")
    ))
});
static RSS_ELEMENTS: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"<(?:{})[{{s}}>]",
        ci("channel|item|title|link|description|pubdate|guid")
    ))
});
static FEED_ELEMENT: LazyLock<Regex> =
    LazyLock::new(|| re(&format!(r"(?:^|[{{s}}>])<(?:{W}+:)?{}[{{s}}>]", ci("feed"))));
static ATOM_ELEMENTS: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"<(?:{W}+:)?(?:{})[{{s}}>]",
        ci("entry|title|link|id|updated|summary")
    ))
});
static RDF_ELEMENT: LazyLock<Regex> =
    LazyLock::new(|| re(&format!(r"(?:^|[{{s}}>])<(?:{W}+:)?{}[{{s}}>]", ci("rdf"))));
static RDF_ELEMENTS: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"<(?:{W}+:)?(?:{})[{{s}}>]",
        ci("channel|item|title|link|description")
    ))
});

const ATOM_URIS: &[&str] = &[
    "http://www.w3.org/2005/Atom",
    "https://www.w3.org/2005/Atom",
    "http://www.w3.org/2005/Atom/",
    "https://www.w3.org/2005/Atom/",
    "http://purl.org/atom/ns#",
    "https://purl.org/atom/ns#",
];

const RDF_URIS: &[&str] = &[
    "http://www.w3.org/1999/02/22-rdf-syntax-ns#",
    "https://www.w3.org/1999/02/22-rdf-syntax-ns#",
    "http://purl.org/rss/1.0/",
    "https://purl.org/rss/1.0/",
    "http://purl.org/rss/1.0",
    "https://purl.org/rss/1.0",
    "http://channel.netscape.com/rdf/simple/0.9/",
    "https://channel.netscape.com/rdf/simple/0.9/",
    "http://channel.netscape.com/rdf/simple/0.9",
    "https://channel.netscape.com/rdf/simple/0.9",
];

fn detect_rss(s: &str) -> bool {
    !s.is_empty()
        && RSS_ELEMENT.is_match(s)
        && (VERSION_ATTR.is_match(s) || RSS_ELEMENTS.is_match(s))
}

fn detect_atom(s: &str) -> bool {
    !s.is_empty()
        && FEED_ELEMENT.is_match(s)
        && (ATOM_URIS.iter().any(|u| s.contains(u)) || ATOM_ELEMENTS.is_match(s))
}

fn detect_rdf(s: &str) -> bool {
    !s.is_empty()
        && RDF_ELEMENT.is_match(s)
        && (RDF_URIS.iter().any(|u| s.contains(u)) || RDF_ELEMENTS.is_match(s))
}

// --- RSS 2.0 (and 0.9x) -----------------------------------------------------------------

const RSS_ITEM_FIELDS: &[&str] = &[
    "title",
    "link",
    "description",
    "author",
    "category",
    "comments",
    "enclosure",
    "guid",
    "pubdate",
    "source",
];
const RSS_CHANNEL_FIELDS: &[&str] = &[
    "title",
    "link",
    "description",
    "language",
    "copyright",
    "managingeditor",
    "webmaster",
    "pubdate",
    "lastbuilddate",
    "category",
    "generator",
    "docs",
    "cloud",
    "ttl",
    "image",
    "rating",
    "textinput",
    "skiphours",
    "skipdays",
    "item",
];

fn parse_rss(text: &str) -> Result<Format, FeedError> {
    let root = build_tree(text, &[], STOP_PATHS_RSS)?;
    let rss = root.first("rss");
    let channel = rss.and_then(|r| r.first("channel"));
    let Some(channel) = channel.filter(|c| c.is_object()) else {
        return Err(invalid());
    };
    let title = str_of(channel.first("title"));
    let mut language = str_of(channel.first("language"));
    if language.is_empty() {
        language = first_non_empty(channel.all("dc:language"));
    }
    let mut nodes = valid_items(channel.all("item"), RSS_ITEM_FIELDS);
    if nodes.is_empty()
        && let Some(rss) = rss
    {
        nodes = valid_items(rss.all("item"), RSS_ITEM_FIELDS);
    }
    let mut items = Vec::new();
    for n in nodes {
        let mut r = Raw {
            id: str_of(n.first("guid")),
            link: str_of(n.first("link")),
            title: str_of(n.first("title")),
            date: str_of(n.first("pubdate")),
            summary: str_of(n.first("description")),
            author: first_non_empty(n.all("dc:creator")),
        };
        if r.summary.is_empty() {
            r.summary = str_of(n.first("content:encoded"));
        }
        if r.author.is_empty()
            && let Some(p) = n.all("author").find_map(parse_person)
        {
            r.author = if p.name.is_empty() { p.email } else { p.name };
        }
        if r.date.is_empty() {
            r.date = first_non_empty(n.all("dc:date"));
        }
        items.push(r);
    }
    if title.is_empty() && items.is_empty() && !has_content(channel, RSS_CHANNEL_FIELDS) {
        return Err(invalid());
    }
    Ok((title, language, items))
}

fn first_non_empty<'a>(nodes: impl IntoIterator<Item = &'a Node>) -> String {
    nodes
        .into_iter()
        .map(Node::str)
        .find(|s| !s.is_empty())
        .unwrap_or_default()
}

/// parseArrayOf(…, parseItem): only items that became objects with something in them.
fn valid_items<'a>(nodes: impl Iterator<Item = &'a Node>, known: &[&str]) -> Vec<&'a Node> {
    nodes
        .filter(|n| n.is_object() && has_content(n, known))
        .collect()
}

/// Whether any child or attribute yields a value. feedsmith reads many more fields than the ones
/// used here, and an item without any of them doesn't count at all.
fn has_content(n: &Node, known: &[&str]) -> bool {
    if n.attrs()
        .any(|(name, value)| name.starts_with("@xml:") && !parse_string(value).is_empty())
    {
        return true;
    }
    n.children.iter().any(|c| {
        let known_prefix = c
            .name
            .split_once(':')
            .is_some_and(|(prefix, _)| is_known_prefix(prefix));
        (known.contains(&c.name.as_str()) || known_prefix) && (!c.str().is_empty() || c.is_object())
    })
}

fn is_known_prefix(prefix: &str) -> bool {
    static PREFIXES: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
        let mut v: Vec<&str> = super::tables::NAMESPACE_PREFIXES
            .iter()
            .map(|(_, p)| *p)
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    });
    PREFIXES.binary_search(&prefix).is_ok()
}

/// An author as feedsmith parses an RSS <author> (name, email, link).
#[derive(Default, PartialEq)]
struct Person {
    name: String,
    email: String,
    link: String,
}

static EMAIL: LazyLock<Regex> =
    LazyLock::new(|| re(r"^[^{s}@()<>\[\]]+@[^{s}@()<>\[\]]+\.[^{s}@()<>\[\]]+$"));
static PERSON_URL: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:https?://|www\.)[^{s}]+\.[^{s}]+$"));
static MAILTO: LazyLock<Regex> = LazyLock::new(|| re(&format!("^{}:", ci("mailto"))));
static SEPARATORS: LazyLock<Regex> = LazyLock::new(|| re(r"^[{s},\-|/:;]+|[{s},\-|/:;]+$"));
static WHITESPACE_RUN: LazyLock<Regex> = LazyLock::new(|| re(r"[{s}]+"));

fn strip_mailto(s: &str) -> String {
    let stripped = MAILTO.replace(s, "");
    if stripped != s {
        return stripped.split('?').next().unwrap_or("").to_string();
    }
    stripped.into_owned()
}

/// feedsmith's parsing of an RSS <author>, for example "anna@example.com (Anna)".
fn parse_person(n: &Node) -> Option<Person> {
    let raw_text = match n.first("name") {
        Some(name) => name.str(),
        None => n.str(),
    };
    if raw_text.is_empty() {
        return None;
    }
    let s = strip_mailto(&raw_text);
    if PERSON_URL.is_match(&s) {
        return Some(Person {
            link: s,
            ..Person::default()
        });
    }
    if EMAIL.is_match(&s) {
        return Some(Person {
            email: s,
            ..Person::default()
        });
    }
    if !raw_text.contains(['<', '[', '(']) {
        return Some(unbracketed_person(&raw_text));
    }
    bracketed_person(&raw_text)
}

fn unbracketed_person(s: &str) -> Person {
    let name_only = || Person {
        name: s.to_string(),
        ..Person::default()
    };
    if !s.contains('@') && !s.contains("://") && !s.contains("www.") {
        return name_only();
    }
    let mut names = Vec::new();
    let mut p = Person::default();
    for word in WHITESPACE_RUN.split(s) {
        let stripped = strip_mailto(word);
        if PERSON_URL.is_match(word) && p.link.is_empty() {
            p.link = word.to_string();
        } else if EMAIL.is_match(&stripped) && p.email.is_empty() {
            p.email = stripped;
        } else {
            names.push(word);
        }
    }
    if p.email.is_empty() && p.link.is_empty() {
        return name_only();
    }
    p.name = parse_string(&SEPARATORS.replace_all(&names.join(" "), ""));
    p
}

fn bracketed_person(s: &str) -> Option<Person> {
    let mut p = Person::default();
    let mut names: Vec<String> = Vec::new();
    let mut unbracketed_name = false;
    let r: Vec<char> = s.chars().collect();
    let is_open = |c: char| matches!(c, '<' | '(' | '[');
    let text = |a: usize, b: usize| parse_string(&r[a..b].iter().collect::<String>());
    let mut i = 0;
    while i < r.len() {
        let mut bracketed = false;
        let (mut open, mut close) = ('\0', '\0');
        let chunk;
        if is_open(r[i]) {
            open = r[i];
            close = match open {
                '<' => '>',
                '(' => ')',
                _ => ']',
            };
            let start = i + 1;
            let (mut depth, mut end) = (1, start);
            while end < r.len() && depth > 0 {
                if r[end] == open {
                    depth += 1;
                } else if r[end] == close {
                    depth -= 1;
                }
                end += 1;
            }
            if depth == 0 {
                bracketed = true;
                chunk = text(start, end - 1);
                i = end;
            } else {
                let literal_start = i;
                i = start;
                while i < r.len() && !is_open(r[i]) {
                    i += 1;
                }
                chunk = text(literal_start, i);
            }
        } else {
            let start = i;
            while i < r.len() && !is_open(r[i]) {
                i += 1;
            }
            chunk = text(start, i);
        }
        if chunk.is_empty() {
            continue;
        }
        let stripped = strip_mailto(&chunk);
        if PERSON_URL.is_match(&chunk) && p.link.is_empty() {
            p.link = chunk;
        } else if EMAIL.is_match(&stripped) && p.email.is_empty() {
            p.email = stripped;
        } else if bracketed {
            if unbracketed_name {
                names.push(format!("{open}{chunk}{close}"));
            } else {
                names.push(chunk);
            }
        } else {
            unbracketed_name = true;
            names.push(chunk);
        }
    }
    p.name = parse_string(&names.join(" "));
    (p != Person::default()).then_some(p)
}

// --- Atom -------------------------------------------------------------------------------

const ATOM_ENTRY_FIELDS: &[&str] = &[
    "author",
    "category",
    "content",
    "contributor",
    "id",
    "link",
    "published",
    "issued",
    "created",
    "rights",
    "source",
    "summary",
    "title",
    "updated",
    "modified",
];
const ATOM_FEED_FIELDS: &[&str] = &[
    "author",
    "category",
    "contributor",
    "generator",
    "icon",
    "id",
    "link",
    "logo",
    "rights",
    "subtitle",
    "tagline",
    "title",
    "updated",
    "modified",
    "entry",
];

fn parse_atom(text: &str) -> Result<Format, FeedError> {
    let root = build_tree(text, &["atom"], STOP_PATHS_ATOM)?;
    let feed = root.first("feed").or_else(|| root.first("atom:feed"));
    let Some(feed) = feed.filter(|f| f.is_object()) else {
        return Err(invalid());
    };
    let title = atom_text(feed.first("title"));
    let language = feed.attr("xml:lang");
    let mut items = Vec::new();
    for e in feed.all("entry") {
        if !e.is_object() || !has_content(e, ATOM_ENTRY_FIELDS) {
            continue;
        }
        let mut r = Raw {
            id: str_of(e.first("id")),
            title: atom_text(e.first("title")),
            ..Raw::default()
        };
        let links: Vec<&Node> = e
            .all("link")
            .filter(|l| {
                l.is_object()
                    && (!l.str().is_empty()
                        || ["href", "rel", "type", "hreflang", "title", "length"]
                            .iter()
                            .any(|a| !l.attr(a).is_empty()))
            })
            .collect();
        let link = links
            .iter()
            .find(|l| matches!(l.attr("rel").as_str(), "" | "alternate"))
            .or(links.first());
        if let Some(l) = link {
            r.link = l.attr("href");
            if r.link.is_empty() {
                r.link = l.str();
            }
        }
        r.summary = atom_text(e.first("summary"));
        if r.summary.is_empty() {
            r.summary = atom_text(e.first("content"));
        }
        for a in e.all("author") {
            if a.is_object() {
                r.author = str_of(a.first("name"));
                if !r.author.is_empty() || has_person_content(a) {
                    break;
                }
            }
        }
        r.date = first_non_empty(
            ["published", "issued", "created"]
                .iter()
                .filter_map(|f| e.first(f)),
        );
        if r.date.is_empty() {
            r.date = first_non_empty(["updated", "modified"].iter().filter_map(|f| e.first(f)));
        }
        items.push(r);
    }
    if title.is_empty() && items.is_empty() && !has_content(feed, ATOM_FEED_FIELDS) {
        return Err(invalid());
    }
    Ok((title, language, items))
}

/// Whether an Atom author became an object in feedsmith (has a name, URI or email); only then
/// does it count as the first author.
fn has_person_content(n: &Node) -> bool {
    ["name", "uri", "url", "email"]
        .iter()
        .any(|f| !str_of(n.first(f)).is_empty())
}

static XHTML_DIV: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[\t\n\x0C\r ]*<(?:([a-zA-Z][0-9A-Za-z_.-]*):)?div[\t\n\x0C\r />]")
        .expect("xhtml div regex")
});
static CDATA_SECTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<!\[CDATA\[([\s\S]*?)\]\]>").expect("cdata regex"));

/// The value of a text construct (title, summary, content): text, html or xhtml.
fn atom_text(n: Option<&Node>) -> String {
    match n {
        None => String::new(),
        Some(n) if !n.is_object() => n.str(),
        Some(n) => typed_text(n),
    }
}

fn typed_text(n: &Node) -> String {
    let Some(text) = n.raw_text() else {
        return String::new();
    };
    let typ = n.attr("type");
    if typ != "xhtml" && typ != "application/xhtml+xml" {
        return parse_string(text);
    }
    // XHTML: the content of the wrapping <div> is used as is, without decoding.
    let escaped = CDATA_SECTION.replace_all(text, |m: &regex::Captures| {
        m[1].replace('&', "&amp;").replace('<', "&lt;")
    });
    if let Some(inner) = unwrap_xhtml_div(&escaped) {
        return js::trim(&inner).to_string();
    }
    if !escaped.is_empty() && XHTML_DIV.is_match(&escaped) {
        return js::trim(&escaped).to_string();
    }
    parse_string(text)
}

/// Go's strings.TrimSpace (ASCII whitespace plus Unicode White_Space).
fn trim_space(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace())
}

/// The content of a single wrapping <div>, with the div's prefix removed from the tags inside.
fn unwrap_xhtml_div(s: &str) -> Option<String> {
    let m = XHTML_DIV.captures(s)?;
    let prefix = m.get(1).map_or("", |g| g.as_str());
    let tag = if prefix.is_empty() {
        "div".to_string()
    } else {
        format!("{prefix}:div")
    };
    let trimmed = trim_space(s);
    let open = trimmed.find('>')?;
    let close_tag = format!("</{tag}");
    let end = trimmed.rfind(&close_tag)?;
    if end < open || trim_space(&trimmed[end + close_tag.len()..]) != ">" {
        return None;
    }
    if trimmed[..open].ends_with('/') {
        return None;
    }
    let inner = &trimmed[open + 1..end];
    if prefix.is_empty() {
        return Some(inner.to_string());
    }
    // strings.NewReplacer: at each position the first matching pattern, in order.
    let (a, b) = (format!("<{prefix}:"), format!("</{prefix}:"));
    let mut out = String::with_capacity(inner.len());
    let mut i = 0;
    while i < inner.len() {
        if inner[i..].starts_with(&a) {
            out.push('<');
            i += a.len();
        } else if inner[i..].starts_with(&b) {
            out.push_str("</");
            i += b.len();
        } else {
            let c = inner[i..].chars().next().expect("char");
            out.push(c);
            i += c.len_utf8();
        }
    }
    Some(out)
}

// --- RDF (RSS 1.0 and 0.90) -------------------------------------------------------------

const RDF_ITEM_FIELDS: &[&str] = &["title", "link", "description"];
const RDF_FIELDS: &[&str] = &[
    "title",
    "link",
    "description",
    "channel",
    "item",
    "image",
    "textinput",
];

fn rdf_item_has_content(n: &Node) -> bool {
    !n.attr("about").is_empty()
        || !n.attr("rdf:about").is_empty()
        || has_content(n, RDF_ITEM_FIELDS)
}

fn parse_rdf(text: &str) -> Result<Format, FeedError> {
    let root = build_tree(text, &["rdf", "rss"], STOP_PATHS_RDF)?;
    let Some(rdf) = root.first("rdf").filter(|r| r.is_object()) else {
        return Err(invalid());
    };
    let channel = rdf.first("channel");
    let title = str_of(channel.and_then(|c| c.first("title")));
    let language = channel.map_or_else(String::new, |c| first_non_empty(c.all("dc:language")));

    // The order comes from the channel's <items><rdf:Seq>, if there is one.
    let mut nodes = Vec::new();
    if let Some(seq) = channel
        .and_then(|c| c.first("items"))
        .and_then(|i| i.first("seq"))
    {
        for li in seq.all("li") {
            let uri = li.attr("resource");
            if uri.is_empty() {
                continue;
            }
            if let Some(it) = rdf
                .all("item")
                .find(|it| it.raw_attr("about") == Some(&uri))
                && it.is_object()
                && rdf_item_has_content(it)
            {
                nodes.push(it);
            }
        }
    }
    if nodes.is_empty() {
        nodes = rdf
            .all("item")
            .filter(|n| n.is_object() && rdf_item_has_content(n))
            .collect();
    }
    let mut items = Vec::new();
    for n in nodes {
        let mut r = Raw {
            id: n.attr("about"),
            link: str_of(n.first("link")),
            title: str_of(n.first("title")),
            summary: str_of(n.first("description")),
            author: first_non_empty(n.all("dc:creator")),
            date: first_non_empty(n.all("dc:date")),
        };
        if r.id.is_empty() {
            r.id = n.attr("rdf:about");
        }
        if r.summary.is_empty() {
            r.summary = str_of(n.first("content:encoded"));
        }
        items.push(r);
    }
    if title.is_empty()
        && items.is_empty()
        && !has_content(rdf, RDF_FIELDS)
        && !channel.is_some_and(|c| has_content(c, RDF_FIELDS))
    {
        return Err(invalid());
    }
    Ok((title, language, items))
}

// --- JSON Feed --------------------------------------------------------------------------

/// feedsmith's parseJsonObject: the text must look like a JSON object.
fn json_object(text: &str) -> Option<Map<String, Value>> {
    let t = text.trim_matches(js::is_space);
    let looks = t.starts_with('{') && t.ends_with('}') || t.starts_with('[') && t.ends_with(']');
    if text.len() < 2 || !looks {
        return None;
    }
    match serde_json::from_str(text).ok()? {
        Value::Object(obj) => Some(obj),
        _ => None,
    }
}

/// feedsmith's case-insensitive lookup.
fn get<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    obj.get(key).or_else(|| {
        let lower = key.to_lowercase();
        obj.iter()
            .find(|(k, _)| k.to_lowercase() == lower)
            .map(|(_, v)| v)
    })
}

fn detect_json(obj: &Map<String, Value>) -> bool {
    if let Some(Value::String(v)) = get(obj, "version")
        && !v.is_empty()
    {
        return v.contains("jsonfeed.org/version/");
    }
    let has_title = matches!(get(obj, "title"), Some(Value::String(t)) if !t.is_empty());
    let has_items = matches!(get(obj, "items"), Some(Value::Array(_)));
    has_title
        && (has_items
            || truthy(get(obj, "home_page_url"))
            || truthy(get(obj, "feed_url"))
            || truthy(get(obj, "authors")))
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(_) => true,
    }
}

/// A list gives its first value (parseSingular).
fn singular(v: Option<&Value>) -> Option<&Value> {
    match v {
        Some(Value::Array(list)) => list.first(),
        v => v,
    }
}

/// parseVerbatimString: a string trimmed, a number as text, anything else nothing.
fn verbatim(v: Option<&Value>) -> String {
    match singular(v) {
        Some(Value::String(s)) => js::trim(s).to_string(),
        Some(Value::Number(n)) => js::format_number(n.as_f64().unwrap_or(f64::NAN)),
        _ => String::new(),
    }
}

fn json_date(v: Option<&Value>) -> String {
    match singular(v) {
        Some(Value::String(s)) => parse_string(s),
        Some(Value::Number(n)) => js::format_number(n.as_f64().unwrap_or(f64::NAN)),
        _ => String::new(),
    }
}

fn parse_json(obj: &Map<String, Value>) -> Result<Format, FeedError> {
    let title = verbatim(get(obj, "title"));
    let language = verbatim(get(obj, "language"));
    let list: Vec<&Value> = match get(obj, "items") {
        Some(Value::Array(list)) => list.iter().collect(),
        None | Some(Value::Null) => Vec::new(),
        Some(v) => vec![v],
    };
    let mut items = Vec::new();
    for v in list {
        let Value::Object(item) = v else {
            continue;
        };
        let mut r = Raw {
            id: verbatim(get(item, "id")),
            title: verbatim(get(item, "title")),
            link: verbatim(get(item, "url")),
            author: json_author(item),
            date: json_date(get(item, "date_published")),
            ..Raw::default()
        };
        if r.link.is_empty() {
            r.link = verbatim(get(item, "external_url"));
        }
        r.summary = ["summary", "content_text", "content_html"]
            .iter()
            .map(|k| verbatim(get(item, k)))
            .find(|s| !s.is_empty())
            .unwrap_or_default();
        if r.date.is_empty() {
            r.date = json_date(get(item, "date_modified"));
        }
        if !json_item_has_content(item, &r) {
            continue;
        }
        items.push(r);
    }
    if title.is_empty() && items.is_empty() && !json_feed_has_content(obj) {
        return Err(invalid());
    }
    Ok((title, language, items))
}

fn json_feed_has_content(obj: &Map<String, Value>) -> bool {
    [
        "home_page_url",
        "feed_url",
        "description",
        "user_comment",
        "next_url",
        "icon",
        "favicon",
        "language",
    ]
    .iter()
    .any(|k| !verbatim(get(obj, k)).is_empty())
        || matches!(get(obj, "expired"), Some(Value::Bool(_)))
        || !json_authors(get(obj, "authors")).is_empty()
        || !json_authors(get(obj, "author")).is_empty()
        || truthy(get(obj, "hubs"))
}

fn json_authors(v: Option<&Value>) -> Vec<String> {
    let list: Vec<&Value> = match v {
        None | Some(Value::Null) => return Vec::new(),
        Some(Value::Array(list)) => list.iter().collect(),
        Some(v) => vec![v],
    };
    let mut out = Vec::new();
    for a in list {
        match a {
            Value::Object(a) => {
                let name = verbatim(get(a, "name"));
                if !name.is_empty()
                    || !verbatim(get(a, "url")).is_empty()
                    || !verbatim(get(a, "avatar")).is_empty()
                {
                    out.push(name);
                }
            }
            Value::String(_) | Value::Number(_) => {
                let s = verbatim(Some(a));
                if !s.is_empty() {
                    out.push(s);
                }
            }
            _ => {}
        }
    }
    out
}

fn json_author(item: &Map<String, Value>) -> String {
    let mut authors = json_authors(get(item, "authors"));
    if authors.is_empty() {
        authors = json_authors(get(item, "author"));
    }
    authors.into_iter().next().unwrap_or_default()
}

fn json_item_has_content(item: &Map<String, Value>, r: &Raw) -> bool {
    if [&r.id, &r.link, &r.title, &r.summary, &r.date, &r.author]
        .iter()
        .any(|s| !s.is_empty())
    {
        return true;
    }
    [
        "external_url",
        "content_html",
        "content_text",
        "image",
        "banner_image",
        "language",
    ]
    .iter()
    .any(|k| !verbatim(get(item, k)).is_empty())
}

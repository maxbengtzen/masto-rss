//! An XML tree built the way the TypeScript version's parser (feedsmith on top of fast-xml-parser)
//! saw the document. A small tokenizer splits the text into tags, text, comments and CDATA; the
//! rest is done here to come out the same:
//!
//! - Names are lowercased, and prefixes for known namespaces are replaced with the canonical ones
//!   (a feed that calls Dublin Core "d:" still gets "dc:creator"). The format's own namespace is
//!   removed.
//! - Every end tag closes the most recently opened element, whatever its name.
//! - Text and attribute values are stored as they are, with entities. They are decoded only when a
//!   field is read.
//! - Fields that feedsmith reads as raw text ("stop nodes", for example title and description) are
//!   not parsed at all: the content up to the end tag is stored as is, even broken HTML.
//!
//! The tokenizer is lenient: the only errors are a document that ends inside markup and a `<`
//! that doesn't start a name, a tag or a comment.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;

use super::FeedError;
use super::tables::{NAMESPACE_PREFIXES, STOP_ANYWHERE};
use super::text::parse_string;
use crate::js;

/// An element.
#[derive(Debug, Default)]
pub struct Node {
    pub name: String,
    /// Name (with "@") and raw value.
    attrs: Vec<(String, String)>,
    pub children: Vec<Node>,
    /// The element's text: for a stop node the whole content as is, otherwise the text pieces
    /// (CDATA without markers) joined together.
    text: String,
}

impl Node {
    /// Whether the element became an object in feedsmith (has attributes or children), and not
    /// just a string.
    pub fn is_object(&self) -> bool {
        !self.attrs.is_empty() || !self.children.is_empty()
    }

    /// The first child with the name, like parseSingular in feedsmith.
    pub fn first(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|c| c.name == name)
    }

    /// All children with the name.
    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Node> + 'a {
        self.children.iter().filter(move |c| c.name == name)
    }

    /// retrieveText in feedsmith: the element's text. An object without text has none.
    pub fn raw_text(&self) -> Option<&str> {
        if self.is_object() && self.text.is_empty() {
            None
        } else {
            Some(&self.text)
        }
    }

    /// parseString(retrieveText(n)): the text decoded and trimmed, or empty.
    pub fn str(&self) -> String {
        self.raw_text().map(parse_string).unwrap_or_default()
    }

    /// The raw value of an attribute (the name without "@").
    pub fn raw_attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k.strip_prefix('@') == Some(name))
            .map(|(_, v)| v.as_str())
    }

    /// parseString of an attribute.
    pub fn attr(&self, name: &str) -> String {
        self.raw_attr(name).map(parse_string).unwrap_or_default()
    }

    pub fn attrs(&self) -> impl Iterator<Item = (&str, &str)> {
        self.attrs.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }
}

/// `n.str()` for an optional node.
pub fn str_of(n: Option<&Node>) -> String {
    n.map(Node::str).unwrap_or_default()
}

// --- Namespaces ------------------------------------------------------------------------------

pub fn namespace_prefix(uri: &str) -> Option<&'static str> {
    NAMESPACE_PREFIXES
        .binary_search_by(|(k, _)| k.cmp(&uri))
        .ok()
        .map(|i| NAMESPACE_PREFIXES[i].1)
}

/// feedsmith's createNamespaceResolver: which canonical prefix each prefix maps to.
struct Resolver {
    primary: Vec<&'static str>,
    prefix_map: HashMap<String, String>,
    seeded: HashMap<String, ()>,
    default_canonical: Option<String>,
    remapping: bool,
    tags_seen: usize,
}

static XMLNS_DECL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^([0-9A-Za-z_.-]+)[\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]*=[\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]*(?:"([^"]*)"|'([^']*)')"#)
        .expect("xmlns regex")
});

impl Resolver {
    fn new(doc: &str, primary: &[&str]) -> Resolver {
        let mut r = Resolver {
            primary: NAMESPACE_PREFIXES
                .iter()
                .filter(|(_, p)| primary.contains(p))
                .map(|(uri, _)| *uri)
                .collect(),
            prefix_map: HashMap::new(),
            seeded: HashMap::new(),
            default_canonical: None,
            remapping: false,
            tags_seen: 0,
        };
        // The declarations at the start of the document are read in advance, as in feedsmith.
        let head_owned;
        let head = if doc.len() > 65536 {
            head_owned = js::slice16(doc, 0, 65536);
            head_owned.as_str()
        } else {
            doc
        };
        let root = root_index(head).unwrap_or(0);
        let mut i = head[root..].find("xmlns:").map(|i| i + root);
        while let Some(at) = i {
            let mut next = at + 6;
            if let Some(m) = XMLNS_DECL.captures(&head[at + 6..]) {
                let prefix = m[1].to_lowercase();
                let uri = m.get(2).or(m.get(3)).map_or("", |g| g.as_str());
                r.record(&prefix, uri);
                r.seeded.insert(prefix, ());
                next = at + 6 + m[0].len();
            }
            i = head[next..].find("xmlns:").map(|j| next + j);
        }
        r
    }

    fn resolve(&self, uri: &str) -> Option<&'static str> {
        let n = js::trim(uri).to_lowercase();
        if self.primary.contains(&n.as_str()) {
            return Some("");
        }
        namespace_prefix(&n)
    }

    fn record(&mut self, prefix: &str, uri: &str) {
        if self.prefix_map.contains_key(prefix) {
            return;
        }
        if let Some(canonical) = self.resolve(uri) {
            self.prefix_map
                .insert(prefix.to_string(), canonical.to_string());
            if canonical != prefix {
                self.remapping = true;
            }
        }
    }

    /// Handles an xmlns attribute.
    fn declare(&mut self, raw_name: &str, value: &str) {
        if !raw_name.starts_with(['x', 'X']) {
            return;
        }
        let name = raw_name.to_lowercase();
        if name == "xmlns" {
            if self.tags_seen == 1 && self.default_canonical.is_none() {
                let c = self.resolve(value).unwrap_or("");
                self.default_canonical = Some(c.to_string());
                if !c.is_empty() {
                    self.remapping = true;
                }
            }
            return;
        }
        if let Some(prefix) = name.strip_prefix("xmlns:") {
            if self.seeded.remove(prefix).is_some() {
                self.prefix_map.remove(prefix);
            }
            self.record(prefix, value);
        }
    }

    fn transform(&self, name: &str, use_default: bool) -> String {
        let lowered = name.to_lowercase();
        if !self.remapping {
            return lowered;
        }
        let Some((prefix, local)) = lowered.split_once(':') else {
            return match &self.default_canonical {
                Some(c) if use_default && !c.is_empty() => format!("{c}:{lowered}"),
                _ => lowered,
            };
        };
        if prefix == "xmlns" || prefix == "xml" {
            return lowered.clone();
        }
        match self.prefix_map.get(prefix) {
            None => lowered.clone(),
            Some(c) if c.is_empty() => local.to_string(),
            Some(c) => format!("{c}:{local}"),
        }
    }
}

/// Where the root element starts: the first "<" that isn't <? or <!.
fn root_index(doc: &str) -> Option<usize> {
    let b = doc.as_bytes();
    let mut i = doc.find('<')?;
    loop {
        if i + 1 >= b.len() || b[i + 1] != b'?' && b[i + 1] != b'!' {
            return Some(i);
        }
        let end = if doc[i..].starts_with("<!--") {
            doc[i..].find("-->")?
        } else {
            doc[i..].find('>')?
        };
        i += end + doc[i + end..].find('<')?;
    }
}

// --- Tags ------------------------------------------------------------------------------------

/// fast-xml-parser's pattern for attributes.
static ATTR_RE: LazyLock<Regex> = LazyLock::new(|| {
    let s = js::SPACE_CLASS;
    Regex::new(&format!(
        r#"([^{s}=]+)[{s}]*(=[{s}]*(?:"([^"]*)"|'([^']*)'))?"#
    ))
    .expect("attribute regex")
});

/// Splits a tag (the text between < and >) into name and attributes, like readTagExp.
fn split_tag(exp: &str) -> (String, String, bool) {
    let exp = exp.replace('\t', " ");
    let (mut name, mut attrs) = match exp.find(js::is_space) {
        Some(i) => {
            let space = exp[i..].chars().next().map_or(1, char::len_utf8);
            (
                exp[..i].to_string(),
                exp[i + space..]
                    .trim_start_matches(js::is_space)
                    .to_string(),
            )
        }
        None => (exp.clone(), exp.clone()),
    };
    let mut self_closing = false;
    if attrs.ends_with('/') {
        self_closing = true;
        if name.ends_with('/') {
            name.pop();
            attrs = name.clone();
        } else {
            attrs.pop();
        }
    }
    if attrs == name {
        attrs.clear();
    }
    (name, attrs, self_closing)
}

/// The name in a tag expression.
fn tag_name(exp: &str) -> String {
    let exp = exp.replace('\t', " ");
    match exp.find(js::is_space) {
        Some(i) => exp[..i].to_string(),
        None => exp,
    }
}

/// What the tokenizer found.
enum Token {
    /// A start tag: the text between < and >.
    Start,
    End,
    Text,
    /// CDATA: the content without markers.
    Cdata(usize, usize),
    /// Comments, processing instructions and declarations.
    Other,
}

fn malformed(cause: &str) -> FeedError {
    FeedError::malformed(cause)
}

/// The position of `needle` in `s` at or after `from`.
fn find_from(s: &str, from: usize, needle: &str) -> Option<usize> {
    s.get(from..)?.find(needle).map(|i| from + i)
}

/// A tag up to a ">" outside quotes: the position of the ">".
fn tag_end(s: &str, from: usize) -> Option<usize> {
    let mut quote = 0u8;
    for (j, &c) in s.as_bytes().iter().enumerate().skip(from) {
        if quote != 0 {
            if c == quote {
                quote = 0;
            }
        } else if c == b'"' || c == b'\'' {
            quote = c;
        } else if c == b'>' {
            return Some(j);
        }
    }
    None
}

/// A declaration (<!DOCTYPE …>), which may contain an internal subset with its own <…>.
fn declaration_end(s: &str, from: usize) -> Option<usize> {
    let (mut depth, mut quote) = (1, 0u8);
    let b = s.as_bytes();
    let mut j = from;
    while j < b.len() {
        let c = b[j];
        if quote != 0 {
            if c == quote {
                quote = 0;
            }
        } else if b[j..].starts_with(b"<!--") {
            j = find_from(s, j + 4, "-->")? + 2;
        } else if c == b'"' || c == b'\'' {
            quote = c;
        } else if c == b'<' {
            depth += 1;
        } else if c == b'>' {
            depth -= 1;
            if depth == 0 {
                return Some(j);
            }
        }
        j += 1;
    }
    None
}

/// Reads the token at `i` and returns it with the position after it.
fn next_token(s: &str, i: usize) -> Result<(Token, usize), FeedError> {
    let b = s.as_bytes();
    if b[i] != b'<' {
        let end = find_from(s, i, "<").unwrap_or(s.len());
        return Ok((Token::Text, end));
    }
    let rest = &s[i..];
    let eof = || malformed("unexpected EOF");
    if rest.starts_with("<!--") {
        let end = find_from(s, i + 4, "-->").ok_or_else(eof)?;
        return Ok((Token::Other, end + 3));
    }
    if rest.starts_with("<![CDATA[") {
        let end = find_from(s, i + 9, "]]>").ok_or_else(eof)?;
        return Ok((Token::Cdata(i + 9, end), end + 3));
    }
    if rest.starts_with("<!") {
        let end = declaration_end(s, i + 2).ok_or_else(eof)?;
        return Ok((Token::Other, end + 1));
    }
    if rest.starts_with("<?") {
        let end = find_from(s, i + 2, "?>").ok_or_else(eof)?;
        return Ok((Token::Other, end + 2));
    }
    if rest.starts_with("</") {
        let end = find_from(s, i + 2, ">").ok_or_else(eof)?;
        return Ok((Token::End, end + 1));
    }
    match b.get(i + 1) {
        None => Err(eof()),
        Some(&c) if c.is_ascii() && !(c.is_ascii_alphanumeric() || b"_:.-".contains(&c)) => {
            Err(malformed("expected element name after <"))
        }
        Some(_) => {
            let end = tag_end(s, i + 1).ok_or_else(eof)?;
            Ok((Token::Start, end + 1))
        }
    }
}

/// Parses the document. `stop_paths` are the format's stop nodes (in addition to the ones that
/// apply everywhere).
pub fn build_tree(doc: &str, primary: &[&str], stop_paths: &[&str]) -> Result<Node, FeedError> {
    let src = doc.replace("\r\n", "\n").replace('\r', "\n");
    let mut res = Resolver::new(&src, primary);
    let mut stack = vec![Node::default()];
    let mut path: Vec<String> = Vec::new();

    let mut i = 0;
    while i < src.len() {
        let (token, after) = next_token(&src, i)?;
        let before = i;
        i = after;
        match token {
            Token::Start => {
                let (raw_name, attr_str, self_closing) = split_tag(&src[before + 1..after - 1]);
                res.tags_seen += 1;
                let mut raw_attrs: Vec<(&str, &str)> = Vec::new();
                for m in ATTR_RE.captures_iter(&attr_str) {
                    if m.get(2).is_none() {
                        continue; // attributes without a value don't count
                    }
                    let name = m.get(1).map_or("", |g| g.as_str());
                    let value = m.get(3).or(m.get(4)).map_or("", |g| g.as_str());
                    res.declare(name, value);
                    match raw_attrs.iter_mut().find(|(k, _)| *k == name) {
                        Some(a) => a.1 = value,
                        None => raw_attrs.push((name, value)),
                    }
                }
                let mut n = Node {
                    name: res.transform(&raw_name, true),
                    ..Node::default()
                };
                for (name, value) in raw_attrs {
                    let key = format!("@{}", res.transform(name, false));
                    match n.attrs.iter_mut().find(|(k, _)| *k == key) {
                        Some(a) => a.1 = value.to_string(),
                        None => n.attrs.push((key, value.to_string())),
                    }
                }
                path.push(n.name.clone());
                let joined = path.join(".");
                let stop = STOP_ANYWHERE.binary_search(&n.name.as_str()).is_ok()
                    || stop_paths.binary_search(&joined.as_str()).is_ok();
                if stop || self_closing {
                    path.pop();
                    if stop && !self_closing {
                        let (content, end) = read_stop_node(&src, &raw_name, after)
                            .ok_or_else(|| malformed(&format!("Unexpected end of {raw_name}")))?;
                        n.text = content.to_string();
                        i = end;
                    }
                    stack.last_mut().expect("root").children.push(n);
                    continue;
                }
                stack.push(n);
            }
            Token::End => {
                if stack.len() > 1 {
                    let n = stack.pop().expect("element");
                    path.pop();
                    stack.last_mut().expect("root").children.push(n);
                }
            }
            Token::Text => {
                if stack.len() > 1 {
                    stack.last_mut().expect("element").text += &src[before..after];
                }
            }
            Token::Cdata(start, end) => {
                if stack.len() > 1 {
                    stack.last_mut().expect("element").text += &src[start..end];
                }
            }
            Token::Other => {}
        }
    }
    // Elements that were never closed end with the document.
    while stack.len() > 1 {
        let n = stack.pop().expect("element");
        stack.last_mut().expect("root").children.push(n);
    }
    Ok(stack.pop().expect("root"))
}

/// Reads the content of a stop node up to its end tag, like readStopNodeData in fast-xml-parser.
/// Returns the content and the position after the end tag.
fn read_stop_node<'a>(src: &'a str, tag_name_: &str, start: usize) -> Option<(&'a str, usize)> {
    let b = src.as_bytes();
    let mut open = 1;
    let mut i = start;
    while i < b.len() {
        if b[i] != b'<' {
            i += 1;
            continue;
        }
        let rest = &src[i..];
        if rest.starts_with("</") {
            let end = rest.find('>')?;
            if js::trim(&rest[2..end]) == tag_name_ {
                open -= 1;
                if open == 0 {
                    return Some((&src[start..i], i + end + 1));
                }
            }
            i += end;
        } else if rest.starts_with("<?") {
            i += 1 + rest[1..].find("?>")? + 1;
        } else if rest.starts_with("<!--") {
            i += 3 + rest[3..].find("-->")? + 2;
        } else if rest.starts_with("<![") {
            i += rest.find("]]>")?;
        } else if let Some(end) = tag_end(src, i + 1) {
            let exp = &src[i + 1..end];
            if tag_name(exp) == tag_name_ && !exp.ends_with('/') {
                open += 1;
            }
            i = end;
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn end_tags_close_the_latest_element() {
        let root = build_tree(
            "<rss><channel><title>T</title><item><title>A</title></channel></rss>",
            &[],
            &[],
        )
        .unwrap();
        let channel = root.first("rss").unwrap().first("channel").unwrap();
        assert_eq!(channel.all("item").count(), 1);
    }

    #[test]
    fn stop_nodes_are_raw() {
        let root = build_tree(
            "<rss><channel><item><description><p>a <b>b</p></description></item></channel></rss>",
            &[],
            &["rss.channel.item.description"],
        )
        .unwrap();
        let item = root
            .first("rss")
            .and_then(|r| r.first("channel"))
            .and_then(|c| c.first("item"))
            .unwrap();
        assert_eq!(item.first("description").unwrap().text, "<p>a <b>b</p>");
    }

    #[test]
    fn errors() {
        assert!(build_tree("<rss><channel", &[], &[]).is_err());
        assert!(build_tree("<rss>< channel></rss>", &[], &[]).is_err());
    }
}

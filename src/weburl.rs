//! URLs according to the WHATWG URL Standard, like `new URL()` and `URLSearchParams` in
//! JavaScript. The TypeScript version used them to make relative links absolute and to normalize
//! links into keys, and the keys in the database must stay the same.

mod host;
mod params;

pub use params::{Param, decode_utf8, encode_query, parse_query};

/// A parsed URL.
#[derive(Clone, Debug, Default)]
pub struct Url {
    pub scheme: String,
    pub username: String,
    pub password: String,
    /// `None` when the URL has no host (for example mailto:).
    pub host: Option<String>,
    /// `None` when no port is given or when it is the scheme's default port.
    pub port: Option<u16>,
    /// The segments; unused when the URL has an opaque path.
    pub path: Vec<String>,
    pub opaque: Option<String>,
    pub query: Option<String>,
    pub fragment: Option<String>,
}

/// A URL that cannot be parsed (TypeError: Invalid URL in JavaScript).
#[derive(Debug, Clone, PartialEq)]
pub struct Invalid;

fn special_port(scheme: &str) -> Option<Option<u16>> {
    match scheme {
        "ftp" => Some(Some(21)),
        "file" => Some(None),
        "http" | "ws" => Some(Some(80)),
        "https" | "wss" => Some(Some(443)),
        _ => None,
    }
}

fn is_special(scheme: &str) -> bool {
    special_port(scheme).is_some()
}

impl Url {
    /// Whether the scheme is http, https, ftp, file, ws or wss.
    pub fn is_special(&self) -> bool {
        is_special(&self.scheme)
    }

    /// The URL as text (url.href).
    pub fn href(&self) -> String {
        let mut b = String::new();
        b.push_str(&self.scheme);
        b.push(':');
        if let Some(host) = &self.host {
            b.push_str("//");
            if !self.username.is_empty() || !self.password.is_empty() {
                b.push_str(&self.username);
                if !self.password.is_empty() {
                    b.push(':');
                    b.push_str(&self.password);
                }
                b.push('@');
            }
            b.push_str(host);
            if let Some(port) = self.port {
                b.push(':');
                b.push_str(&port.to_string());
            }
        } else if self.opaque.is_none() && self.path.len() > 1 && self.path[0].is_empty() {
            b.push_str("/.");
        }
        b.push_str(&self.pathname());
        if let Some(q) = &self.query {
            b.push('?');
            b.push_str(q);
        }
        if let Some(f) = &self.fragment {
            b.push('#');
            b.push_str(f);
        }
        b
    }

    /// url.pathname.
    pub fn pathname(&self) -> String {
        if let Some(o) = &self.opaque {
            return o.clone();
        }
        let mut b = String::new();
        for seg in &self.path {
            b.push('/');
            b.push_str(seg);
        }
        b
    }

    /// url.host: the host, and the port if it isn't the default port.
    pub fn host_port(&self) -> String {
        match (&self.host, self.port) {
            (None, _) => String::new(),
            (Some(h), Some(p)) => format!("{h}:{p}"),
            (Some(h), None) => h.clone(),
        }
    }

    /// url.search: "?" and the query, or empty.
    pub fn search(&self) -> String {
        match &self.query {
            Some(q) if !q.is_empty() => format!("?{q}"),
            _ => String::new(),
        }
    }

    /// url.origin for http(s).
    pub fn origin(&self) -> String {
        format!("{}://{}", self.scheme, self.host_port())
    }
}

/// new URL(input) and new URL(input, base).
pub fn parse(input: &str, base: Option<&Url>) -> Result<Url, Invalid> {
    // Leading and trailing control characters and spaces are removed, and tabs and newlines
    // anywhere.
    let trimmed = input.trim_matches(|c: char| c <= '\u{20}');
    let chars: Vec<char> = trimmed
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    let mut p = Parser {
        input: chars,
        base,
        url: Url::default(),
    };
    p.run()?;
    Ok(p.url)
}

/// new URL(input, base) with base as text.
pub fn parse_ref(input: &str, base: &str) -> Result<Url, Invalid> {
    let b = parse(base, None)?;
    parse(input, Some(&b))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    SchemeStart,
    Scheme,
    NoScheme,
    SpecialRelativeOrAuthority,
    PathOrAuthority,
    Relative,
    RelativeSlash,
    SpecialAuthoritySlashes,
    SpecialAuthorityIgnoreSlashes,
    Authority,
    Host,
    Port,
    File,
    FileSlash,
    FileHost,
    PathStart,
    Path,
    OpaquePath,
    Query,
    Fragment,
}

struct Parser<'a> {
    input: Vec<char>,
    base: Option<&'a Url>,
    url: Url,
}

/// The end of the input.
const EOF: Option<char> = None;

fn is_windows_drive_letter(s: &str, normalized: bool) -> bool {
    let b = s.as_bytes();
    b.len() == 2 && b[0].is_ascii_alphabetic() && (b[1] == b':' || !normalized && b[1] == b'|')
}

impl Parser<'_> {
    fn at(&self, i: isize) -> Option<char> {
        if i < 0 {
            return None;
        }
        self.input.get(i as usize).copied()
    }

    fn starts_with_drive_letter(&self, i: isize) -> bool {
        let (Some(a), Some(b)) = (self.at(i), self.at(i + 1)) else {
            return false;
        };
        if !a.is_ascii_alphabetic() || b != ':' && b != '|' {
            return false;
        }
        matches!(self.at(i + 2), None | Some('/' | '\\' | '?' | '#'))
    }

    fn shorten_path(&mut self) {
        let u = &mut self.url;
        if u.scheme == "file" && u.path.len() == 1 && is_windows_drive_letter(&u.path[0], true) {
            return;
        }
        u.path.pop();
    }

    fn run(&mut self) -> Result<(), Invalid> {
        let base = self.base;
        let mut st = State::SchemeStart;
        let mut buf = String::new();
        let (mut at_sign_seen, mut inside_brackets, mut password_token_seen) =
            (false, false, false);

        let mut i: isize = 0;
        loop {
            let c = self.at(i);
            let special = is_special(&self.url.scheme);
            match st {
                State::SchemeStart => {
                    if let Some(ch) = c.filter(char::is_ascii_alphabetic) {
                        buf.push(ch.to_ascii_lowercase());
                        st = State::Scheme;
                    } else {
                        st = State::NoScheme;
                        i -= 1;
                    }
                }
                State::Scheme => {
                    if let Some(ch) =
                        c.filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
                    {
                        buf.push(ch.to_ascii_lowercase());
                    } else if c == Some(':') {
                        self.url.scheme = std::mem::take(&mut buf);
                        let special = self.url.is_special();
                        if self.url.scheme == "file" {
                            st = State::File;
                        } else if special && base.is_some_and(|b| b.scheme == self.url.scheme) {
                            st = State::SpecialRelativeOrAuthority;
                        } else if special {
                            st = State::SpecialAuthoritySlashes;
                        } else if self.at(i + 1) == Some('/') {
                            st = State::PathOrAuthority;
                            i += 1;
                        } else {
                            self.url.opaque = Some(String::new());
                            st = State::OpaquePath;
                        }
                    } else {
                        buf.clear();
                        st = State::NoScheme;
                        i = -1;
                    }
                }
                State::NoScheme => {
                    let Some(b) = base else {
                        return Err(Invalid);
                    };
                    if b.opaque.is_some() && c != Some('#') {
                        return Err(Invalid);
                    }
                    if let (Some(opaque), Some('#')) = (&b.opaque, c) {
                        self.url.scheme = b.scheme.clone();
                        self.url.opaque = Some(opaque.clone());
                        self.url.query = b.query.clone();
                        self.url.fragment = Some(String::new());
                        st = State::Fragment;
                    } else if b.scheme != "file" {
                        st = State::Relative;
                        i -= 1;
                    } else {
                        st = State::File;
                        i -= 1;
                    }
                }
                State::SpecialRelativeOrAuthority => {
                    if c == Some('/') && self.at(i + 1) == Some('/') {
                        st = State::SpecialAuthorityIgnoreSlashes;
                        i += 1;
                    } else {
                        st = State::Relative;
                        i -= 1;
                    }
                }
                State::PathOrAuthority => {
                    if c == Some('/') {
                        st = State::Authority;
                    } else {
                        st = State::Path;
                        i -= 1;
                    }
                }
                State::Relative => {
                    let b = base.ok_or(Invalid)?;
                    self.url.scheme = b.scheme.clone();
                    if c == Some('/') || self.url.is_special() && c == Some('\\') {
                        st = State::RelativeSlash;
                    } else {
                        self.url.username = b.username.clone();
                        self.url.password = b.password.clone();
                        self.url.host = b.host.clone();
                        self.url.port = b.port;
                        self.url.path = b.path.clone();
                        self.url.query = b.query.clone();
                        if c == Some('?') {
                            self.url.query = Some(String::new());
                            st = State::Query;
                        } else if c == Some('#') {
                            self.url.fragment = Some(String::new());
                            st = State::Fragment;
                        } else if c != EOF {
                            self.url.query = None;
                            self.shorten_path();
                            st = State::Path;
                            i -= 1;
                        }
                    }
                }
                State::RelativeSlash => {
                    if special && (c == Some('/') || c == Some('\\')) {
                        st = State::SpecialAuthorityIgnoreSlashes;
                    } else if c == Some('/') {
                        st = State::Authority;
                    } else {
                        let b = base.ok_or(Invalid)?;
                        self.url.username = b.username.clone();
                        self.url.password = b.password.clone();
                        self.url.host = b.host.clone();
                        self.url.port = b.port;
                        st = State::Path;
                        i -= 1;
                    }
                }
                State::SpecialAuthoritySlashes => {
                    if c == Some('/') && self.at(i + 1) == Some('/') {
                        st = State::SpecialAuthorityIgnoreSlashes;
                        i += 1;
                    } else {
                        st = State::SpecialAuthorityIgnoreSlashes;
                        i -= 1;
                    }
                }
                State::SpecialAuthorityIgnoreSlashes => {
                    if c != Some('/') && c != Some('\\') {
                        st = State::Authority;
                        i -= 1;
                    }
                }
                State::Authority => {
                    if c == Some('@') {
                        let mut s = std::mem::take(&mut buf);
                        if at_sign_seen {
                            s = format!("%40{s}");
                        }
                        at_sign_seen = true;
                        for r in s.chars() {
                            if r == ':' && !password_token_seen {
                                password_token_seen = true;
                                continue;
                            }
                            let enc = percent_encode_char(r, in_userinfo_set);
                            if password_token_seen {
                                self.url.password.push_str(&enc);
                            } else {
                                self.url.username.push_str(&enc);
                            }
                        }
                    } else if matches!(c, None | Some('/' | '?' | '#'))
                        || special && c == Some('\\')
                    {
                        if at_sign_seen && buf.is_empty() {
                            return Err(Invalid);
                        }
                        i -= buf.chars().count() as isize + 1;
                        buf.clear();
                        st = State::Host;
                    } else if let Some(ch) = c {
                        buf.push(ch);
                    }
                }
                State::Host => {
                    if c == Some(':') && !inside_brackets {
                        if buf.is_empty() {
                            return Err(Invalid);
                        }
                        self.url.host = Some(host::parse_host(&buf, !special)?);
                        buf.clear();
                        st = State::Port;
                    } else if matches!(c, None | Some('/' | '?' | '#'))
                        || special && c == Some('\\')
                    {
                        i -= 1;
                        if special && buf.is_empty() {
                            return Err(Invalid);
                        }
                        self.url.host = Some(host::parse_host(&buf, !special)?);
                        buf.clear();
                        st = State::PathStart;
                    } else if let Some(ch) = c {
                        if ch == '[' {
                            inside_brackets = true;
                        }
                        if ch == ']' {
                            inside_brackets = false;
                        }
                        buf.push(ch);
                    }
                }
                State::Port => {
                    if let Some(ch) = c.filter(char::is_ascii_digit) {
                        buf.push(ch);
                    } else if matches!(c, None | Some('/' | '?' | '#'))
                        || special && c == Some('\\')
                    {
                        if !buf.is_empty() {
                            let port = match buf.parse::<u64>() {
                                Ok(p) if p <= 65535 => p as u16,
                                _ => return Err(Invalid),
                            };
                            self.url.port = match special_port(&self.url.scheme) {
                                Some(Some(def)) if def == port => None,
                                _ => Some(port),
                            };
                            buf.clear();
                        }
                        st = State::PathStart;
                        i -= 1;
                    } else {
                        return Err(Invalid);
                    }
                }
                State::File => {
                    self.url.scheme = "file".into();
                    self.url.host = Some(String::new());
                    if c == Some('/') || c == Some('\\') {
                        st = State::FileSlash;
                    } else if let Some(b) = base.filter(|b| b.scheme == "file") {
                        self.url.host = b.host.clone();
                        self.url.path = b.path.clone();
                        self.url.query = b.query.clone();
                        if c == Some('?') {
                            self.url.query = Some(String::new());
                            st = State::Query;
                        } else if c == Some('#') {
                            self.url.fragment = Some(String::new());
                            st = State::Fragment;
                        } else if c != EOF {
                            self.url.query = None;
                            if !self.starts_with_drive_letter(i) {
                                self.shorten_path();
                            } else {
                                self.url.path.clear();
                            }
                            st = State::Path;
                            i -= 1;
                        }
                    } else {
                        st = State::Path;
                        i -= 1;
                    }
                }
                State::FileSlash => {
                    if c == Some('/') || c == Some('\\') {
                        st = State::FileHost;
                    } else {
                        if let Some(b) = base.filter(|b| b.scheme == "file") {
                            self.url.host = b.host.clone();
                            if !self.starts_with_drive_letter(i)
                                && b.path
                                    .first()
                                    .is_some_and(|p| is_windows_drive_letter(p, true))
                            {
                                self.url.path.push(b.path[0].clone());
                            }
                        }
                        st = State::Path;
                        i -= 1;
                    }
                }
                State::FileHost => {
                    if matches!(c, None | Some('/' | '\\' | '?' | '#')) {
                        i -= 1;
                        if is_windows_drive_letter(&buf, false) {
                            st = State::Path;
                        } else if buf.is_empty() {
                            self.url.host = Some(String::new());
                            st = State::PathStart;
                        } else {
                            let mut h = host::parse_host(&buf, false)?;
                            if h == "localhost" {
                                h.clear();
                            }
                            self.url.host = Some(h);
                            buf.clear();
                            st = State::PathStart;
                        }
                    } else if let Some(ch) = c {
                        buf.push(ch);
                    }
                }
                State::PathStart => {
                    if special {
                        st = State::Path;
                        if c != Some('/') && c != Some('\\') {
                            i -= 1;
                        }
                    } else if c == Some('?') {
                        self.url.query = Some(String::new());
                        st = State::Query;
                    } else if c == Some('#') {
                        self.url.fragment = Some(String::new());
                        st = State::Fragment;
                    } else if c != EOF {
                        st = State::Path;
                        if c != Some('/') {
                            i -= 1;
                        }
                    }
                }
                State::Path => {
                    if matches!(c, None | Some('/' | '?' | '#')) || special && c == Some('\\') {
                        let mut seg = std::mem::take(&mut buf);
                        let slash = c == Some('/') || special && c == Some('\\');
                        if is_double_dot(&seg) {
                            self.shorten_path();
                            if !slash {
                                self.url.path.push(String::new());
                            }
                        } else if is_single_dot(&seg) && !slash {
                            self.url.path.push(String::new());
                        } else if !is_single_dot(&seg) {
                            if self.url.scheme == "file"
                                && self.url.path.is_empty()
                                && is_windows_drive_letter(&seg, false)
                            {
                                seg = format!("{}:", &seg[..1]);
                            }
                            self.url.path.push(seg);
                        }
                        if c == Some('?') {
                            self.url.query = Some(String::new());
                            st = State::Query;
                        }
                        if c == Some('#') {
                            self.url.fragment = Some(String::new());
                            st = State::Fragment;
                        }
                    } else if let Some(ch) = c {
                        buf.push_str(&percent_encode_char(ch, in_path_set));
                    }
                }
                State::OpaquePath => {
                    let space_encoded = matches!(self.at(i + 1), None | Some('?' | '#'));
                    let opaque = self.url.opaque.get_or_insert_with(String::new);
                    match c {
                        Some('?') => {
                            self.url.query = Some(String::new());
                            st = State::Query;
                        }
                        Some('#') => {
                            self.url.fragment = Some(String::new());
                            st = State::Fragment;
                        }
                        Some(' ') => {
                            // A space before ? or # (or at the end) is encoded, otherwise it is
                            // left as is.
                            if space_encoded {
                                opaque.push_str("%20");
                            } else {
                                opaque.push(' ');
                            }
                        }
                        Some(ch) => opaque.push_str(&percent_encode_char(ch, in_c0_control_set)),
                        None => {}
                    }
                }
                State::Query => {
                    if c == Some('#') || c == EOF {
                        let set = if special {
                            in_special_query_set
                        } else {
                            in_query_set
                        };
                        let enc = percent_encode_string(&buf, set);
                        self.url
                            .query
                            .get_or_insert_with(String::new)
                            .push_str(&enc);
                        buf.clear();
                        if c == Some('#') {
                            self.url.fragment = Some(String::new());
                            st = State::Fragment;
                        }
                    } else if let Some(ch) = c {
                        buf.push(ch);
                    }
                }
                State::Fragment => {
                    if let Some(ch) = c {
                        self.url
                            .fragment
                            .get_or_insert_with(String::new)
                            .push_str(&percent_encode_char(ch, in_fragment_set));
                    }
                }
            }
            if i >= self.input.len() as isize {
                break;
            }
            i += 1;
        }
        Ok(())
    }
}

fn is_single_dot(s: &str) -> bool {
    s == "." || s.eq_ignore_ascii_case("%2e")
}

fn is_double_dot(s: &str) -> bool {
    matches!(
        s.to_ascii_lowercase().as_str(),
        ".." | ".%2e" | "%2e." | "%2e%2e"
    )
}

// Sets of characters that are percent-encoded, as in the standard.
fn in_c0_control_set(c: u8) -> bool {
    !(0x20..=0x7E).contains(&c)
}
fn in_fragment_set(c: u8) -> bool {
    in_c0_control_set(c) || matches!(c, b' ' | b'"' | b'<' | b'>' | b'`')
}
fn in_query_set(c: u8) -> bool {
    in_c0_control_set(c) || matches!(c, b' ' | b'"' | b'#' | b'<' | b'>')
}
fn in_special_query_set(c: u8) -> bool {
    in_query_set(c) || c == b'\''
}
fn in_path_set(c: u8) -> bool {
    in_query_set(c) || matches!(c, b'?' | b'^' | b'`' | b'{' | b'}')
}
fn in_userinfo_set(c: u8) -> bool {
    in_path_set(c)
        || matches!(
            c,
            b'/' | b':' | b';' | b'=' | b'@' | b'[' | b'\\' | b']' | b'|'
        )
}

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

fn percent_encode_bytes(s: &[u8], set: fn(u8) -> bool, out: &mut String) {
    for &c in s {
        if set(c) {
            out.push('%');
            out.push(HEX_UPPER[(c >> 4) as usize] as char);
            out.push(HEX_UPPER[(c & 15) as usize] as char);
        } else {
            out.push(c as char);
        }
    }
}

fn percent_encode_string(s: &str, set: fn(u8) -> bool) -> String {
    let mut out = String::with_capacity(s.len());
    percent_encode_bytes(s.as_bytes(), set, &mut out);
    out
}

fn percent_encode_char(c: char, set: fn(u8) -> bool) -> String {
    if c.is_ascii() && !set(c as u8) {
        return c.to_string();
    }
    let mut buf = [0; 4];
    percent_encode_string(c.encode_utf8(&mut buf), set)
}

/// Decodes %XX into bytes; anything else is left as is.
pub fn percent_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && b[i + 1].is_ascii_hexdigit()
            && b[i + 2].is_ascii_hexdigit()
        {
            let hex = |c: u8| (c as char).to_digit(16).unwrap_or(0) as u8;
            out.push(hex(b[i + 1]) << 4 | hex(b[i + 2]));
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn href(input: &str, base: &str) -> String {
        parse_ref(input, base)
            .map(|u| u.href())
            .unwrap_or_else(|_| "Invalid".into())
    }

    #[test]
    fn resolves() {
        let base = "https://example.com/a/b?x#y";
        for (input, want) in [
            ("c", "https://example.com/a/c"),
            ("../c", "https://example.com/c"),
            ("/c?d", "https://example.com/c?d"),
            ("?q", "https://example.com/a/b?q"),
            ("#f", "https://example.com/a/b?x#f"),
            ("//other.org/x", "https://other.org/x"),
            (
                "HTTP://EXAMPLE.org:80/%7e/ å",
                "http://example.org/%7e/%20%C3%A5",
            ),
            (
                "https://xn--rksmrgs-5wao1o.se/",
                "https://xn--rksmrgs-5wao1o.se/",
            ),
            ("https://räksmörgås.se/", "https://xn--rksmrgs-5wao1o.se/"),
            ("http://0x7f.1/", "http://127.0.0.1/"),
            ("http://[::1]:8080/", "http://[::1]:8080/"),
            ("mailto:anna@example.com", "mailto:anna@example.com"),
            ("http://a b/", "Invalid"),
            ("http://999.0.0.1/", "Invalid"),
        ] {
            assert_eq!(href(input, base), want, "{input}");
        }
    }
}

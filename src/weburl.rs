//! URLs according to the WHATWG URL Standard (the `url` crate), like `new URL()` in JavaScript.
//! The TypeScript version used it to make relative links absolute and to normalize links into
//! keys, and the keys in the database must stay the same.

pub use url::Url;
use url::{ParseError, Position};

/// new URL(input).
pub fn parse(input: &str) -> Result<Url, ParseError> {
    Url::parse(input)
}

/// new URL(input, base) with base as text.
pub fn parse_ref(input: &str, base: &str) -> Result<Url, ParseError> {
    let base = Url::parse(base)?;
    let input = input.trim_matches(|c: char| c <= ' ');
    match base.join(input) {
        // `url` rejects a scheme-relative link with more than two slashes (`///host/path`) against
        // an http(s) base, where the URL Standard skips the extra slashes. Resolving it is the
        // same as putting the base's scheme in front.
        Err(ParseError::EmptyHost)
            if input.starts_with(['/', '\\']) && is_special(base.scheme()) =>
        {
            Url::parse(&format!("{}:{input}", base.scheme()))
        }
        r => r,
    }
}

fn is_special(scheme: &str) -> bool {
    matches!(scheme, "http" | "https" | "ws" | "wss" | "ftp")
}

/// url.host: the host, and the port if it isn't the default port.
pub fn host_port(u: &Url) -> &str {
    &u[Position::BeforeHost..Position::AfterPort]
}

/// url.search: "?" and the query, or empty.
pub fn search(u: &Url) -> &str {
    match u.query() {
        Some(q) if !q.is_empty() => &u[Position::AfterPath..Position::AfterQuery],
        _ => "",
    }
}

/// url.origin for http(s).
pub fn origin(u: &Url) -> String {
    u.origin().ascii_serialization()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn href(input: &str, base: &str) -> String {
        parse_ref(input, base)
            .map(String::from)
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
            ("///other.org/x", "https://other.org/x"),
            ("\\\\other.org", "https://other.org/"),
            ("http://ⓐ.com/", "http://a.com/"),
            ("http://a b/", "Invalid"),
            ("http://999.0.0.1/", "Invalid"),
        ] {
            assert_eq!(href(input, base), want, "{input}");
        }
    }
}

//! Fetching and parsing feeds.
//!
//! Fetching follows redirects itself, so that it can report when an address has moved
//! permanently. It sends ETag/Last-Modified so that an unchanged feed returns 304, has an overall
//! timeout and a size limit, and decodes the character encoding from the BOM, Content-Type or the
//! XML declaration. Parsing turns RSS, Atom, RDF and JSON Feed into the same shape.

mod decode;
mod entities;
mod fetch;
mod parse;
mod tables;
mod text;
mod xml;

#[cfg(test)]
pub use decode::decode_body;
pub use fetch::{Redirect, Validators, fetch, header_text};
pub use parse::{Item, parse};
#[cfg(test)]
pub use text::html_to_text;
pub use text::{decode_entities, normalize_link};

/// Errors are named as in feedsmith (DetectError, ParseError, MalformedError), since the name
/// shows in the log.
pub type FeedError = crate::error::Error;

impl FeedError {
    /// XML that cannot be read.
    pub fn malformed(cause: &str) -> FeedError {
        FeedError::named("MalformedError", "Invalid feed format").with_cause(cause)
    }
}

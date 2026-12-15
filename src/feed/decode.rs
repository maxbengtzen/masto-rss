//! Character encodings: the BOM first, then Content-Type, then the XML declaration, otherwise
//! UTF-8. The decoding itself is `encoding_rs`.

use std::sync::LazyLock;

use encoding_rs::{Encoding, UTF_8, WINDOWS_1252};
use regex::Regex;

use crate::js;

static CHARSET: LazyLock<Regex> = LazyLock::new(|| {
    let s = js::SPACE_CLASS;
    Regex::new(&format!(r#"(?i)charset[{s}]*=[{s}]*"?([0-9A-Za-z_.:-]+)"#)).expect("charset regex")
});
static XML_ENCODING: LazyLock<Regex> = LazyLock::new(|| {
    let s = js::SPACE_CLASS;
    Regex::new(&format!(
        r#"^[{s}]*<\?(?i:xml)[^>]*(?-u:\b)(?i:encoding)[{s}]*=[{s}]*["']([0-9A-Za-z_.:-]+)["']"#
    ))
    .expect("encoding regex")
});

/// Decodes the response with any character encoding in the WHATWG Encoding Standard (what
/// browsers and TextDecoder support). An unknown label is decoded as UTF-8, just as in the
/// TypeScript version.
pub fn decode_body(b: &[u8], content_type: &str) -> String {
    let encoding = if let Some((encoding, _)) = Encoding::for_bom(b) {
        encoding
    } else {
        let label = if let Some(m) = CHARSET.captures(content_type) {
            m[1].to_string()
        } else {
            let head = WINDOWS_1252
                .decode_without_bom_handling(&b[..b.len().min(512)])
                .0;
            XML_ENCODING
                .captures(&head)
                .map_or_else(String::new, |m| m[1].to_string())
        };
        // The labels for the replacement encoding (ISO-2022-KR and others) would turn the whole
        // feed into a single replacement character; treat them as unknown.
        Encoding::for_label_no_replacement(label.as_bytes()).unwrap_or(UTF_8)
    };
    // Like TextDecoder, a BOM that matches the encoding is removed.
    encoding.decode_with_bom_removal(b).0.into_owned()
}

#[cfg(test)]
mod tests {
    use super::decode_body;

    #[test]
    fn encodings() {
        // windows-1251 (Cyrillic) and Shift_JIS, which were decoded as UTF-8 before encoding_rs.
        assert_eq!(
            decode_body(b"\xcf\xf0\xe8", "text/xml; charset=windows-1251"),
            "При"
        );
        assert_eq!(
            decode_body(
                b"<?xml version=\"1.0\" encoding=\"Shift_JIS\"?>\x93\xfa",
                ""
            ),
            "<?xml version=\"1.0\" encoding=\"Shift_JIS\"?>日"
        );
        // A label for the replacement encoding counts as unknown: UTF-8.
        assert_eq!(
            decode_body("å".as_bytes(), "text/xml; charset=iso-2022-kr"),
            "å"
        );
        // The BOM wins over the label and is removed.
        assert_eq!(
            decode_body(b"\xff\xfeh\0i\0", "text/xml; charset=utf-8"),
            "hi"
        );
        assert_eq!(
            decode_body(b"\xef\xbb\xbfhi", "text/xml; charset=latin1"),
            "hi"
        );
    }
}

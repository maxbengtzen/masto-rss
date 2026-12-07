//! Character encodings: the BOM first, then Content-Type, then the XML declaration, otherwise
//! UTF-8.

use std::sync::LazyLock;

use regex::Regex;

use crate::{js, weburl};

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

/// Decodes the response.
///
/// The character encodings are the common ones in feeds: UTF-8, UTF-16 and windows-1252 (which is
/// also what ISO-8859-1, latin1 and ascii mean in browsers and in TextDecoder), plus ISO-8859-15.
/// Others are decoded as UTF-8, just as an unknown character encoding was in the TypeScript
/// version.
pub fn decode_body(b: &[u8], content_type: &str) -> String {
    let label = if b.starts_with(&[0xEF, 0xBB, 0xBF]) {
        "utf-8".to_string()
    } else if b.starts_with(&[0xFF, 0xFE]) {
        "utf-16le".to_string()
    } else if b.starts_with(&[0xFE, 0xFF]) {
        "utf-16be".to_string()
    } else if let Some(m) = CHARSET.captures(content_type) {
        m[1].to_string()
    } else {
        let head = decode_single_byte(&b[..b.len().min(512)], &WINDOWS_1252);
        XML_ENCODING
            .captures(&head)
            .map_or_else(|| "utf-8".to_string(), |m| m[1].to_string())
    };
    match encoding_for(&label) {
        "utf-16le" => decode_utf16(b, false),
        "utf-16be" => decode_utf16(b, true),
        "windows-1252" => decode_single_byte(b, &WINDOWS_1252),
        "iso-8859-15" => decode_single_byte(b, &ISO_8859_15),
        // TextDecoder strips a leading BOM.
        _ => weburl::decode_utf8(b.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(b)),
    }
}

/// The character encoding for a label according to the WHATWG Encoding Standard.
fn encoding_for(label: &str) -> &'static str {
    match js::trim(label).to_lowercase().as_str() {
        "unicode-1-1-utf-8" | "unicode11utf8" | "unicode20utf8" | "utf-8" | "utf8"
        | "x-unicode20utf8" => "utf-8",
        "csunicode" | "iso-10646-ucs-2" | "ucs-2" | "unicode" | "unicodefeff" | "utf-16"
        | "utf-16le" => "utf-16le",
        "unicodefffe" | "utf-16be" => "utf-16be",
        "ansi_x3.4-1968" | "ascii" | "cp1252" | "cp819" | "csisolatin1" | "ibm819"
        | "iso-8859-1" | "iso-ir-100" | "iso8859-1" | "iso88591" | "iso_8859-1"
        | "iso_8859-1:1987" | "l1" | "latin1" | "us-ascii" | "windows-1252" | "x-cp1252" => {
            "windows-1252"
        }
        "csisolatin9" | "iso-8859-15" | "iso8859-15" | "iso885915" | "iso_8859-15" | "l9" => {
            "iso-8859-15"
        }
        _ => "utf-8",
    }
}

fn decode_utf16(b: &[u8], big_endian: bool) -> String {
    // TextDecoder strips a BOM that matches the byte order.
    let bom: &[u8] = if big_endian {
        &[0xFE, 0xFF]
    } else {
        &[0xFF, 0xFE]
    };
    let b = b.strip_prefix(bom).unwrap_or(b);
    let units = b.as_chunks::<2>().0.iter().map(|p| {
        if big_endian {
            u16::from_be_bytes([p[0], p[1]])
        } else {
            u16::from_le_bytes([p[0], p[1]])
        }
    });
    let mut s: String = char::decode_utf16(units)
        .map(|r| r.unwrap_or('\u{FFFD}'))
        .collect();
    if b.len() % 2 == 1 {
        s.push('\u{FFFD}');
    }
    s
}

fn decode_single_byte(b: &[u8], high: &[char; 128]) -> String {
    b.iter()
        .map(|&c| {
            if c < 0x80 {
                c as char
            } else {
                high[(c - 0x80) as usize]
            }
        })
        .collect()
}

/// The characters for 0x80–0xFF in windows-1252.
static WINDOWS_1252: [char; 128] = {
    const LOW: [u32; 32] = [
        0x20AC, 0x81, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160,
        0x2039, 0x0152, 0x8D, 0x017D, 0x8F, 0x90, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013,
        0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x9D, 0x017E, 0x0178,
    ];
    let mut t = ['\0'; 128];
    let mut i = 0;
    while i < 128 {
        let cp = if i < 32 { LOW[i] } else { 0x80 + i as u32 };
        t[i] = match char::from_u32(cp) {
            Some(c) => c,
            None => '\u{FFFD}',
        };
        i += 1;
    }
    t
};

/// ISO-8859-1 with the euro sign and a few French and Finnish letters.
static ISO_8859_15: [char; 128] = {
    let mut t = ['\0'; 128];
    let mut i = 0;
    while i < 128 {
        let cp = match 0x80 + i as u32 {
            0xA4 => 0x20AC,
            0xA6 => 0x0160,
            0xA8 => 0x0161,
            0xB4 => 0x017D,
            0xB8 => 0x017E,
            0xBC => 0x0152,
            0xBD => 0x0153,
            0xBE => 0x0178,
            c => c,
        };
        t[i] = match char::from_u32(cp) {
            Some(c) => c,
            None => '\u{FFFD}',
        };
        i += 1;
    }
    t
};

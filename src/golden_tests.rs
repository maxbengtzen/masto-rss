//! The golden files are the TypeScript version's outputs, recorded before the rewrites (see
//! testdata/golden/README.md). This version must produce the same.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;
use serde_json::Value;

use crate::feed::{decode_body, decode_entities, html_to_text, normalize_link, parse};
use crate::format::{Fields, Limits, defuse_mentions, graphemes, length, render};
use crate::testutil::{self, golden, read_json, testdata};
use crate::{js, poll, status, store, weburl};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Text {
    normalize_link: Vec<Link>,
    resolve: Vec<Resolve>,
    decode_entities: Vec<Html>,
    html_to_text: Vec<Html>,
    decode_body: Vec<Body>,
    dates: Vec<Date>,
    ago: Vec<Ago>,
    days_ago: Vec<DaysAgo>,
    post_id: Vec<PostId>,
}
#[derive(Deserialize)]
struct Link {
    link: String,
    key: String,
}
#[derive(Deserialize)]
struct Resolve {
    base: String,
    link: String,
    href: Option<String>,
}
#[derive(Deserialize)]
struct Html {
    html: String,
    text: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Body {
    hex: String,
    content_type: Option<String>,
    text: String,
}
#[derive(Deserialize)]
struct Date {
    text: String,
    ms: Option<i64>,
}
#[derive(Deserialize)]
struct Ago {
    delta: i64,
    text: String,
}
#[derive(Deserialize)]
struct DaysAgo {
    now: i64,
    date: String,
    text: String,
}
#[derive(Deserialize)]
struct PostId {
    feed: String,
    key: String,
    id: String,
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

#[test]
fn text() {
    let _tz = testutil::stockholm();
    let g: Text = golden("text.json");
    let mut failures = Vec::new();
    for c in &g.normalize_link {
        let got = normalize_link(&c.link);
        if got != c.key {
            failures.push(format!(
                "normalize_link({:?}) = {got:?}, want {:?}",
                c.link, c.key
            ));
        }
    }
    for c in &g.resolve {
        let got = weburl::parse_ref(&c.link, &c.base).ok().map(String::from);
        if got != c.href {
            failures.push(format!(
                "new URL({:?}, {:?}) = {got:?}, want {:?}",
                c.link, c.base, c.href
            ));
        }
    }
    for c in &g.decode_entities {
        let got = decode_entities(&c.html);
        if got != c.text {
            failures.push(format!(
                "decode_entities({:?}) = {got:?}, want {:?}",
                c.html, c.text
            ));
        }
    }
    for c in &g.html_to_text {
        let got = html_to_text(&c.html);
        if got != c.text {
            failures.push(format!(
                "html_to_text({:?}) = {got:?}, want {:?}",
                c.html, c.text
            ));
        }
    }
    for c in &g.decode_body {
        let got = decode_body(&unhex(&c.hex), c.content_type.as_deref().unwrap_or(""));
        if got != c.text {
            failures.push(format!(
                "decode_body({}) = {got:?}, want {:?}",
                c.hex, c.text
            ));
        }
    }
    for c in &g.dates {
        let got = js::parse_date(&c.text);
        if got != c.ms {
            failures.push(format!(
                "Date.parse({:?}) = {got:?}, want {:?}",
                c.text, c.ms
            ));
        }
    }
    let now = 1_792_929_600_000; // 2026-10-26 12:00 UTC
    for c in &g.ago {
        let got = status::ago(now - c.delta, now);
        if got != c.text {
            failures.push(format!("ago({}) = {got:?}, want {:?}", c.delta, c.text));
        }
    }
    for c in &g.days_ago {
        let got = status::days_ago_date(&c.date, c.now);
        if got != c.text {
            failures.push(format!(
                "days_ago({:?}, {}) = {got:?}, want {:?}",
                c.date, c.now, c.text
            ));
        }
    }
    for c in &g.post_id {
        let got = poll::post_id(&c.feed, &c.key);
        if got != c.id {
            failures.push(format!(
                "post_id({:?}, {:?}) = {got}, want {}",
                c.feed, c.key, c.id
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Parsed feeds: every fixture as JSON, regardless of key order.
fn feeds_golden(golden_file: &Path, fixtures: &Path, min_feeds: usize) {
    let _tz = testutil::stockholm();
    let golden: BTreeMap<String, Value> = read_json(&golden_file.to_path_buf());
    assert!(golden.len() >= min_feeds, "too few feeds: {}", golden.len());
    let mut failures = Vec::new();
    for (file, mut want) in golden {
        let b = std::fs::read(fixtures.join(&file)).expect("fixture");
        let content_type = if file.ends_with(".json") {
            "application/feed+json"
        } else {
            "application/rss+xml"
        };
        let got = match parse(
            &decode_body(&b, content_type),
            &format!("https://example.com/feeds/{file}"),
        ) {
            Ok(parsed) => serde_json::to_value(parsed).expect("json"),
            Err(e) => serde_json::json!({"error": format!("{}: {}", e.name, e.msg)}),
        };
        // The cause of a MalformedError is the parser's own text and is not compared.
        if let Some(m) = want.as_object_mut() {
            m.remove("cause");
        }
        if got != want {
            failures.push(format!(
                "{file}:\ngot  {}\nwant {}",
                serde_json::to_string_pretty(&got).unwrap(),
                serde_json::to_string_pretty(&want).unwrap()
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn feeds() {
    feeds_golden(
        &testdata(&["golden", "feeds.json"]),
        &testdata(&["fixtures"]),
        18,
    );
}

/// Saved real feeds, local only.
#[test]
fn feeds_local() {
    if let Some(dir) = testutil::local() {
        feeds_golden(
            &dir.join("golden").join("feeds.json"),
            &dir.join("fixtures"),
            1,
        );
    }
}

#[derive(Deserialize)]
struct Format {
    render: Vec<RenderCase>,
    lengths: Vec<LengthCase>,
}
#[derive(Deserialize)]
struct RenderCase {
    template: String,
    fields: GoldenFields,
    limits: GoldenLimits,
    out: String,
    length: usize,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct GoldenFields {
    title: String,
    link: String,
    summary: String,
    author: String,
    feed: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoldenLimits {
    max_characters: usize,
    #[serde(default)]
    characters_per_url: usize,
}
#[derive(Deserialize)]
struct LengthCase {
    text: String,
    length: usize,
    graphemes: usize,
    defused: String,
}

const MASTODON: Limits = Limits {
    max_characters: 500,
    characters_per_url: 23,
};

fn format_golden(path: &Path) {
    let g: Format = read_json(&path.to_path_buf());
    assert!(g.render.len() >= 100 || !path.starts_with(testdata(&["golden"])));
    let mut failures = Vec::new();
    for c in &g.render {
        let limits = Limits {
            max_characters: c.limits.max_characters,
            characters_per_url: c.limits.characters_per_url,
        };
        let f = &c.fields;
        let fields = Fields {
            title: f.title.clone(),
            link: f.link.clone(),
            summary: f.summary.clone(),
            author: f.author.clone(),
            feed: f.feed.clone(),
        };
        let got = render(&c.template, &fields, limits);
        if got != c.out {
            failures.push(format!(
                "render({:?}, {limits:?})\ngot  {got:?}\nwant {:?}",
                c.template, c.out
            ));
        } else if length(&got, limits) != c.length {
            failures.push(format!(
                "length({got:?}) = {}, want {}",
                length(&got, limits),
                c.length
            ));
        }
    }
    let plain = Limits {
        max_characters: 500,
        characters_per_url: 0,
    };
    for c in &g.lengths {
        if length(&c.text, MASTODON) != c.length
            || length(&c.text, plain) != c.graphemes
            || defuse_mentions(&c.text) != c.defused
        {
            failures.push(format!("lengths of {:?}", c.text));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn format() {
    format_golden(&testdata(&["golden", "format.json"]));
}

/// Text from saved real feeds, local only.
#[test]
fn format_local() {
    if let Some(dir) = testutil::local() {
        format_golden(&dir.join("golden").join("format.json"));
    }
}

/// Grapheme clusters must follow Unicode's own test cases for the same version.
#[test]
fn grapheme_break_conformance() {
    let text = std::fs::read_to_string(testdata(&["unicode", "GraphemeBreakTest.txt"])).unwrap();
    let mut n = 0;
    for line in text.lines() {
        let line = line.split('#').next().unwrap().trim();
        if line.is_empty() {
            continue;
        }
        let (mut want, mut cluster, mut input) = (Vec::new(), String::new(), String::new());
        for field in line.split_whitespace().skip(1) {
            match field {
                "÷" => want.push(std::mem::take(&mut cluster)),
                "×" => {}
                hex => {
                    let c = char::from_u32(u32::from_str_radix(hex, 16).unwrap()).unwrap();
                    cluster.push(c);
                    input.push(c);
                }
            }
        }
        assert_eq!(graphemes(&input), want, "{line}");
        n += 1;
    }
    assert!(n >= 500, "too few test cases: {n}");
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Schema {
    user_version: i64,
    objects: Vec<Value>,
}

/// The schema must be the same as the TypeScript version's, so existing databases open as is.
#[test]
fn schema() {
    let want: Schema = golden("schema.json");
    let st = store::Store::open(":memory:").unwrap();
    let db = st.lock();
    assert_eq!(db.user_version().unwrap(), want.user_version);
    let mut stmt = db
        .raw()
        .prepare("select type, name, tbl_name, sql from sqlite_schema order by name")
        .unwrap();
    let got: Vec<Value> = stmt
        .query_map([], |r| {
            Ok(serde_json::json!({
                "type": r.get::<_, String>(0)?,
                "name": r.get::<_, String>(1)?,
                "tbl_name": r.get::<_, String>(2)?,
                "sql": r.get::<_, Option<String>>(3)?,
            }))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(got, want.objects);
}

#[test]
fn js_helpers() {
    for (n, want) in [
        (0.0, "0"),
        (2.0, "2"),
        (1.5, "1.5"),
        (1.5e21, "1.5e+21"),
        (1e-7, "1e-7"),
        (123456789012.0, "123456789012"),
        (-3.0, "-3"),
    ] {
        assert_eq!(js::format_number(n), want);
    }
    assert_eq!(js::trim("\u{FEFF}\u{A0} hi\u{3000}\n"), "hi");
    assert_eq!(js::trim("\u{85}hi"), "\u{85}hi");
    assert_eq!(js::slice16("a😀b", 0, 2), "a\u{FFFD}");
    assert_eq!(js::slice16("a😀b", 0, 200), "a😀b");
    assert_eq!(
        js::encode_uri_component("a b/ö!~*'()"),
        "a%20b%2F%C3%B6!~*'()"
    );
}

#[test]
fn url_parts_and_utf8() {
    let u = weburl::parse("HTTPS://Mastodon.Example:443/").unwrap();
    assert_eq!(
        (weburl::origin(&u), u.path(), weburl::search(&u)),
        ("https://mastodon.example".into(), "/", "")
    );
    let u = weburl::parse("http://[::1]:8443/x?y").unwrap();
    assert_eq!(
        (
            weburl::origin(&u),
            weburl::host_port(&u),
            weburl::search(&u)
        ),
        ("http://[::1]:8443".into(), "[::1]:8443", "?y")
    );
    for (input, want) in [
        (&b"\xe2\x82<"[..], "\u{FFFD}<"),
        (b"\xc3(", "\u{FFFD}("),
        (b"\xf0\x9f\x98\xff", "\u{FFFD}\u{FFFD}"),
        (b"\xc0\xaf", "\u{FFFD}\u{FFFD}"),
        (b"\xed\xa0\x80", "\u{FFFD}\u{FFFD}\u{FFFD}"),
        (b"\xe2\x82\xac", "€"),
        (b"\xf0\x9f\x98\x80x", "😀x"),
    ] {
        assert_eq!(String::from_utf8_lossy(input), want);
    }
}

//! Grapheme clusters per UAX #29 (what you see as one character), like Intl.Segmenter in the
//! TypeScript version. The tables come from the same Unicode version as Node's ICU.

use super::tables::PROP_RANGES;

// Properties per character: Grapheme_Cluster_Break in the four lowest bits, Extended_Pictographic
// and Indic_Conjunct_Break in the others.
const CR: u8 = 1;
const LF: u8 = 2;
const CONTROL: u8 = 3;
const EXTEND: u8 = 4;
const ZWJ: u8 = 5;
const RI: u8 = 6;
const PREPEND: u8 = 7;
const SPACING_MARK: u8 = 8;
const L: u8 = 9;
const V: u8 = 10;
const T: u8 = 11;
const LV: u8 = 12;
const LVT: u8 = 13;

const EXT_PICT: u8 = 1 << 4;
const INCB_MASK: u8 = 3 << 5;
const INCB_LINKER: u8 = 1 << 5;
const INCB_CONSONANT: u8 = 2 << 5;
const INCB_EXTEND: u8 = 3 << 5;

fn props(c: char) -> u8 {
    let r = c as u32;
    if r < 0x80 {
        // ASCII: only control characters, CR and LF have properties.
        return match c {
            '\r' => CR,
            '\n' => LF,
            _ if r < 0x20 || r == 0x7F => CONTROL,
            _ => 0,
        };
    }
    let i = PROP_RANGES.partition_point(|&(_, hi, _)| hi < r);
    match PROP_RANGES.get(i) {
        Some(&(lo, _, p)) if lo <= r => p,
        _ => 0,
    }
}

/// The length in bytes of the first grapheme cluster in `s`.
fn next_boundary(s: &str) -> usize {
    let mut chars = s.char_indices();
    let Some((_, first)) = chars.next() else {
        return 0;
    };
    let prev = props(first);
    let mut prev_gcb = prev & 0x0F;
    // State for GB11 (emoji with ZWJ), GB12/13 (flags) and GB9c (Indic conjuncts).
    let mut emoji = prev & EXT_PICT != 0;
    let mut emoji_zwj = false;
    let mut ri = usize::from(prev_gcb == RI);
    let mut conjunct = prev & INCB_MASK == INCB_CONSONANT;
    let mut linker = false;

    for (i, c) in chars {
        let p = props(c);
        let gcb = p & 0x0F;
        let incb = p & INCB_MASK;
        if is_boundary(prev_gcb, gcb, p, emoji_zwj, ri, conjunct && linker) {
            return i;
        }
        // Update the state after the character.
        if p & EXT_PICT != 0 {
            (emoji, emoji_zwj) = (true, false);
        } else if gcb == EXTEND && emoji && !emoji_zwj {
        } else if gcb == ZWJ && emoji && !emoji_zwj {
            emoji_zwj = true;
        } else {
            (emoji, emoji_zwj) = (false, false);
        }
        ri = if gcb == RI { ri + 1 } else { 0 };
        if incb == INCB_CONSONANT {
            (conjunct, linker) = (true, false);
        } else if conjunct && incb == INCB_LINKER {
            linker = true;
        } else if conjunct && incb == INCB_EXTEND {
        } else {
            (conjunct, linker) = (false, false);
        }
        prev_gcb = gcb;
    }
    s.len()
}

fn is_boundary(
    prev: u8,
    next: u8,
    next_props: u8,
    emoji_zwj: bool,
    ri: usize,
    conjunct_linker: bool,
) -> bool {
    if prev == CR && next == LF {
        return false; // GB3
    }
    if matches!(prev, CONTROL | CR | LF) || matches!(next, CONTROL | CR | LF) {
        return true; // GB4, GB5
    }
    if prev == L && matches!(next, L | V | LV | LVT) // GB6
        || matches!(prev, LV | V) && matches!(next, V | T) // GB7
        || matches!(prev, LVT | T) && next == T // GB8
        || matches!(next, EXTEND | ZWJ | SPACING_MARK) // GB9, GB9a
        || prev == PREPEND // GB9b
        || conjunct_linker && next_props & INCB_MASK == INCB_CONSONANT // GB9c
        || emoji_zwj && prev == ZWJ && next_props & EXT_PICT != 0 // GB11
        || prev == RI && next == RI && ri % 2 == 1
    // GB12, GB13
    {
        return false;
    }
    true // GB999
}

/// Splits the text into grapheme clusters.
pub fn graphemes(mut s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    while !s.is_empty() {
        let n = next_boundary(s);
        out.push(&s[..n]);
        s = &s[n..];
    }
    out
}

/// Counts grapheme clusters without storing them.
pub fn count(mut s: &str) -> usize {
    let mut n = 0;
    while !s.is_empty() {
        s = &s[next_boundary(s)..];
        n += 1;
    }
    n
}

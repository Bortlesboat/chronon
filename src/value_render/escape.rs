//! Python-repr escaping for scalar bodies.
//!
//! A display concern, so it lives in the CLI: turn a code point or byte into its
//! printable, terminal-safe form and report the rendered width so the fitter can
//! budget without materializing the escaped text.

use std::fmt::Write;

/// Escape one byte: named escapes for `\n\r\t\\\"`, `\xNN` for anything outside
/// printable ASCII. Shared by the `bytes` path and the `str` ASCII path so they
/// can't drift apart.
pub(super) fn push_escaped_byte_with_quote(out: &mut String, b: u8, quote: char) {
    match b {
        b'\\' => out.push_str("\\\\"),
        b'"' if quote == '"' => out.push_str("\\\""),
        b'\'' if quote == '\'' => out.push_str("\\'"),
        b'\n' => out.push_str("\\n"),
        b'\r' => out.push_str("\\r"),
        b'\t' => out.push_str("\\t"),
        b' '..=b'~' => out.push(char::from(b)),
        _ => {
            let _ = write!(out, "\\x{b:02x}");
        }
    }
}

/// True if a non-ASCII codepoint would mislead, hide, or corrupt terminal
/// output. `char::escape_debug` escapes exactly Rust's non-printable set
/// (Cc/Cf/Cs/Co/Cn/Z*: C1 controls, BiDi overrides, zero-width, separators,
/// BOM, tag chars) — so a second item past the first means "would escape".
fn is_evil_codepoint(ch: char) -> bool {
    let mut iter = ch.escape_debug();
    iter.next();
    iter.next().is_some()
}

/// Python-repr conventions: `\xNN` for U+0000..U+00FF, `\uNNNN` for the BMP,
/// `\UNNNNNNNN` for the supplementary planes.
fn write_unicode_escape(out: &mut String, ch: char) {
    let cp = ch as u32;
    if cp <= 0xFF {
        let _ = write!(out, "\\x{cp:02x}");
    } else if cp <= 0xFFFF {
        let _ = write!(out, "\\u{cp:04x}");
    } else {
        let _ = write!(out, "\\U{cp:08x}");
    }
}

pub(super) fn push_escaped_char(out: &mut String, ch: char, quote: char) {
    if ch.is_ascii() {
        push_escaped_byte_with_quote(out, ch as u8, quote);
    } else if is_evil_codepoint(ch) {
        write_unicode_escape(out, ch);
    } else {
        out.push(ch);
    }
}

/// Rendered width (in chars) of one char after escaping for `quote`.
///
/// Arithmetic mirror of [`push_escaped_char`]
pub(super) fn escaped_char_width(ch: char, quote: char) -> usize {
    if ch.is_ascii() {
        escaped_byte_width(ch as u8, quote)
    } else if is_evil_codepoint(ch) {
        // `\xNN` / `\uNNNN` / `\UNNNNNNNN`, per `write_unicode_escape`.
        match ch as u32 {
            0..=0xFF => 4,
            0x100..=0xFFFF => 6,
            _ => 10,
        }
    } else {
        // A visible non-ASCII codepoint renders verbatim: one column.
        1
    }
}

/// Rendered width (in chars) of one byte after escaping for `quote`.
///
/// Arithmetic mirror of [`push_escaped_byte_with_quote`]; see
/// [`escaped_char_width`] for the anti-drift cross-check.
pub(super) fn escaped_byte_width(b: u8, quote: char) -> usize {
    match b {
        b'\\' => 2,
        b'"' if quote == '"' => 2,
        b'\'' if quote == '\'' => 2,
        b'\n' | b'\r' | b'\t' => 2,
        b' '..=b'~' => 1,
        // `\xNN`
        _ => 4,
    }
}

/// Escape a UTF-8 string for display inside `quote` (evil-codepoint aware).
pub(super) fn escape_str(s: &str, quote: char) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        push_escaped_char(&mut out, ch, quote);
    }
    out
}

/// Escape raw octets for display inside `quote` (each byte independently).
pub(super) fn escape_bytes(bytes: &[u8], quote: char) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        push_escaped_byte_with_quote(&mut out, b, quote);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value_render::marker::chars_count;

    /// One-char string from a codepoint — keeps the source ASCII-clean.
    fn one(cp: u32) -> String {
        char::from_u32(cp).expect("valid codepoint").to_string()
    }

    #[test]
    fn escape_bytes_printable() {
        assert_eq!(escape_bytes(b"Hello", '"'), "Hello");
    }

    #[test]
    fn escape_bytes_non_printable_is_hex_escaped() {
        assert_eq!(escape_bytes(&[0xff, 0x00, b'A'], '"'), "\\xff\\x00A");
    }

    #[test]
    fn escape_str_neutralizes_every_evil_codepoint() {
        // ASCII controls, the C1 block, zero-width / BiDi / line separators, BOM,
        // tag chars. Asserts the raw char doesn't survive and an escape appears.
        let evil: &[u32] = &[
            0x00, 0x07, 0x1b, 0x7f, 0x80, 0x85, 0x9b, 0x9f, 0x200b, 0x200e, 0x200f, 0x2028, 0x2029,
            0x202a, 0x202e, 0x2060, 0x2066, 0x2069, 0xfeff, 0xe0001, 0xe007f,
        ];
        for &cp in evil {
            let raw = char::from_u32(cp).unwrap();
            let got = escape_str(&one(cp), '"');
            assert!(!got.contains(raw), "U+{cp:04X} smuggled in raw: {got:?}");
            assert!(got.contains('\\'), "U+{cp:04X} got no escape: {got:?}");
        }
    }

    #[test]
    fn escape_str_matches_python_repr_and_lets_visible_chars_through() {
        assert_eq!(escape_str(&one(0x07), '"'), r"\x07");
        assert_eq!(escape_str(&one(0x9b), '"'), r"\x9b");
        // RLO (an evil BiDi override) escapes to a text token, never raw.
        assert_eq!(escape_str(&one(0x202e), '"'), r"\u202e");
        assert_eq!(escape_str(&one(0xe007f), '"'), r"\U000e007f");
        // Visible non-Latin and printable Latin-1 pass through.
        assert_eq!(
            escape_str("café 中 🦀 \u{00a9}", '"'),
            "café 中 🦀 \u{00a9}"
        );
        // Quote/backslash still get their named escapes.
        assert_eq!(escape_str("a\"b\\c", '"'), r#"a\"b\\c"#);
        assert_eq!(escape_str("can't", '\''), r"can\'t");
    }

    #[test]
    fn ascii_byte_and_str_escape_widths_match() {
        for ch in ['A', '~', ' ', '\n', '\t'] {
            assert_eq!(
                escaped_byte_width(ch as u8, '"'),
                escaped_char_width(ch, '"'),
                "width mismatch for {ch:?}"
            );
        }
        assert_eq!(escaped_byte_width(0xff, '"'), 4);
    }

    /// The arithmetic width helpers must equal the width of the actually-rendered
    /// escape for every input, under both quote styles. This is what lets
    /// `escaped_*_width` skip the per-char allocation without risking drift.
    #[test]
    fn escaped_widths_match_rendering() {
        fn rendered_char_width(ch: char, quote: char) -> usize {
            let mut buf = String::new();
            push_escaped_char(&mut buf, ch, quote);
            chars_count(&buf)
        }
        fn rendered_byte_width(b: u8, quote: char) -> usize {
            let mut buf = String::new();
            push_escaped_byte_with_quote(&mut buf, b, quote);
            chars_count(&buf)
        }

        for quote in ['"', '\''] {
            // Every byte.
            for b in 0u8..=255 {
                assert_eq!(
                    escaped_byte_width(b, quote),
                    rendered_byte_width(b, quote),
                    "byte 0x{b:02x} quote {quote:?}"
                );
            }
            // A spread of codepoints: ASCII, Latin-1, BMP, evil, astral.
            let cps = [
                0x00u32, 0x07, 0x1b, 0x22, 0x27, 0x41, 0x7e, 0x7f, 0xa9, 0xff, 0x200b, 0x202e,
                0x4e2d, 0xfeff, 0x1f980, 0xe007f,
            ];
            for cp in cps {
                let ch = char::from_u32(cp).expect("valid codepoint");
                assert_eq!(
                    escaped_char_width(ch, quote),
                    rendered_char_width(ch, quote),
                    "U+{cp:04X} quote {quote:?}"
                );
            }
        }
    }
}

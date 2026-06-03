use std::fmt::Write;

/// Escape one byte: named escapes for `\n\r\t\\\"`, `\xNN` for anything
/// outside printable ASCII. Shared by the `bytes` path and the `str` ASCII
/// path so they can't drift apart.
fn push_escaped_byte_with_quote(out: &mut String, b: u8, quote: char) {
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

fn push_escaped_byte(out: &mut String, b: u8) {
    push_escaped_byte_with_quote(out, b, '"');
}

/// True if a non-ASCII codepoint is "evil" — would mislead, hide, or corrupt
/// terminal output. `char::escape_debug` uses Rust's internal printability
/// table (Cc/Cf/Cs/Co/Cn/Z*), which is exactly the set we care about: C1
/// controls, BiDi overrides, zero-width, line/paragraph separators, BOM,
/// tag chars. We peek one item past the first to detect "would escape".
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

fn push_escaped_char(out: &mut String, ch: char, quote: char) {
    if ch.is_ascii() {
        push_escaped_byte_with_quote(out, ch as u8, quote);
    } else if is_evil_codepoint(ch) {
        write_unicode_escape(out, ch);
    } else {
        out.push(ch);
    }
}

pub fn escape_and_quote_string(s: &str) -> String {
    escape_and_quote_with(s, '"')
}

pub fn escape_and_single_quote_string(s: &str) -> String {
    escape_and_quote_with(s, '\'')
}

fn escape_and_quote_with(s: &str, quote: char) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        push_escaped_char(&mut out, ch, quote);
    }
    out.push(quote);
    out
}

pub fn format_bytes(bytes: Vec<u8>) -> String {
    let mut out = String::from("b\"");
    for b in bytes {
        push_escaped_byte(&mut out, b);
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::{escape_and_quote_string, escape_and_single_quote_string, format_bytes};

    /// One-char string from a codepoint — keeps the source ASCII-clean.
    fn one(cp: u32) -> String {
        char::from_u32(cp).expect("valid codepoint").to_string()
    }

    #[test]
    fn test_format_bytes_printable() {
        assert_eq!(format_bytes(b"Hello".to_vec()), "b\"Hello\"");
    }

    #[test]
    fn test_format_bytes_non_printable_is_hex_escaped() {
        assert_eq!(format_bytes(vec![0xff, 0x00, b'A']), "b\"\\xff\\x00A\"");
    }

    #[test]
    fn test_escape_and_quote_string_neutralizes_every_evil_codepoint() {
        // The rogues' gallery: ASCII controls, the C1 block (8-bit CSI hiding
        // under a bigger hat), zero-width / BiDi / line separators, BOM, tag
        // chars. Asserts raw char doesn't appear and *something* escape-shaped
        // does — exact format pinned in the next test.
        let evil: &[(u32, &str)] = &[
            (0x00, "NUL"),
            (0x07, "BEL"),
            (0x1b, "ESC"),
            (0x7f, "DEL"),
            (0x80, "C1 PAD"),
            (0x85, "NEL"),
            (0x9b, "8-bit CSI"),
            (0x9f, "C1 APC"),
            (0x200b, "ZWSP"),
            (0x200e, "LRM"),
            (0x200f, "RLM"),
            (0x2028, "LINE SEP"),
            (0x2029, "PARA SEP"),
            (0x202a, "LRE"),
            (0x202e, "RLO"),
            (0x2060, "WJ"),
            (0x2066, "LRI"),
            (0x2069, "PDI"),
            (0xfeff, "BOM"),
            (0xe0001, "LANGUAGE TAG"),
            (0xe007f, "TAG CANCEL"),
        ];
        for &(cp, label) in evil {
            let raw = char::from_u32(cp).unwrap();
            let got = escape_and_quote_string(&one(cp));
            assert!(
                !got.contains(raw),
                "U+{cp:04X} {label} smuggled in raw: {got:?}"
            );
            assert!(
                got[1..got.len() - 1].contains('\\'),
                "U+{cp:04X} {label} got no escape: {got:?}"
            );
        }
    }

    #[test]
    fn test_escape_format_matches_python_repr_and_lets_visible_chars_through() {
        // One pin from each width tier of Python's repr conventions.
        assert_eq!(escape_and_quote_string(&one(0x07)), r#""\x07""#);
        assert_eq!(escape_and_quote_string(&one(0x9b)), r#""\x9b""#);
        assert_eq!(escape_and_quote_string(&one(0x202e)), r#""\u202e""#);
        assert_eq!(escape_and_quote_string(&one(0xe007f)), r#""\U000e007f""#);
        // Visible non-Latin and printable Latin-1 pass through.
        assert_eq!(
            escape_and_quote_string("café 中 🦀 \u{00a9}"),
            "\"café 中 🦀 \u{00a9}\""
        );
        // Quote/backslash still get their named escapes.
        assert_eq!(escape_and_quote_string("a\"b\\c"), r#""a\"b\\c""#);
    }

    #[test]
    fn test_single_quote_string_repr() {
        // GIVEN
        let raw = "can't\\nstop";

        // WHEN
        let rendered = escape_and_single_quote_string(raw);

        // THEN
        assert_eq!(rendered, "'can\\'t\\\\nstop'");
    }
}

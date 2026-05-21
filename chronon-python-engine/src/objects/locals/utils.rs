use std::fmt::Write;

/// Emit one byte using Python-repr conventions: named escapes for the common
/// whitespace/quote/backslash trio, `\xNN` for anything non-printable.
/// Used by both string and bytes formatters so they stay in lockstep — raw
/// control bytes in either form can corrupt the dump's own terminal output
/// (ANSI escapes recolor, BEL beeps, NUL truncates log parsers).
fn push_escaped_byte(out: &mut String, b: u8) {
    match b {
        b'\\' => out.push_str("\\\\"),
        b'"' => out.push_str("\\\""),
        b'\n' => out.push_str("\\n"),
        b'\r' => out.push_str("\\r"),
        b'\t' => out.push_str("\\t"),
        b' '..=b'~' => out.push(char::from(b)),
        _ => {
            let _ = write!(out, "\\x{b:02x}");
        }
    }
}

pub fn escape_and_quote_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        if ch.is_ascii() {
            push_escaped_byte(&mut out, ch as u8);
        } else {
            out.push(ch);
        }
    }
    out.push('"');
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
    use super::{escape_and_quote_string, format_bytes};

    #[test]
    fn test_format_bytes_printable() {
        assert_eq!(format_bytes(b"Hello".to_vec()), "b\"Hello\"");
    }

    #[test]
    fn test_format_bytes_non_printable_is_hex_escaped() {
        assert_eq!(format_bytes(vec![0xff, 0x00, b'A']), "b\"\\xff\\x00A\"");
    }

    #[test]
    fn test_escape_and_quote_string_escapes_control_chars() {
        // NUL, BEL, ESC, backspace, DEL: must not leak into terminal output.
        assert_eq!(
            escape_and_quote_string("before\x00after"),
            r#""before\x00after""#
        );
        assert_eq!(
            escape_and_quote_string("\x1b[31mRED\x1b[0m"),
            r#""\x1b[31mRED\x1b[0m""#
        );
        assert_eq!(escape_and_quote_string("ring\x07bell"), r#""ring\x07bell""#);
        assert_eq!(escape_and_quote_string("\x7f"), r#""\x7f""#);
    }
}

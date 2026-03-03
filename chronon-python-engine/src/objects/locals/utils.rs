pub fn escape_and_quote_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

pub fn format_bytes(bytes: Vec<u8>) -> String {
    let mut out = String::from("b\"");
    for b in bytes {
        match b {
            b'\\' => out.push_str("\\\\"),
            b'"' => out.push_str("\\\""),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            b' '..=b'~' => out.push(char::from(b)),
            _ => out.push_str(&format!("\\x{b:02x}")),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::format_bytes;

    #[test]
    fn test_format_bytes_printable() {
        assert_eq!(format_bytes(b"Hello".to_vec()), "b\"Hello\"");
    }

    #[test]
    fn test_format_bytes_non_printable_is_hex_escaped() {
        assert_eq!(format_bytes(vec![0xff, 0x00, b'A']), "b\"\\xff\\x00A\"");
    }
}

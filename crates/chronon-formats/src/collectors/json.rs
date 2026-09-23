use std::fmt::Display;
use std::io::{self, Write};

/// Comma placement for a JSON array or object being streamed element by
/// element. Call [`Separator::next`] before writing each element: it writes a
/// comma for every call but the first.
#[derive(Default)]
pub(super) struct Separator(bool);

impl Separator {
    #[inline]
    pub(super) fn next(&mut self, writer: &mut impl Write) -> io::Result<()> {
        if std::mem::replace(&mut self.0, true) {
            writer.write_all(b",")?;
        }
        Ok(())
    }
}

/// Write `items` as comma-separated JSON array elements (no surrounding
/// brackets), rendering each one with `write_item`.
#[inline]
pub(super) fn write_elements<W: Write, T>(
    writer: &mut W,
    items: impl IntoIterator<Item = T>,
    mut write_item: impl FnMut(&mut W, T) -> io::Result<()>,
) -> io::Result<()> {
    let mut separator = Separator::default();
    for item in items {
        separator.next(writer)?;
        write_item(writer, item)?;
    }
    Ok(())
}

/// Write a comma-separated JSON array of `Display` values (no surrounding brackets).
#[inline]
pub(super) fn write_display_array<T: Display>(
    writer: &mut impl Write,
    arr: &[T],
) -> io::Result<()> {
    write_elements(writer, arr, |writer, v| write!(writer, "{v}"))
}

/// Write a comma-separated JSON array of optional `Display` values, emitting
/// `null` for `None` (no surrounding brackets).
#[inline]
pub(super) fn write_option_display_array<T: Display>(
    writer: &mut impl Write,
    arr: &[Option<T>],
) -> io::Result<()> {
    write_elements(writer, arr, |writer, v| match v {
        Some(n) => write!(writer, "{n}"),
        None => writer.write_all(b"null"),
    })
}

/// Write `count` copies of `value` as a comma-separated JSON array (no
/// surrounding brackets). `"null"` as the value gives a null-filled column.
#[inline]
pub(super) fn write_repeated<T: Display>(
    writer: &mut impl Write,
    value: T,
    count: usize,
) -> io::Result<()> {
    write_elements(writer, std::iter::repeat_n(&value, count), |writer, v| {
        write!(writer, "{v}")
    })
}

#[inline]
/// Write JSON string contents without the surrounding quote characters.
///
/// Quotes, backslashes, common whitespace controls, and every other byte below
/// U+0020 are escaped. Other UTF-8 bytes are copied as supplied.
pub(super) fn write_escaped_json(writer: &mut impl Write, s: &str) -> io::Result<()> {
    let bytes = s.as_bytes();
    let mut start = 0usize;

    for (i, &b) in bytes.iter().enumerate() {
        let escape: &[u8] = match b {
            b'"' => br#"\""#,
            b'\\' => br"\\",
            b'\n' => br"\n",
            b'\r' => br"\r",
            b'\t' => br"\t",
            b if b < 0x20 => {
                if start < i {
                    writer.write_all(&bytes[start..i])?;
                }
                writer.write_fmt(format_args!("\\u{:04x}", b))?;
                start = i + 1;
                continue;
            }
            _ => continue,
        };

        if start < i {
            writer.write_all(&bytes[start..i])?;
        }
        writer.write_all(escape)?;
        start = i + 1;
    }

    if start < bytes.len() {
        writer.write_all(&bytes[start..])?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(f: impl FnOnce(&mut Vec<u8>) -> io::Result<()>) -> String {
        let mut out = Vec::new();
        f(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn array_helpers_separate_elements_with_commas() {
        assert_eq!(render(|w| write_display_array::<u32>(w, &[])), "");
        assert_eq!(render(|w| write_display_array(w, &[1, 2, 3])), "1,2,3");
        assert_eq!(
            render(|w| write_option_display_array(w, &[Some(1), None, Some(3)])),
            "1,null,3"
        );
        assert_eq!(render(|w| write_repeated(w, "null", 0)), "");
        assert_eq!(render(|w| write_repeated(w, 0, 3)), "0,0,0");
        assert_eq!(
            render(|w| write_elements(w, ["a", "b"], |w, s| write!(w, "\"{s}\""))),
            r#""a","b""#
        );
    }
}

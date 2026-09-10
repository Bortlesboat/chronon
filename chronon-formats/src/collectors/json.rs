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

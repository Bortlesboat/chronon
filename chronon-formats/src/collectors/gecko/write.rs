//! JSON writing helpers for Gecko format.

use std::io::Write;

/// Write a comma-separated JSON array of `Display` values (no surrounding brackets).
#[inline]
pub(super) fn write_display_array<T: std::fmt::Display>(
    writer: &mut impl Write,
    arr: &[T],
) -> std::io::Result<()> {
    for (i, v) in arr.iter().enumerate() {
        if i > 0 {
            write!(writer, ",")?;
        }
        write!(writer, "{v}")?;
    }
    Ok(())
}

/// Write a comma-separated JSON array of optional `Display` values, emitting
/// `null` for `None` (no surrounding brackets).
#[inline]
pub(super) fn write_option_display_array<T: std::fmt::Display>(
    writer: &mut impl Write,
    arr: &[Option<T>],
) -> std::io::Result<()> {
    for (i, v) in arr.iter().enumerate() {
        if i > 0 {
            write!(writer, ",")?;
        }
        match v {
            Some(n) => write!(writer, "{n}")?,
            None => write!(writer, "null")?,
        }
    }
    Ok(())
}

/// Write `count` copies of `value` as a comma-separated JSON array (no
/// surrounding brackets). `"null"` as the value gives a null-filled column.
#[inline]
pub(super) fn write_repeated<T: std::fmt::Display>(
    writer: &mut impl Write,
    value: T,
    count: usize,
) -> std::io::Result<()> {
    for i in 0..count {
        if i > 0 {
            write!(writer, ",")?;
        }
        write!(writer, "{value}")?;
    }
    Ok(())
}

//! JSON writing helpers for Gecko format.

use std::io::Write;

/// Write a comma-separated JSON array of `Display` values (no surrounding brackets).
#[inline]
pub fn write_display_array<T: std::fmt::Display>(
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
pub fn write_option_display_array<T: std::fmt::Display>(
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

#[inline]
pub fn write_null_array(writer: &mut impl Write, count: usize) -> std::io::Result<()> {
    for i in 0..count {
        if i > 0 {
            write!(writer, ",")?;
        }
        write!(writer, "null")?;
    }
    Ok(())
}

pub fn write_repeated_u32(
    writer: &mut impl Write,
    value: u32,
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

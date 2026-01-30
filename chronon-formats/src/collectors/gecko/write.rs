//! JSON writing helpers for Gecko format.

use std::io::Write;

#[inline]
pub fn write_u32_array(writer: &mut impl Write, arr: &[u32]) -> std::io::Result<()> {
    for (i, v) in arr.iter().enumerate() {
        if i > 0 {
            write!(writer, ",")?;
        }
        write!(writer, "{v}")?;
    }
    Ok(())
}

#[inline]
pub fn write_f64_array(writer: &mut impl Write, arr: &[f64]) -> std::io::Result<()> {
    for (i, v) in arr.iter().enumerate() {
        if i > 0 {
            write!(writer, ",")?;
        }
        write!(writer, "{v}")?;
    }
    Ok(())
}

#[inline]
pub fn write_bool_array(writer: &mut impl Write, arr: &[bool]) -> std::io::Result<()> {
    for (i, v) in arr.iter().enumerate() {
        if i > 0 {
            write!(writer, ",")?;
        }
        write!(writer, "{v}")?;
    }
    Ok(())
}

#[inline]
pub fn write_option_u32_array(writer: &mut impl Write, arr: &[Option<u32>]) -> std::io::Result<()> {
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
pub fn write_option_i32_array(writer: &mut impl Write, arr: &[Option<i32>]) -> std::io::Result<()> {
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

#[inline]
pub fn write_repeated_i32(
    writer: &mut impl Write,
    value: i32,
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

#[inline]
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

//! Fixed scratch space for primitive numeric and omission syntax.
use std::{fmt, ops::Deref};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SmallText {
    bytes: [u8; 64],
    len: usize,
}

impl Default for SmallText {
    fn default() -> Self {
        Self {
            bytes: [0; 64],
            len: 0,
        }
    }
}

impl SmallText {
    pub(super) fn new(args: fmt::Arguments<'_>) -> Self {
        let mut text = Self::default();
        // Callers format one primitive number or a marker, all shorter than 64 bytes.
        fmt::write(&mut text, args).expect("primitive display exceeds scratch space");
        text
    }
}

impl fmt::Write for SmallText {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = self.len.checked_add(text.len()).ok_or(fmt::Error)?;
        self.bytes
            .get_mut(self.len..end)
            .ok_or(fmt::Error)?
            .copy_from_slice(text.as_bytes());
        self.len = end;
        Ok(())
    }
}

impl Deref for SmallText {
    type Target = str;
    fn deref(&self) -> &str {
        std::str::from_utf8(&self.bytes[..self.len]).expect("fmt::Write accepts only UTF-8")
    }
}

impl fmt::Display for SmallText {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self)
    }
}

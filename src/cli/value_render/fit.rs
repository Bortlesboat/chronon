//! Bounded scalar scans. A width probe stops at the first unit that cannot fit.

use super::escape::{push_codepoint, push_escaped_byte_with_quote};
use super::marker::{chars_count, marker_overhead_for, marker_text};
use super::render::Formatter;
use super::style::Style;
use chronon_python_engine::preview::MissingData;

#[derive(Clone, Copy)]
pub(super) enum Body<'a> {
    Points(&'a [u32]),
    WindowsPath(&'a [u32]),
    TypeName(&'a [u8]),
    Bytes(&'a [u8]),
}

impl Body<'_> {
    fn len(self) -> usize {
        match self {
            Self::Points(points) | Self::WindowsPath(points) => points.len(),
            Self::Bytes(bytes) | Self::TypeName(bytes) => bytes.len(),
        }
    }

    fn plain_ascii(self, index: usize, quote: char) -> Option<u8> {
        let point = match self {
            Self::Points(points) => points[index],
            Self::WindowsPath(points) if points[index] == u32::from('\\') => u32::from('/'),
            Self::WindowsPath(points) => points[index],
            Self::TypeName(bytes) | Self::Bytes(bytes) => u32::from(bytes[index]),
        };
        ((0x20..=0x7e).contains(&point) && point != u32::from('\\') && point != u32::from(quote))
            .then_some(point as u8)
    }

    // Returns the number of source units consumed. The scratch buffer is reused.
    fn unit(self, index: usize, quote: char, text: &mut String) -> usize {
        text.clear();
        match self {
            Self::Points(points) => push_codepoint(text, points[index], quote),
            Self::WindowsPath(points) => {
                let point = if points[index] == u32::from('\\') {
                    u32::from('/')
                } else {
                    points[index]
                };
                push_codepoint(text, point, quote);
            }
            Self::Bytes(bytes) => push_escaped_byte_with_quote(text, bytes[index], quote),
            Self::TypeName(bytes) => {
                let first = bytes[index];
                let count = match first {
                    0..=0x7f => 1,
                    0xc2..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf4 => 4,
                    _ => 0,
                };
                if let Some(ch) = bytes
                    .get(index..index.saturating_add(count))
                    .and_then(|unit| std::str::from_utf8(unit).ok())
                    .and_then(|unit| unit.chars().next())
                {
                    push_codepoint(text, u32::from(ch), quote);
                    return count;
                }
                use std::fmt::Write;
                let _ = write!(text, "\\x{first:02x}");
            }
        }
        1
    }
}

#[derive(Clone, Copy)]
pub(super) struct ScalarText<'a> {
    pub body: Body<'a>,
    pub open: &'a str,
    pub close: &'a str,
    pub omitted: MissingData,
    pub style: Style,
}

impl Formatter {
    pub(super) fn scalar_text(
        &mut self,
        value: ScalarText<'_>,
        width: usize,
        exact: bool,
    ) -> Option<super::FormattedText> {
        if !exact {
            if let Some(result) = self.scalar_text(value, width, true) {
                return Some(result);
            }
        }
        let ScalarText {
            body,
            open,
            close,
            omitted,
            style,
        } = value;
        let affixes = chars_count(open) + chars_count(close);
        let source_marker = marker_text(omitted, width).unwrap_or_default();
        let reserve = if exact {
            source_marker.len()
        } else {
            marker_overhead_for(omitted.combine(body.len()))
        };
        if width < affixes.saturating_add(reserve) {
            return if exact {
                None
            } else {
                Some(self.omission(omitted.combine(body.len()), width, true))
            };
        }
        let room = width - affixes - reserve;
        if !self.charge_bytes(16) {
            return None;
        }
        let mut unit = String::with_capacity(16);
        let mut text = String::new();
        let capacity = body
            .len()
            .min(width)
            .checked_add(open.len())?
            .checked_add(close.len())?
            .checked_add(16)?;
        if !self.reserve_text(&mut text, capacity) {
            return None;
        }
        text.push_str(open);
        let mut used = 0usize;
        let mut kept = 0usize;
        let quote = if open.ends_with('\'') { '\'' } else { '"' };
        while kept < body.len() {
            if !self.charge_work(1) {
                break;
            }
            // Most source names and long strings need neither escaping nor a width scan.
            if let Some(byte) = body.plain_ascii(kept, quote) {
                if used == room {
                    break;
                }
                let required = text.len().checked_add(close.len())?.checked_add(17)?;
                if !self.reserve_text(&mut text, required) {
                    break;
                }
                text.push(char::from(byte));
                used += 1;
                kept += 1;
                continue;
            }
            let consumed = body.unit(kept, quote, &mut unit);
            let columns = chars_count(&unit);
            if used.saturating_add(columns) > room {
                break;
            }
            let required = text
                .len()
                .checked_add(unit.len())?
                .checked_add(close.len())?
                .checked_add(16)?;
            if !self.reserve_text(&mut text, required) {
                break;
            }
            text.push_str(&unit);
            used += columns;
            kept += consumed;
        }
        if exact && kept < body.len() {
            return None;
        }
        text.push_str(close);
        let mut result = self.token_owned(text, style)?;
        let missing = omitted.combine(body.len() - kept);
        if missing.is_some() {
            result.append(
                self.omission(missing, width.saturating_sub(result.width), false),
                self,
            )?;
        }
        result.clipped |= kept < body.len();
        Some(result)
    }
}

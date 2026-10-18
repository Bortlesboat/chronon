//! Pure, bounded formatting of owned Python data.

mod escape;
mod fit;
mod marker;
mod render;
mod small_text;
mod style;

pub(crate) use marker::{chars_count, output_width};
pub(crate) use render::{FormatOptions, FormattedText, Formatter};
pub(crate) use style::Style;

#[cfg(test)]
pub(crate) mod test_support;

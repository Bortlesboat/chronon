//! CLI presentation for [`chronon_python_engine::preview::Preview`] trees: escaping, quoting, wrapping,
//! truncation-marker emission, width fitting, and color.
//!
//! The CLI drives this module for its frame dumps.

mod escape;
mod fit;
mod marker;
mod render;
mod style;

pub(crate) use marker::{chars_count, output_width};
pub(crate) use render::{multiline, render_name, render_preview, Rendered};
pub(crate) use style::{style_delimiter, style_separator, style_truncation};

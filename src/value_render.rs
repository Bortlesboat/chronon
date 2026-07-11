//! Presentation layer for [`Preview`] trees: escaping, quoting, wrapping,
//! truncation-marker emission, width fitting, and color.
//!
//! The CLI drives this module for its frame dumps, and the integration test
//! harness uses [`render_plain`] to assert on rendered text without ANSI.
//! Keeping it in the library crate (not the binary's private `cli` module) is
//! what makes it reachable from both.

mod escape;
mod fit;
mod marker;
mod render;
mod style;

pub use marker::{chars_count, output_width};
pub use render::{multiline, render_name, render_preview, Multiline, Rendered};
pub use style::{style_delimiter, style_separator, style_truncation};

use chronon_python_engine::preview::Preview;

/// Render a preview to styled (ANSI) text fitted to `budget` visible columns.
#[must_use]
pub fn render_styled(preview: &Preview, budget: usize) -> String {
    render_preview(preview, budget).styled
}

/// Render a preview to plain text (no ANSI) fitted to `budget` visible columns.
/// Used by tests and any non-tty output path. Strips ANSI rather than toggling
/// the global color override, so it is free of shared-state races.
#[must_use]
pub fn render_plain(preview: &Preview, budget: usize) -> String {
    strip_ansi(&render_preview(preview, budget).styled)
}

/// Remove ANSI SGR escape sequences from `value`.
pub fn strip_ansi(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for code_ch in chars.by_ref() {
                if code_ch.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

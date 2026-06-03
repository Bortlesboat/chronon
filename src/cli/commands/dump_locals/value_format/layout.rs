//! Width, indentation, and ellipsis helpers shared across the formatter.

use std::borrow::Cow;

pub(super) const MIN_VALUE_WIDTH: usize = 24;
pub(super) const MAX_INLINE_ARGUMENT_WIDTH: usize = 120;
pub(super) const INLINE_ARG_VALUE_LIMIT: usize = 64;
pub(super) const FRAME_INDENT: &str = "      ";
pub(super) const SECTION_INDENT: &str = "       ";
pub(super) const BINDING_INDENT: &str = "         ";
pub(super) const MULTILINE_VALUE_INDENT: &str = "           ";
pub(super) const ARGUMENTS_TITLE: &str = "Arguments:";
pub(super) const LOCALS_TITLE: &str = "Locals:";
pub(super) const ELLIPSIS: &str = "...";

const DEFAULT_OUTPUT_WIDTH: usize = 120;
const MIN_OUTPUT_WIDTH: usize = 80;
const MAX_OUTPUT_WIDTH: usize = 240;

pub(super) fn continuation_connector(_is_last_frame: bool) -> &'static str {
    ""
}

pub(super) fn output_width() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .map(|value| value.clamp(MIN_OUTPUT_WIDTH, MAX_OUTPUT_WIDTH))
        .unwrap_or(DEFAULT_OUTPUT_WIDTH)
}

pub(super) fn chars_count(value: &str) -> usize {
    if value.is_ascii() {
        value.len()
    } else {
        value.chars().count()
    }
}

pub(super) fn truncate_chars(value: &str, max_chars: usize) -> Cow<'_, str> {
    if chars_count(value) <= max_chars {
        return Cow::Borrowed(value);
    }
    if max_chars <= ELLIPSIS.len() {
        return Cow::Owned(ELLIPSIS[..max_chars].to_string());
    }

    let mut out = String::new();
    for ch in value.chars().take(max_chars - ELLIPSIS.len()) {
        out.push(ch);
    }
    out.push_str(ELLIPSIS);
    Cow::Owned(out)
}

pub(super) fn value_width_budget(
    width: usize,
    connector: &str,
    indent: &str,
    name: &str,
    suffix_len: usize,
) -> usize {
    let used = chars_count(FRAME_INDENT)
        + chars_count(connector)
        + chars_count(indent)
        + chars_count(name)
        + suffix_len;
    width.saturating_sub(used).max(MIN_VALUE_WIDTH)
}

pub(super) fn continuation_width_budget(width: usize, connector: &str, indent: &str) -> usize {
    let used = chars_count(FRAME_INDENT) + chars_count(connector) + chars_count(indent);
    width.saturating_sub(used).max(MIN_VALUE_WIDTH)
}

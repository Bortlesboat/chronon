//! Width, indentation, and ellipsis helpers shared across the formatter.

// `chars_count` is display-width machinery, so it lives with the CLI's value
// renderer alongside the rest of the truncation-marker grammar.
pub(super) use crate::cli::value_render::chars_count;

pub(super) const MIN_VALUE_WIDTH: usize = 24;
pub(super) const MAX_INLINE_ARGUMENT_WIDTH: usize = 120;
pub(super) const INLINE_ARG_VALUE_LIMIT: usize = 64;
pub(super) const FRAME_INDENT: &str = "      ";
pub(super) const SECTION_INDENT: &str = "       ";
pub(super) const BINDING_INDENT: &str = "         ";
pub(super) const MULTILINE_VALUE_INDENT: &str = "           ";
pub(super) const ARGUMENTS_TITLE: &str = "Arguments:";
pub(super) const LOCALS_TITLE: &str = "Locals:";
pub(super) const GLOBALS_TITLE: &str = "Globals:";

pub(super) fn continuation_connector(_is_last_frame: bool) -> &'static str {
    ""
}

pub(super) fn value_width_budget(
    width: usize,
    connector: &str,
    indent: &str,
    name_width: usize,
    suffix_len: usize,
) -> usize {
    let used = chars_count(FRAME_INDENT)
        + chars_count(connector)
        + chars_count(indent)
        + name_width
        + suffix_len;
    width.saturating_sub(used).max(MIN_VALUE_WIDTH)
}

pub(super) fn continuation_width_budget(width: usize, connector: &str, indent: &str) -> usize {
    let used = chars_count(FRAME_INDENT) + chars_count(connector) + chars_count(indent);
    width.saturating_sub(used).max(MIN_VALUE_WIDTH)
}

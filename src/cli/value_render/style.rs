//! CLI color primitives for value tokens.
//!
//! These color a single already-formed token by its role (string, number,
//! delimiter, ...). Frame-level styling (section titles, binding names, tree
//! connectors) lives with the CLI that owns the frame layout.

use colored::Colorize;

pub(super) fn style_binding_name(name: &str) -> String {
    name.cyan().bold().to_string()
}

pub(super) fn style_key(value: &str) -> String {
    value.bright_cyan().to_string()
}

pub(super) fn style_string(value: &str) -> String {
    value.green().to_string()
}

pub(super) fn style_bytes(value: &str) -> String {
    value.bright_green().to_string()
}

pub(super) fn style_number(value: &str) -> String {
    value.yellow().to_string()
}

pub(super) fn style_constant(value: &str) -> String {
    value.magenta().bold().to_string()
}

pub(crate) fn style_delimiter(value: &str) -> String {
    value.bright_blue().bold().to_string()
}

pub(crate) fn style_separator(value: &str) -> String {
    value.bright_black().to_string()
}

pub(crate) fn style_truncation(value: &str) -> String {
    value.bright_black().italic().to_string()
}

//! Color/style primitives for individual tokens and headings.

use colored::Colorize;

use super::layout::{ARGUMENTS_TITLE, ELLIPSIS, GLOBALS_TITLE, LOCALS_TITLE};
use super::scan::{scan_quoted, QuoteScan, ScalarRole};

pub(super) fn style_binding_name(name: &str) -> String {
    name.cyan().bold().to_string()
}

pub(super) fn style_section_title(title: &str) -> String {
    match title {
        ARGUMENTS_TITLE => ARGUMENTS_TITLE.cyan().bold().underline().to_string(),
        LOCALS_TITLE | GLOBALS_TITLE => title.yellow().bold().underline().to_string(),
        _ => title.white().bold().to_string(),
    }
}

pub(super) fn style_connector(connector: &str) -> String {
    if connector.is_empty() {
        String::new()
    } else {
        connector.bright_black().to_string()
    }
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

pub(super) fn style_delimiter(value: &str) -> String {
    value.bright_blue().bold().to_string()
}

pub(super) fn style_separator(value: &str) -> String {
    value.bright_black().to_string()
}

pub(super) fn style_truncation(value: &str) -> String {
    value.bright_black().italic().to_string()
}

pub(super) fn style_quoted_scalar(
    value: &str,
    quote_at: usize,
    style: impl FnOnce(&str) -> String,
) -> String {
    if value.ends_with(ELLIPSIS) {
        let scan = scan_quoted(value, 0, quote_at);
        if !scan.closed {
            let body_len = value.len() - ELLIPSIS.len();
            return format!(
                "{}{}",
                style(&value[..body_len]),
                style_truncation(ELLIPSIS)
            );
        }
    }
    style(value)
}

pub(super) fn style_token_by_role(
    value: &str,
    role: ScalarRole,
    value_style: impl FnOnce(&str) -> String,
) -> String {
    match role {
        ScalarRole::Key => style_key(value),
        ScalarRole::Value => value_style(value),
    }
}

pub(super) fn style_maybe_truncated_token(
    value: &str,
    scan: QuoteScan,
    role: ScalarRole,
    value_style: impl FnOnce(&str) -> String,
) -> String {
    let token = &value[..scan.end];
    if !scan.closed && token.ends_with(ELLIPSIS) && role == ScalarRole::Value {
        let body_len = scan.end - ELLIPSIS.len();
        return format!(
            "{}{}",
            value_style(&value[..body_len]),
            style_truncation(ELLIPSIS)
        );
    }
    style_token_by_role(token, role, value_style)
}

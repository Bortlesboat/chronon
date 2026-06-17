//! Token-level rendering for scalars, generic objects, and built-in containers.

use chronon::NodeKind;
use colored::Colorize;

use super::layout::ELLIPSIS;
use super::scan::{
    scalar_role, scan_angle, scan_ascii_word, scan_number, scan_quoted, starts_number, QuoteScan,
    ScalarRole,
};
use super::style::{
    style_bytes, style_constant, style_delimiter, style_key, style_maybe_truncated_token,
    style_number, style_quoted_scalar, style_separator, style_string, style_token_by_role,
    style_truncation,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GenericValue<'a> {
    Truncation,
    Address {
        type_name: &'a str,
        addr: &'a str,
    },
    Attributes {
        type_name: &'a str,
        attrs: &'a str,
        closed: bool,
    },
    Plain,
}

pub(super) fn parse_generic_value(value: &str) -> GenericValue<'_> {
    if value == "<?>" || value == "<recursion>" {
        return GenericValue::Truncation;
    }

    if let Some(inner) = value.strip_prefix('<').and_then(|v| v.strip_suffix('>')) {
        if let Some((type_name, addr)) = inner.split_once(" at ") {
            return GenericValue::Address { type_name, addr };
        }
    }

    let Some((type_name, attrs)) = value.split_once('<') else {
        return GenericValue::Plain;
    };
    if type_name.is_empty() {
        return GenericValue::Plain;
    }
    let (attrs, closed) = attrs
        .strip_suffix('>')
        .map_or((attrs, false), |attrs| (attrs, true));
    GenericValue::Attributes {
        type_name,
        attrs,
        closed,
    }
}

pub(super) fn style_value(value: &str, kind: NodeKind) -> String {
    match kind {
        NodeKind::None | NodeKind::Bool => style_constant(value),
        NodeKind::Int | NodeKind::Float => style_number(value),
        NodeKind::String => style_quoted_scalar(value, 0, style_string),
        NodeKind::Bytes => style_quoted_scalar(value, 1, style_bytes),
        NodeKind::Generic => style_generic_value(value),
        NodeKind::List | NodeKind::Tuple | NodeKind::Dict | NodeKind::Set => {
            style_container_value(value)
        }
    }
}

pub(super) fn style_generic_value(value: &str) -> String {
    match parse_generic_value(value) {
        GenericValue::Truncation => style_truncation(value),
        GenericValue::Address { type_name, addr } => format!(
            "{}{}{}{}{}",
            "<".bright_black(),
            type_name.white().italic(),
            " at ".bright_black(),
            addr.bright_black().italic(),
            ">".bright_black()
        ),
        GenericValue::Attributes {
            type_name,
            attrs,
            closed,
        } => {
            let close = if closed {
                style_delimiter(">")
            } else {
                String::new()
            };
            format!(
                "{}{}{}{}",
                type_name.white().italic(),
                style_delimiter("<"),
                style_container_value(attrs),
                close
            )
        }
        GenericValue::Plain => value.white().to_string(),
    }
}

pub(super) fn style_container_value(value: &str) -> String {
    let mut out = String::new();
    let mut i = 0usize;

    while i < value.len() {
        let rest = &value[i..];

        // Upstream content signal: chronon-python-engine embeds `...` in
        // containers like `[1, 2, ...]` when the repr was clipped. Our own
        // budget marker never reaches this path -- it's stripped from the
        // value by `render_truncated` in bindings.rs and styled separately.
        if rest.starts_with(ELLIPSIS) {
            out.push_str(&style_truncation(ELLIPSIS));
            i += ELLIPSIS.len();
            continue;
        }

        if rest.starts_with("b\"") || rest.starts_with("b'") {
            let scan = scan_quoted(value, i, i + 1);
            let role = scalar_role(value, scan.end);
            out.push_str(&style_maybe_truncated_token(
                &value[i..],
                QuoteScan {
                    end: scan.end - i,
                    closed: scan.closed,
                },
                role,
                style_bytes,
            ));
            i = scan.end;
            continue;
        }

        let Some(ch) = rest.chars().next() else {
            break;
        };

        if ch == '"' || ch == '\'' {
            let scan = scan_quoted(value, i, i);
            let role = scalar_role(value, scan.end);
            out.push_str(&style_maybe_truncated_token(
                &value[i..],
                QuoteScan {
                    end: scan.end - i,
                    closed: scan.closed,
                },
                role,
                style_string,
            ));
            i = scan.end;
            continue;
        }

        if starts_number(value, i) {
            let end = scan_number(value, i);
            let role = scalar_role(value, end);
            out.push_str(&style_token_by_role(&value[i..end], role, style_number));
            i = end;
            continue;
        }

        if ch.is_ascii_alphabetic() || ch == '_' {
            let end = scan_ascii_word(value, i);
            let word = &value[i..end];
            let role = scalar_role(value, end);
            if role == ScalarRole::Key {
                out.push_str(&style_key(word));
            } else if matches!(word, "None" | "True" | "False") {
                out.push_str(&style_constant(word));
            } else {
                out.push_str(&word.white().to_string());
            }
            i = end;
            continue;
        }

        if matches!(ch, '[' | ']' | '(' | ')' | '{' | '}') {
            out.push_str(&style_delimiter(&ch.to_string()));
            i += ch.len_utf8();
            continue;
        }

        if matches!(ch, ',' | ':' | '=') {
            out.push_str(&style_separator(&ch.to_string()));
            i += ch.len_utf8();
            continue;
        }

        if ch == '<' {
            let end = scan_angle(value, i);
            let role = scalar_role(value, end);
            out.push_str(&style_token_by_role(
                &value[i..end],
                role,
                style_generic_value,
            ));
            i = end;
            continue;
        }

        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn styles_generic_object_attributes_by_token() {
        // GIVEN
        colored::control::set_override(true);
        let closed_value = "module<__name__=\"test.test_os\", __doc__=None>";
        let truncated_value = "module<__loader__=SourceFileLoade...";

        // WHEN
        let closed = style_value(closed_value, NodeKind::Generic);
        let truncated = style_value(truncated_value, NodeKind::Generic);

        // THEN
        assert!(closed.contains(&"module".white().italic().to_string()));
        assert!(closed.contains(&"__name__".bright_cyan().to_string()));
        assert!(closed.contains(&"\"test.test_os\"".green().to_string()));
        assert!(closed.contains(&"__doc__".bright_cyan().to_string()));
        assert!(closed.contains(&"None".magenta().bold().to_string()));
        assert!(closed.contains(&"=".bright_black().to_string()));
        assert!(truncated.contains(&"__loader__".bright_cyan().to_string()));
        assert!(truncated.contains(&"SourceFileLoade".white().to_string()));
        assert!(truncated.contains(&"...".bright_black().italic().to_string()));

        colored::control::unset_override();
    }

    #[test]
    fn parses_generic_value_variants() {
        // GIVEN
        let cases: &[(&str, GenericValue<'_>)] = &[
            ("<?>", GenericValue::Truncation),
            ("<recursion>", GenericValue::Truncation),
            (
                "<module at 0xabc>",
                GenericValue::Address {
                    type_name: "module",
                    addr: "0xabc",
                },
            ),
            (
                "Thing<a=1, b=2>",
                GenericValue::Attributes {
                    type_name: "Thing",
                    attrs: "a=1, b=2",
                    closed: true,
                },
            ),
            ("plain", GenericValue::Plain),
        ];

        // WHEN / THEN
        for (raw, expected) in cases {
            assert_eq!(parse_generic_value(raw), *expected, "{raw}");
        }
    }
}

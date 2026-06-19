//! Per-binding line rendering and arguments/locals section assembly.

use chronon_python_engine::LocalBinding;
use colored::Colorize;

use super::layout::{
    chars_count, continuation_width_budget, truncate_chars, value_width_budget, TruncatedValue,
    ARGUMENTS_TITLE, BINDING_INDENT, FRAME_INDENT, INLINE_ARG_VALUE_LIMIT,
    MAX_INLINE_ARGUMENT_WIDTH, MIN_VALUE_WIDTH, MULTILINE_VALUE_INDENT, SECTION_INDENT,
};
use super::multiline::{
    multiline_value, style_multiline_close, style_multiline_open, MultilineValue,
};
use super::style::{
    style_binding_name, style_connector, style_delimiter, style_section_title, style_separator,
    style_truncation,
};
use super::tokens::{style_container_value, style_value};

fn render_truncated(value: TruncatedValue<'_>, body_style: impl FnOnce(&str) -> String) -> String {
    let body = body_style(&value.kept);
    match value.marker {
        Some(marker) => format!("{}{}", body, style_truncation(&marker)),
        None => body,
    }
}

fn section_header(connector: &str, title: &str) -> String {
    format!(
        "{}{}{}{}",
        FRAME_INDENT,
        style_connector(connector),
        SECTION_INDENT,
        style_section_title(title)
    )
}

fn push_binding_lines(
    lines: &mut Vec<String>,
    connector: &str,
    binding: &LocalBinding,
    width: usize,
) {
    let budget = value_width_budget(width, connector, BINDING_INDENT, &binding.name, 2);
    if chars_count(&binding.value) > budget {
        if let Some(value) = multiline_value(&binding.value, binding.kind) {
            push_multiline_binding_lines(lines, connector, binding, width, value);
            return;
        }
    }

    let value = truncate_chars(&binding.value, budget);
    lines.push(format!(
        "{}{}{}{}: {}",
        FRAME_INDENT,
        style_connector(connector),
        BINDING_INDENT,
        style_binding_name(&binding.name),
        render_truncated(value, |body| style_value(body, binding.kind))
    ));
}

fn push_multiline_binding_lines(
    lines: &mut Vec<String>,
    connector: &str,
    binding: &LocalBinding,
    width: usize,
    value: MultilineValue<'_>,
) {
    lines.reserve(value.items.len() + 2);
    lines.push(format!(
        "{}{}{}{}: {}",
        FRAME_INDENT,
        style_connector(connector),
        BINDING_INDENT,
        style_binding_name(&binding.name),
        style_multiline_open(&value)
    ));

    let item_budget = continuation_width_budget(width, connector, MULTILINE_VALUE_INDENT)
        .saturating_sub(1)
        .max(MIN_VALUE_WIDTH);
    for (idx, item) in value.items.iter().enumerate() {
        let rendered = truncate_chars(item, item_budget);
        let comma = if idx + 1 == value.items.len() {
            String::new()
        } else {
            style_separator(",")
        };
        lines.push(format!(
            "{}{}{}{}{}",
            FRAME_INDENT,
            style_connector(connector),
            MULTILINE_VALUE_INDENT,
            render_truncated(rendered, style_container_value),
            comma
        ));
    }

    lines.push(format!(
        "{}{}{}{}",
        FRAME_INDENT,
        style_connector(connector),
        BINDING_INDENT,
        style_multiline_close(&value)
    ));
}

pub(super) fn inline_arguments<'a, I>(connector: &str, args: I, width: usize) -> Option<String>
where
    I: Clone + Iterator<Item = &'a LocalBinding>,
{
    let limit = width.min(MAX_INLINE_ARGUMENT_WIDTH);
    let mut raw_width =
        chars_count(FRAME_INDENT) + chars_count(connector) + chars_count(SECTION_INDENT);
    raw_width += chars_count(ARGUMENTS_TITLE) + chars_count(" ()");

    for (idx, binding) in args.clone().enumerate() {
        if chars_count(&binding.value) > INLINE_ARG_VALUE_LIMIT {
            return None;
        }

        if idx > 0 {
            raw_width += 2;
        }
        raw_width += chars_count(&binding.name) + chars_count(": ") + chars_count(&binding.value);
        if raw_width > limit {
            return None;
        }
    }

    let mut styled_inner = String::new();
    for (idx, binding) in args.enumerate() {
        if idx > 0 {
            styled_inner.push_str(&", ".bright_black().to_string());
        }
        styled_inner.push_str(&style_binding_name(&binding.name));
        styled_inner.push_str(&style_separator(": "));
        styled_inner.push_str(&style_value(&binding.value, binding.kind));
    }

    Some(format!(
        "{}{}{}{} {}{}{}",
        FRAME_INDENT,
        style_connector(connector),
        SECTION_INDENT,
        style_section_title(ARGUMENTS_TITLE),
        style_delimiter("("),
        styled_inner,
        style_delimiter(")")
    ))
}

pub(super) fn render_bindings_section<'a>(
    lines: &mut Vec<String>,
    connector: &str,
    title: &str,
    bindings: impl IntoIterator<Item = &'a LocalBinding>,
    width: usize,
) {
    lines.push(section_header(connector, title));
    for binding in bindings {
        push_binding_lines(lines, connector, binding, width);
    }
}

/// Append a marker line noting that the namespace had more entries than were
/// rendered. `is_globals` selects the wording so it matches the section title.
pub(super) fn push_omitted_marker(lines: &mut Vec<String>, connector: &str, is_globals: bool) {
    let note = if is_globals {
        "more globals omitted"
    } else {
        "more locals omitted"
    };
    lines.push(format!(
        "{}{}{}{}: {}",
        FRAME_INDENT,
        style_connector(connector),
        BINDING_INDENT,
        style_truncation("..."),
        style_truncation(note)
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronon::NodeKind;

    fn strip_ansi(value: &str) -> String {
        let mut out = String::new();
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

    fn strip_ansi_lines(lines: Vec<String>) -> Vec<String> {
        lines.into_iter().map(|line| strip_ansi(&line)).collect()
    }

    fn binding_lines(connector: &str, binding: &LocalBinding, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        push_binding_lines(&mut lines, connector, binding, width);
        lines
    }

    #[test]
    fn keeps_short_bindings_inline() {
        // GIVEN
        let binding = LocalBinding {
            name: "point".to_string(),
            value: "Point<x=1, y=2>".to_string(),
            kind: NodeKind::Generic,
            is_argument: false,
        };

        // WHEN
        let lines = strip_ansi_lines(binding_lines("", &binding, 120));

        // THEN
        assert_eq!(lines, vec!["               point: Point<x=1, y=2>"]);
    }

    #[test]
    fn splits_long_generic_object_attrs_across_lines() {
        // GIVEN
        let binding = LocalBinding {
            name: "path_obj".to_string(),
            value: "Path<_raw_paths=[\"/tmp/chronon-slot-demo\"], _drv=\"\", _root=\"/\", _str=\"/tmp/chronon-slot-demo\">".to_string(),
            kind: NodeKind::Generic,
            is_argument: false,
        };

        // WHEN
        let lines = strip_ansi_lines(binding_lines("", &binding, 80));

        // THEN
        assert_eq!(lines[0], "               path_obj: Path<");
        assert!(lines
            .iter()
            .any(|line| { line.trim() == "_raw_paths=[\"/tmp/chronon-slot-demo\"]," }));
        assert!(lines.iter().any(|line| line.trim() == "_drv=\"\","));
        assert_eq!(lines.last().map(String::as_str), Some("               >"));
    }

    #[test]
    fn splits_long_builtin_containers_across_lines() {
        // GIVEN
        let cases = [
            (
                NodeKind::List,
                "[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]",
                "[",
                "]",
            ),
            (
                NodeKind::Dict,
                "{\"alpha\": 1, \"beta\": 2, \"gamma\": 3, \"delta\": 4}",
                "{",
                "}",
            ),
            (
                NodeKind::Set,
                "{1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12}",
                "{",
                "}",
            ),
            (
                NodeKind::Set,
                "frozenset({1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12})",
                "frozenset({",
                "})",
            ),
        ];

        for (kind, value, open, close) in cases {
            // WHEN
            let binding = LocalBinding {
                name: "container_value".to_string(),
                value: value.to_string(),
                kind,
                is_argument: false,
            };
            let lines = strip_ansi_lines(binding_lines("", &binding, 50));

            // THEN
            assert_eq!(lines[0], format!("               container_value: {open}"));
            let expected_last = format!("               {close}");
            assert_eq!(
                lines.last().map(String::as_str),
                Some(expected_last.as_str())
            );
        }
    }

    #[test]
    fn upstream_truncated_string_keeps_ellipsis_style_after_refactor() {
        // GIVEN — an upstream-truncated string: short enough to fit our
        // budget, unclosed quote, ends in `...`. This is what
        // chronon-python-engine emits when a string repr was clipped
        // before reaching us. After the TruncatedValue refactor, the
        // upstream `...` must still be detected and styled by
        // style_quoted_scalar (separate from our budget marker path).
        colored::control::set_override(true);
        let binding = LocalBinding {
            name: "msg".to_string(),
            value: "\"hello...".to_string(),
            kind: NodeKind::String,
            is_argument: false,
        };

        // WHEN
        let lines = binding_lines("", &binding, 80);

        // THEN — render_truncated emits no marker (value fits), but the
        // body styling still splits the value into a green prefix and a
        // gray-italic upstream ellipsis.
        let line = lines.first().expect("expected at least one rendered line");
        assert!(
            line.contains(&style_truncation("...")),
            "expected upstream `...` styled as truncation: {line:?}"
        );
        assert!(
            line.contains(&"\"hello".green().to_string()),
            "expected body styled as a string up to the ellipsis: {line:?}"
        );
        colored::control::unset_override();
    }

    #[test]
    fn both_upstream_and_budget_truncation_render_independently() {
        // GIVEN — a multiline list with an item that contains an upstream
        // `...` marker AND is long enough that truncate_chars adds its own
        // `...(+N)` budget marker. The kept portion preserves the upstream
        // `...`, so the rendered line ends up with two distinct
        // truncation-styled segments coming from different detection paths
        // (style_container_value's in-band check + render_truncated).
        colored::control::set_override(true);
        let binding = LocalBinding {
            name: "data".to_string(),
            value: "[1, [2, ..., 999, AAAAAAAAAAAAAAAAAAAAAA]]".to_string(),
            kind: NodeKind::List,
            is_argument: false,
        };

        // WHEN — width 40 forces multiline rendering with item_budget 24.
        // The second item is 37 chars, so truncate_chars cuts after the
        // upstream `...` and appends `...(+21)`.
        let lines = binding_lines("", &binding, 40);

        // THEN — locate the item line carrying the budget marker and
        // confirm there are exactly two `...` occurrences in the rendered
        // text (one upstream, one in the marker prefix) AND both styled
        // segments exist as standalone styled spans. The count rules out
        // the case where only one source fired, and the styled-span checks
        // rule out the case where the body or marker silently lost its
        // truncation styling.
        let item_line = lines
            .iter()
            .find(|line| line.contains("...(+"))
            .expect("expected an item line with a budget marker");
        let stripped = strip_ansi(item_line);
        assert_eq!(
            stripped.matches("...").count(),
            2,
            "expected exactly 2 `...` occurrences (upstream + marker): {stripped:?}"
        );
        assert!(
            item_line.contains(&style_truncation("...")),
            "expected upstream `...` as its own styled span: {item_line:?}"
        );
        assert!(
            item_line.contains(&style_truncation("...(+21)")),
            "expected budget marker as its own styled span: {item_line:?}"
        );
        colored::control::unset_override();
    }

    #[test]
    fn truncation_marker_is_styled_separately_from_body() {
        // GIVEN — single-line binding whose value overflows the budget, so
        // truncate_chars appends a `...(+N)` marker after a string token.
        colored::control::set_override(true);
        let binding = LocalBinding {
            name: "msg".to_string(),
            value: "\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"".to_string(),
            kind: NodeKind::String,
            is_argument: false,
        };

        // WHEN
        let lines = binding_lines("", &binding, 40);

        // THEN — the marker text appears as a single truncation-styled
        // segment, distinct from the string-body styling. With the old
        // in-band design the marker would have been embedded inside the
        // string-styled span (or split across two style runs).
        let line = lines.first().expect("expected at least one rendered line");
        assert!(
            line.contains(&style_truncation("...(+32)")),
            "expected styled `...(+32)` marker in rendered line: {line:?}"
        );
        colored::control::unset_override();
    }

    #[test]
    fn truncates_long_multiline_items() {
        // GIVEN
        let binding = LocalBinding {
            name: "wide".to_string(),
            value: "Thing<alpha=\"abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyz\", beta=2>".to_string(),
            kind: NodeKind::Generic,
            is_argument: false,
        };

        // WHEN
        let lines = strip_ansi_lines(binding_lines("", &binding, 80));

        // THEN
        assert!(lines
            .iter()
            .any(|line| line.trim_end().trim_end_matches(',').ends_with(')')
                && line.contains("...(+")));
    }

    #[test]
    fn omitted_marker_wording_matches_namespace() {
        let mut globals = Vec::new();
        push_omitted_marker(&mut globals, "", true);
        assert_eq!(
            strip_ansi(&globals[0]).trim(),
            "...: more globals omitted"
        );

        let mut locals = Vec::new();
        push_omitted_marker(&mut locals, "", false);
        assert_eq!(strip_ansi(&locals[0]).trim(), "...: more locals omitted");
    }
}

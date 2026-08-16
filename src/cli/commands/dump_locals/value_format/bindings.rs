//! Per-binding line rendering and arguments/locals section assembly.

use chronon_python_engine::LocalBinding;
use colored::Colorize;

use super::layout::{
    chars_count, continuation_width_budget, value_width_budget, ARGUMENTS_TITLE, BINDING_INDENT,
    FRAME_INDENT, GLOBALS_TITLE, INLINE_ARG_VALUE_LIMIT, LOCALS_TITLE, MAX_INLINE_ARGUMENT_WIDTH,
    MIN_VALUE_WIDTH, MULTILINE_VALUE_INDENT, SECTION_INDENT,
};
use crate::cli::value_render::{
    multiline, render_name, render_preview, style_delimiter, style_separator, style_truncation,
    Rendered,
};

fn style_section_title(title: &str) -> String {
    match title {
        ARGUMENTS_TITLE => ARGUMENTS_TITLE.cyan().bold().underline().to_string(),
        LOCALS_TITLE | GLOBALS_TITLE => title.yellow().bold().underline().to_string(),
        _ => title.white().bold().to_string(),
    }
}

fn style_connector(connector: &str) -> String {
    if connector.is_empty() {
        String::new()
    } else {
        connector.bright_black().to_string()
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
    no_truncate: bool,
) {
    let name_budget = if no_truncate { usize::MAX } else { width };
    let (styled_name, name_width) = render_name(&binding.name, name_budget);
    let budget: usize = value_width_budget(width, connector, BINDING_INDENT, name_width, 2);

    // Render once, unfitted, to learn the natural width. When it already fits the
    // budget this same output is reused for the single line below (fitting to a
    // budget >= natural width drops nothing), so the common case renders once.
    let rendered = render_preview(&binding.value, usize::MAX);
    if rendered.width > budget {
        let item_budget = if no_truncate {
            usize::MAX
        } else {
            continuation_width_budget(width, connector, MULTILINE_VALUE_INDENT)
                .saturating_sub(1)
                .max(MIN_VALUE_WIDTH)
        };
        if let Some(value) = multiline(&binding.value, item_budget) {
            lines.reserve(value.items.len() + 2);
            lines.push(format!(
                "{}{}{}{}: {}",
                FRAME_INDENT,
                style_connector(connector),
                BINDING_INDENT,
                styled_name,
                value.open
            ));
            for (idx, item) in value.items.iter().enumerate() {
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
                    item,
                    comma
                ));
            }
            lines.push(format!(
                "{}{}{}{}",
                FRAME_INDENT,
                style_connector(connector),
                BINDING_INDENT,
                value.close
            ));
            return;
        }
    }

    // Single line. Reuse the unfitted render when it fits (or when no-truncate is
    // in force, where the unfitted render is exactly what we want); only re-render
    // to truncate when the value overflowed but couldn't be split across lines.
    let value = if no_truncate || rendered.width <= budget {
        rendered.styled
    } else {
        render_preview(&binding.value, budget).styled
    };
    lines.push(format!(
        "{}{}{}{}: {}",
        FRAME_INDENT,
        style_connector(connector),
        BINDING_INDENT,
        styled_name,
        value,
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

    // Render each name and value once, reusing the output for the width check and
    // the emit below. Inline args are only kept when their natural width is within
    // INLINE_ARG_VALUE_LIMIT, so the unfitted value render is what gets emitted.
    let mut pieces: Vec<(String, String)> = Vec::new();
    for (idx, binding) in args.enumerate() {
        let Rendered {
            width: value_width,
            styled: value,
        } = render_preview(&binding.value, usize::MAX);
        if value_width > INLINE_ARG_VALUE_LIMIT {
            return None;
        }
        let (styled_name, name_width) = render_name(&binding.name, limit);

        if idx > 0 {
            raw_width += 2;
        }
        raw_width += name_width + chars_count(": ") + value_width;
        if raw_width > limit {
            return None;
        }
        pieces.push((styled_name, value));
    }

    let mut styled_inner = String::new();
    for (idx, (styled_name, value)) in pieces.into_iter().enumerate() {
        if idx > 0 {
            styled_inner.push_str(&", ".bright_black().to_string());
        }
        styled_inner.push_str(&styled_name);
        styled_inner.push_str(&style_separator(": "));
        styled_inner.push_str(&value);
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
    no_truncate: bool,
) {
    lines.push(section_header(connector, title));
    for binding in bindings {
        push_binding_lines(lines, connector, binding, width, no_truncate);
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
    use chronon_python_engine::preview::{
        AtomKind, Bounded, Edge, Omitted, Preview, ScalarPreview,
    };
    use chronon_python_engine::NodeKind;
    use chronon_test_support::strip_ansi;

    fn strip_ansi_lines(lines: Vec<String>) -> Vec<String> {
        lines.into_iter().map(|line| strip_ansi(&line)).collect()
    }

    fn binding_lines(connector: &str, binding: &LocalBinding, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        push_binding_lines(&mut lines, connector, binding, width, false);
        lines
    }

    fn binding_lines_no_truncate(
        connector: &str,
        binding: &LocalBinding,
        width: usize,
    ) -> Vec<String> {
        let mut lines = Vec::new();
        push_binding_lines(&mut lines, connector, binding, width, true);
        lines
    }

    fn num(n: i64) -> Preview {
        Preview::Scalar(ScalarPreview::Atom {
            text: n.to_string(),
            kind: AtomKind::Number,
        })
    }

    fn string(s: &str, omitted: Omitted) -> Preview {
        Preview::Scalar(ScalarPreview::Str(Bounded::partial(s.to_string(), omitted)))
    }

    fn binding(name: &str, value: Preview, kind: NodeKind) -> LocalBinding {
        LocalBinding {
            name: Bounded::complete(name.to_string()),
            value,
            kind,
            is_argument: false,
        }
    }

    fn generic(type_name: &str, attrs: &[(&str, Preview)], omitted: Omitted) -> Preview {
        Preview::Composite {
            kind: NodeKind::Generic,
            type_name: type_name.to_string(),
            items: attrs
                .iter()
                .map(|(label, value)| Edge::Attr {
                    label: Bounded::complete((*label).to_string()),
                    value: value.clone(),
                })
                .collect(),
            omitted,
        }
    }

    fn list(items: Vec<Preview>, omitted: Omitted) -> Preview {
        Preview::Composite {
            kind: NodeKind::List,
            type_name: String::new(),
            items: items.into_iter().map(Edge::Value).collect(),
            omitted,
        }
    }

    #[test]
    fn keeps_short_bindings_inline() {
        let value = generic("Point", &[("x", num(1)), ("y", num(2))], Omitted::None);
        let lines = strip_ansi_lines(binding_lines(
            "",
            &binding("point", value, NodeKind::Generic),
            120,
        ));
        assert_eq!(lines, vec!["               point: Point<x=1, y=2>"]);
    }

    #[test]
    fn splits_long_generic_object_attrs_across_lines() {
        let value = generic(
            "Path",
            &[
                (
                    "_raw_paths",
                    list(
                        vec![string("/tmp/chronon-slot-demo", Omitted::None)],
                        Omitted::None,
                    ),
                ),
                ("_drv", string("", Omitted::None)),
                ("_root", string("/", Omitted::None)),
                ("_str", string("/tmp/chronon-slot-demo", Omitted::None)),
            ],
            Omitted::None,
        );
        let lines = strip_ansi_lines(binding_lines(
            "",
            &binding("path_obj", value, NodeKind::Generic),
            80,
        ));

        assert_eq!(lines[0], "               path_obj: Path<");
        assert!(lines
            .iter()
            .any(|line| { line.trim() == "_raw_paths=[\"/tmp/chronon-slot-demo\"]," }));
        assert!(lines.iter().any(|line| line.trim() == "_drv=\"\","));
        assert_eq!(lines.last().map(String::as_str), Some("               >"));
    }

    #[test]
    fn splits_long_builtin_containers_across_lines() {
        let big: Vec<Preview> = (1..=12).map(num).collect();
        let cases = [
            (NodeKind::List, String::new(), "[", "]"),
            (NodeKind::Set, "set".to_string(), "{", "}"),
            (NodeKind::Set, "frozenset".to_string(), "frozenset({", "})"),
        ];

        for (kind, type_name, open, close) in cases {
            let value = Preview::Composite {
                kind,
                type_name,
                items: big.clone().into_iter().map(Edge::Value).collect(),
                omitted: Omitted::None,
            };
            let lines = strip_ansi_lines(binding_lines(
                "",
                &binding("container_value", value, kind),
                50,
            ));
            assert_eq!(lines[0], format!("               container_value: {open}"));
            let expected_last = format!("               {close}");
            assert_eq!(
                lines.last().map(String::as_str),
                Some(expected_last.as_str())
            );
        }
    }

    #[test]
    fn dict_multiline_uses_kv_separator() {
        let value = Preview::Composite {
            kind: NodeKind::Dict,
            type_name: String::new(),
            items: vec![
                Edge::KeyValue {
                    key: string("alpha", Omitted::None),
                    value: num(1),
                },
                Edge::KeyValue {
                    key: string("beta", Omitted::None),
                    value: num(2),
                },
                Edge::KeyValue {
                    key: string("gamma", Omitted::None),
                    value: num(3),
                },
                Edge::KeyValue {
                    key: string("delta", Omitted::None),
                    value: num(4),
                },
            ],
            omitted: Omitted::None,
        };
        let lines = strip_ansi_lines(binding_lines("", &binding("d", value, NodeKind::Dict), 40));
        assert_eq!(lines[0], "               d: {");
        assert!(lines.iter().any(|line| line.trim() == "\"alpha\": 1,"));
    }

    #[test]
    fn string_marker_is_styled_separately_from_body() {
        // A long string overflows the budget: the counted marker is emitted as
        // its own truncation-styled span, after the closing quote.
        colored::control::set_override(true);
        let value = string(&"a".repeat(46), Omitted::None);
        let lines = binding_lines("", &binding("msg", value, NodeKind::String), 40);
        let line = lines.first().expect("expected a rendered line");
        assert!(
            line.contains(&style_truncation("...(+32)")),
            "expected styled `...(+32)` marker: {line:?}"
        );
        colored::control::unset_override();
    }

    #[test]
    fn upstream_omission_renders_as_marker() {
        // A string the engine already clipped (Omitted::Count) shows a counted
        // marker even when it fits the line budget.
        colored::control::set_override(true);
        let value = string("hello", Omitted::Count(5));
        let lines = binding_lines("", &binding("msg", value, NodeKind::String), 80);
        let line = lines.first().expect("expected a rendered line");
        assert!(
            line.contains(&style_truncation("...(+5)")),
            "expected upstream count marker: {line:?}"
        );
        assert!(
            line.contains(&"\"hello\"".green().to_string()),
            "expected quoted body: {line:?}"
        );
        colored::control::unset_override();
    }

    #[test]
    fn truncates_long_multiline_items() {
        let value = generic(
            "Thing",
            &[
                (
                    "alpha",
                    string(&"abcdefghijklmnopqrstuvwxyz".repeat(3), Omitted::None),
                ),
                ("beta", num(2)),
            ],
            Omitted::None,
        );
        let lines = strip_ansi_lines(binding_lines(
            "",
            &binding("wide", value, NodeKind::Generic),
            80,
        ));
        assert!(lines.iter().any(|line| line.contains("...(+")));
    }

    #[test]
    fn binding_name_control_bytes_are_escaped() {
        // A name carrying an ESC byte must not reach the terminal raw: it is
        // escaped the same way nested attribute labels are. Strip ANSI first so
        // the only ESC bytes we could see would be smuggled from the name.
        let evil = binding("na\u{1b}me", num(1), NodeKind::Generic);
        let lines = strip_ansi_lines(binding_lines("", &evil, 120));
        let line = lines.first().expect("expected a rendered line");
        assert!(
            !line.contains('\u{1b}'),
            "raw ESC leaked into output: {line:?}"
        );
        assert!(
            line.contains("na\\x1bme"),
            "expected escaped name body: {line:?}"
        );
    }

    #[test]
    fn non_ascii_binding_names_pass_through_unescaped() {
        // A legitimate non-ASCII identifier is not bracket-wrapped or escaped.
        let value = generic("Point", &[("x", num(1))], Omitted::None);
        let lines = strip_ansi_lines(binding_lines(
            "",
            &binding("café", value, NodeKind::Generic),
            120,
        ));
        assert_eq!(lines, vec!["               café: Point<x=1>"]);
    }

    #[test]
    fn omitted_marker_wording_matches_namespace() {
        let mut globals = Vec::new();
        push_omitted_marker(&mut globals, "", true);
        assert_eq!(strip_ansi(&globals[0]).trim(), "...: more globals omitted");

        let mut locals = Vec::new();
        push_omitted_marker(&mut locals, "", false);
        assert_eq!(strip_ansi(&locals[0]).trim(), "...: more locals omitted");
    }

    #[test]
    fn no_truncate_emits_full_string_without_marker() {
        // A string far wider than the line budget is emitted in full, with no
        // `...` marker, when no-truncate (verbose) is in force.
        let body = "a".repeat(300);
        let value = string(&body, Omitted::None);
        let lines = strip_ansi_lines(binding_lines_no_truncate(
            "",
            &binding("msg", value, NodeKind::String),
            40,
        ));
        let joined = lines.join("\n");
        assert!(
            joined.contains(&format!("\"{body}\"")),
            "expected full string body: {joined:?}"
        );
        assert!(
            !joined.contains("..."),
            "expected no truncation marker: {joined:?}"
        );
    }

    #[test]
    fn no_truncate_emits_all_container_items_without_marker() {
        // Every element of a wide list is rendered (across multiline items) with
        // no trailing `...(+N)` marker.
        let big: Vec<Preview> = (0..40).map(num).collect();
        let value = list(big, Omitted::None);
        let lines = strip_ansi_lines(binding_lines_no_truncate(
            "",
            &binding("xs", value, NodeKind::List),
            40,
        ));
        let joined = lines.join("\n");
        for n in 0..40 {
            assert!(
                joined.contains(&n.to_string()),
                "expected element {n} present: {joined:?}"
            );
        }
        assert!(
            !joined.contains("..."),
            "expected no truncation marker: {joined:?}"
        );
    }

    #[test]
    fn no_truncate_keeps_engine_reported_omission_visible() {
        // No-truncate skips the CLI's width clip, but an omission the engine
        // itself reported still surfaces — the flag governs display fitting, not
        // whatever the capture already dropped. (In practice verbose capture
        // reports None, but the CLI must not silently swallow a real count.)
        colored::control::set_override(true);
        let value = string("hello", Omitted::Count(5));
        let lines = binding_lines_no_truncate("", &binding("msg", value, NodeKind::String), 80);
        let joined = lines.join("\n");
        assert!(
            joined.contains(&style_truncation("...(+5)")),
            "expected upstream count marker preserved: {joined:?}"
        );
        colored::control::unset_override();
    }
}

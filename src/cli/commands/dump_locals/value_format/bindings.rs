//! Per-binding line rendering and arguments/locals section assembly.

use super::layout::{
    continuation_width_budget, value_width_budget, ARGUMENTS_TITLE, BINDING_INDENT, FRAME_INDENT,
    INLINE_ARG_VALUE_LIMIT, MAX_INLINE_ARGUMENT_WIDTH, MIN_VALUE_WIDTH, MULTILINE_VALUE_INDENT,
    SECTION_INDENT,
};
use crate::cli::value_render::{FormattedText, Formatter, Style};
use chronon_python_engine::{preview::MissingData, Variable};

fn indented(formatter: &mut Formatter, indent: &str) -> Option<FormattedText> {
    let mut result = formatter.token(FRAME_INDENT, Style::Separator)?;
    result.append(formatter.token(indent, Style::Separator)?, formatter)?;
    Some(result)
}

fn push_binding_lines(
    lines: &mut Vec<String>,
    binding: &Variable,
    width: usize,
    no_truncate: bool,
    formatter: &mut Formatter,
) -> Option<()> {
    let name_width = if no_truncate {
        usize::MAX
    } else {
        width
            .saturating_sub(FRAME_INDENT.len() + BINDING_INDENT.len() + 2 + MIN_VALUE_WIDTH)
            .max(MIN_VALUE_WIDTH)
    };
    let name = formatter.name(binding.name(), name_width);
    let budget = value_width_budget(width, BINDING_INDENT, name.width, 2);
    let mut line = indented(formatter, BINDING_INDENT)?;
    line.append(name, formatter)?;
    line.append(formatter.token(": ", Style::Separator)?, formatter)?;

    if let Some(value) = formatter.probe(binding.value(), budget) {
        line.append(value, formatter)?;
        return formatter.push(lines, line.styled);
    }
    let item_budget = if no_truncate {
        usize::MAX
    } else {
        continuation_width_budget(width, MULTILINE_VALUE_INDENT)
            .saturating_sub(1)
            .max(MIN_VALUE_WIDTH)
    };
    if let Some(value) = formatter.multiline(binding.value(), item_budget) {
        line.append(value.open, formatter)?;
        formatter.push(lines, line.styled)?;
        let count = value.items.len();
        for (index, item) in value.items.into_iter().enumerate() {
            let mut line = indented(formatter, MULTILINE_VALUE_INDENT)?;
            line.append(item, formatter)?;
            if index + 1 < count {
                line.append(formatter.token(",", Style::Separator)?, formatter)?;
            }
            formatter.push(lines, line.styled)?;
        }
        let mut line = indented(formatter, BINDING_INDENT)?;
        line.append(value.close, formatter)?;
        return formatter.push(lines, line.styled);
    }
    let value = formatter.value(
        binding.value(),
        if no_truncate { usize::MAX } else { budget },
    );
    line.append(value, formatter)?;
    formatter.push(lines, line.styled)
}

pub(super) fn inline_arguments<'a>(
    args: impl Iterator<Item = &'a Variable>,
    width: usize,
    formatter: &mut Formatter,
) -> Option<String> {
    let limit = width.min(MAX_INLINE_ARGUMENT_WIDTH);
    let mut line = indented(formatter, SECTION_INDENT)?;
    line.append(
        formatter.token(ARGUMENTS_TITLE, Style::Arguments)?,
        formatter,
    )?;
    line.append(formatter.token(" (", Style::Delimiter)?, formatter)?;
    for (index, binding) in args.enumerate() {
        if index > 0 {
            line.append(formatter.token(", ", Style::Separator)?, formatter)?;
        }
        let name = formatter.name(binding.name(), limit.saturating_sub(line.width + 4));
        if name.clipped {
            return None;
        }
        line.append(name, formatter)?;
        line.append(formatter.token(": ", Style::Separator)?, formatter)?;
        let room = limit
            .saturating_sub(line.width + 1)
            .min(INLINE_ARG_VALUE_LIMIT);
        line.append(formatter.probe(binding.value(), room)?, formatter)?;
        if line.width + 1 > limit {
            return None;
        }
    }
    line.append(formatter.token(")", Style::Delimiter)?, formatter)?;
    (line.width <= limit).then_some(line.styled)
}

pub(super) fn render_bindings_section<'a>(
    lines: &mut Vec<String>,
    title: &str,
    bindings: impl IntoIterator<Item = &'a Variable>,
    width: usize,
    no_truncate: bool,
    formatter: &mut Formatter,
) -> Option<()> {
    let mut header = indented(formatter, SECTION_INDENT)?;
    let style = if title == ARGUMENTS_TITLE {
        Style::Arguments
    } else {
        Style::Section
    };
    header.append(formatter.token(title, style)?, formatter)?;
    formatter.push(lines, header.styled)?;
    for binding in bindings {
        push_binding_lines(lines, binding, width, no_truncate, formatter)?;
    }
    Some(())
}

pub(super) fn push_omitted_marker(
    lines: &mut Vec<String>,
    is_globals: bool,
    coverage: MissingData,
    formatter: &mut Formatter,
) -> Option<()> {
    let note = match (is_globals, coverage) {
        (true, MissingData::Unverified(_)) => "...: globals incomplete",
        (false, MissingData::Unverified(_)) => "...: locals incomplete",
        (true, _) => "...: more globals omitted",
        (false, _) => "...: more locals omitted",
    };
    let mut line = indented(formatter, BINDING_INDENT)?;
    line.append(formatter.token(note, Style::Omission)?, formatter)?;
    formatter.push(lines, line.styled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::value_render::test_support::{composite, Child as ChildItem};
    use chronon_python_engine::preview::{
        CapturedPart, CapturedValue, MissingData, PathType, SimpleValue,
    };
    use chronon_python_engine::ValueKind;
    use chronon_test_support::strip_ansi;
    fn formatter() -> Formatter {
        Formatter::new(true, 100_000_000, 100_000_000)
    }
    fn style_truncation(text: &str) -> String {
        formatter().token(text, Style::Omission).unwrap().styled
    }

    fn strip_ansi_lines(lines: Vec<String>) -> Vec<String> {
        lines.into_iter().map(|line| strip_ansi(&line)).collect()
    }

    fn binding_lines(binding: &Variable, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        push_binding_lines(&mut lines, binding, width, false, &mut formatter()).unwrap();
        lines
    }

    fn binding_lines_no_truncate(binding: &Variable, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        push_binding_lines(&mut lines, binding, width, true, &mut formatter()).unwrap();
        lines
    }

    fn num(n: i64) -> CapturedValue {
        CapturedValue::simple(SimpleValue::Int(n))
    }

    fn string(s: &str, omitted: MissingData) -> CapturedValue {
        CapturedValue::simple(SimpleValue::Str(CapturedPart::partial(s.into(), omitted)))
    }

    fn binding(name: &str, value: CapturedValue) -> Variable {
        Variable::new(CapturedPart::complete(name.into()), value, false)
    }

    fn generic(
        type_name: &str,
        attrs: &[(&str, CapturedValue)],
        omitted: MissingData,
    ) -> CapturedValue {
        composite(
            ValueKind::Generic,
            type_name,
            attrs
                .iter()
                .map(|(label, value)| ChildItem::Attr {
                    label: CapturedPart::complete((*label).into()),
                    value: value.clone(),
                })
                .collect(),
            omitted,
        )
    }

    fn list(items: Vec<CapturedValue>, omitted: MissingData) -> CapturedValue {
        composite(
            ValueKind::List,
            "",
            items.into_iter().map(ChildItem::Value).collect(),
            omitted,
        )
    }

    #[test]
    fn inline_arguments_fit_the_exact_character_width() {
        let args = [binding("x", num(1)), binding("café", num(2))];
        let expected = "             Arguments: (x: 1, café: 2)";
        let width = expected.chars().count();

        assert_eq!(
            strip_ansi(&inline_arguments(args.iter(), width, &mut formatter()).unwrap()),
            expected,
        );
        assert!(inline_arguments(args.iter(), width - 1, &mut formatter()).is_none());
    }

    #[test]
    fn long_names_leave_room_for_values() {
        let local = binding(&"identifier".repeat(100), num(42));
        for width in [80, 120, 240] {
            let lines = strip_ansi_lines(binding_lines(&local, width));
            assert!(lines
                .iter()
                .all(|line| crate::cli::value_render::chars_count(line) <= width));
            assert!(lines.join("\n").contains("..."));
            assert!(lines.join("\n").contains(": 42"));
        }
    }

    #[test]
    fn keeps_short_bindings_inline() {
        let value = generic("Point", &[("x", num(1)), ("y", num(2))], MissingData::None);
        let lines = strip_ansi_lines(binding_lines(&binding("point", value), 120));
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
                        vec![string("/tmp/chronon-slot-demo", MissingData::None)],
                        MissingData::None,
                    ),
                ),
                ("_drv", string("", MissingData::None)),
                ("_root", string("/", MissingData::None)),
                ("_str", string("/tmp/chronon-slot-demo", MissingData::None)),
            ],
            MissingData::None,
        );
        let lines = strip_ansi_lines(binding_lines(&binding("path_obj", value), 80));

        assert_eq!(
            lines,
            [
                "               path_obj: Path<",
                "                 _raw_paths=[\"/tmp/chronon-slot-demo\"],",
                "                 _drv=\"\",",
                "                 _root=\"/\",",
                "                 _str=\"/tmp/chronon-slot-demo\"",
                "               >",
            ]
        );
    }

    #[test]
    fn splits_long_builtin_containers_across_lines() {
        let big: Vec<CapturedValue> = (1..=12).map(num).collect();
        let cases = [
            (ValueKind::List, String::new(), "[", "]"),
            (ValueKind::Set, "set".to_string(), "{", "}"),
            (ValueKind::Set, "frozenset".to_string(), "frozenset({", "})"),
        ];

        for (kind, type_name, open, close) in cases {
            let value = composite(
                kind,
                &type_name,
                big.clone().into_iter().map(ChildItem::Value).collect(),
                MissingData::None,
            );
            let lines = strip_ansi_lines(binding_lines(&binding("container_value", value), 50));
            let mut expected = vec![format!("               container_value: {open}")];
            expected.extend((1..12).map(|n| format!("                 {n},")));
            expected.push("                 12".to_string());
            expected.push(format!("               {close}"));
            assert_eq!(lines, expected);
        }
    }

    #[test]
    fn dict_multiline_uses_kv_separator() {
        let value = composite(
            ValueKind::Dict,
            "",
            vec![
                ChildItem::KeyValue {
                    key: string("alpha", MissingData::None),
                    value: num(1),
                },
                ChildItem::KeyValue {
                    key: string("beta", MissingData::None),
                    value: num(2),
                },
                ChildItem::KeyValue {
                    key: string("gamma", MissingData::None),
                    value: num(3),
                },
                ChildItem::KeyValue {
                    key: string("delta", MissingData::None),
                    value: num(4),
                },
            ],
            MissingData::None,
        );
        let lines = strip_ansi_lines(binding_lines(&binding("d", value), 40));
        assert_eq!(
            lines,
            [
                "               d: {",
                "                 \"alpha\": 1,",
                "                 \"beta\": 2,",
                "                 \"gamma\": 3,",
                "                 \"delta\": 4",
                "               }",
            ]
        );
    }

    #[test]
    fn string_marker_is_styled_separately_from_body() {
        // A long string overflows the budget: the counted marker is emitted as
        // its own truncation-styled span, after the closing quote.
        let value = string(&"a".repeat(46), MissingData::None);
        let lines = binding_lines(&binding("msg", value), 40);
        let line = lines.first().expect("expected a rendered line");
        assert!(
            line.contains(&style_truncation("...(+32)")),
            "expected styled `...(+32)` marker: {line:?}"
        );
    }

    #[test]
    fn capture_omission_stays_visible_with_or_without_width_limits() {
        let local = binding("msg", string("hello", MissingData::Count(5)));
        for no_truncate in [false, true] {
            let mut lines = Vec::new();
            push_binding_lines(&mut lines, &local, 80, no_truncate, &mut formatter()).unwrap();
            let line = lines.first().expect("expected a rendered line");
            assert!(
                line.contains(&style_truncation("...(+5)")),
                "expected capture count marker: {line:?}"
            );
            assert!(
                strip_ansi(line).contains("\"hello\""),
                "expected quoted body: {line:?}"
            );
        }
    }

    #[test]
    fn truncates_long_multiline_items() {
        let value = generic(
            "Thing",
            &[
                (
                    "alpha",
                    string(&"abcdefghijklmnopqrstuvwxyz".repeat(3), MissingData::None),
                ),
                ("beta", num(2)),
            ],
            MissingData::None,
        );
        let lines = strip_ansi_lines(binding_lines(&binding("wide", value), 80));
        assert!(lines.iter().any(|line| line.contains("...(+")));
    }

    #[test]
    fn nested_path_argument_keeps_list_omission_visible() {
        let path = generic(
            "Path",
            &[(
                "_wrapped",
                CapturedValue::simple(SimpleValue::Path {
                    type_name: CapturedPart::complete(b"PosixPath".to_vec()),
                    flavor: PathType::Posix,
                    path: CapturedPart::complete(
                        "/tmp/example/workspaces01/demo/notebooks/release_20260101-000000/environment/upstream/venv/bin/python".into(),
                    ),
                }),
            )],
            MissingData::None,
        );
        let args = list(
            vec![
                path,
                string("-c", MissingData::None),
                string(
                    "from importlib.metadata import version; print(version('jupyterlab'))",
                    MissingData::None,
                ),
            ],
            MissingData::None,
        );
        let popen = generic(
            "Popen",
            &[("args", args.clone()), ("pid", num(201387))],
            MissingData::None,
        );
        let nested = strip_ansi_lines(binding_lines(&binding("self", popen), 120));
        let args_line = nested.iter().find(|line| line.contains("args=")).unwrap();
        assert!(args_line.contains("))>, ...(+2)]"), "{args_line}");
        assert!(args_line.chars().count() <= 120, "{args_line}");

        let direct = strip_ansi_lines(binding_lines(&binding("args", args), 120));
        assert!(direct[1].ends_with("...(+36))>,"), "{direct:?}");
        assert_eq!(direct[2], "                 \"-c\",");
    }

    #[test]
    fn binding_name_control_bytes_are_escaped() {
        // A name carrying an ESC byte must not reach the terminal raw: it is
        // escaped the same way nested attribute labels are. Strip ANSI first so
        // the only ESC bytes we could see would be smuggled from the name.
        let evil = binding("na\u{1b}me", num(1));
        let lines = strip_ansi_lines(binding_lines(&evil, 120));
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
        let value = generic("Point", &[("x", num(1))], MissingData::None);
        let lines = strip_ansi_lines(binding_lines(&binding("café", value), 120));
        assert_eq!(lines, vec!["               café: Point<x=1>"]);
    }

    #[test]
    fn omitted_marker_wording_matches_namespace() {
        let mut globals = Vec::new();
        push_omitted_marker(&mut globals, true, MissingData::Unknown, &mut formatter()).unwrap();
        assert_eq!(
            strip_ansi_lines(globals),
            ["               ...: more globals omitted"]
        );

        let mut locals = Vec::new();
        push_omitted_marker(&mut locals, false, MissingData::Unknown, &mut formatter()).unwrap();
        assert_eq!(
            strip_ansi_lines(locals),
            ["               ...: more locals omitted"]
        );
    }

    #[test]
    fn no_truncate_emits_full_string_without_marker() {
        // A string far wider than the line budget is emitted in full, with no
        // `...` marker, when no-truncate (verbose) is in force.
        let body = "a".repeat(300);
        let value = string(&body, MissingData::None);
        let lines = strip_ansi_lines(binding_lines_no_truncate(&binding("msg", value), 40));
        assert_eq!(lines, [format!("               msg: \"{body}\"")]);
    }

    #[test]
    fn no_truncate_emits_all_container_items_without_marker() {
        // Every element of a wide list is rendered (across multiline items) with
        // no trailing `...(+N)` marker.
        let big: Vec<CapturedValue> = (0..40).map(num).collect();
        let value = list(big, MissingData::None);
        let lines = strip_ansi_lines(binding_lines_no_truncate(&binding("xs", value), 40));
        let mut expected = vec!["               xs: [".to_string()];
        expected.extend((0..39).map(|n| format!("                 {n},")));
        expected.push("                 39".to_string());
        expected.push("               ]".to_string());
        assert_eq!(lines, expected);
    }
}

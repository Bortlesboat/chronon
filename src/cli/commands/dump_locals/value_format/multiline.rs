//! Decide when a value should wrap across multiple lines and split it.

use chronon::NodeKind;
use colored::Colorize;

use super::scan::{scan_balanced_until, ScanBoundary};
use super::style::style_delimiter;
use super::tokens::{parse_generic_value, style_container_value, GenericValue};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MultilineValue<'a> {
    pub shape: MultilineShape,
    pub open: &'a str,
    pub items: Vec<&'a str>,
    pub close: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MultilineShape {
    GenericAttrs,
    Wrapped,
}

pub(super) fn multiline_value(value: &str, kind: NodeKind) -> Option<MultilineValue<'_>> {
    match kind {
        NodeKind::Generic => multiline_generic_value(value),
        NodeKind::List => multiline_wrapped_value(value, "[", "]"),
        NodeKind::Tuple => multiline_wrapped_value(value, "(", ")"),
        NodeKind::Dict => multiline_wrapped_value(value, "{", "}"),
        NodeKind::Set => multiline_wrapped_value(value, "frozenset({", "})")
            .or_else(|| multiline_wrapped_value(value, "{", "}")),
        _ => None,
    }
}

fn multiline_generic_value(value: &str) -> Option<MultilineValue<'_>> {
    let GenericValue::Attributes {
        type_name,
        attrs,
        closed: true,
    } = parse_generic_value(value)
    else {
        return None;
    };
    let items = split_top_level_items(attrs)?;
    Some(MultilineValue {
        shape: MultilineShape::GenericAttrs,
        open: &value[..type_name.len() + 1],
        items,
        close: ">",
    })
}

fn multiline_wrapped_value<'a>(
    value: &'a str,
    open: &'static str,
    close: &'static str,
) -> Option<MultilineValue<'a>> {
    let inner = value.strip_prefix(open)?.strip_suffix(close)?;
    let items = split_top_level_items(inner)?;
    Some(MultilineValue {
        shape: MultilineShape::Wrapped,
        open,
        items,
        close,
    })
}

fn split_top_level_items(value: &str) -> Option<Vec<&str>> {
    if value.trim().is_empty() {
        return None;
    }

    let mut items = Vec::new();
    let mut start = 0usize;

    while start < value.len() {
        let end = scan_balanced_until(value, start, |ch, depth_before, _depth_after| {
            (ch == ',' && depth_before == 0).then_some(ScanBoundary::Before)
        });
        let item = value[start..end].trim();
        if !item.is_empty() {
            items.push(item);
        }

        let Some(ch) = value[end..].chars().next() else {
            break;
        };
        if ch != ',' {
            break;
        }
        start = end + ch.len_utf8();
    }

    (items.len() > 1).then_some(items)
}

pub(super) fn style_multiline_open(value: &MultilineValue<'_>) -> String {
    match value.shape {
        MultilineShape::GenericAttrs => {
            let type_name = value.open.trim_end_matches('<');
            format!("{}{}", type_name.white().italic(), style_delimiter("<"))
        }
        MultilineShape::Wrapped => style_container_value(value.open),
    }
}

pub(super) fn style_multiline_close(value: &MultilineValue<'_>) -> String {
    match value.shape {
        MultilineShape::GenericAttrs => style_delimiter(value.close),
        MultilineShape::Wrapped => style_container_value(value.close),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_only_on_top_level_commas() {
        // GIVEN
        let raw = "a=[1, 2], b={\"x\": \"y,z\"}, c=Thing<d=1, e=2>";

        // WHEN
        let items = split_top_level_items(raw).expect("split items");

        // THEN
        assert_eq!(
            items,
            vec!["a=[1, 2]", "b={\"x\": \"y,z\"}", "c=Thing<d=1, e=2>"]
        );
    }
}

//! Render a [`Preview`] tree to styled, width-fitted CLI text.
//!
//! This is where all display decisions live: escaping and quoting scalars,
//! choosing brackets for containers, emitting truncation markers, coloring each
//! token by its structural role, and fitting the whole thing to a character
//! budget. The engine handed us a marker-free tree of raw data; nothing here
//! re-parses a rendered string.

use chronon_python_engine::preview::{
    AtomKind, Bounded, Edge, Omitted, Preview, ScalarPreview, Sentinel,
};
use chronon_python_engine::NodeKind;

use super::fit::{fit_scalar, Affixes, BodyUnits, Escape, FittedScalar};
use super::marker::{chars_count, marker_text, ELLIPSIS};
use super::style::{
    style_binding_name, style_bytes, style_constant, style_delimiter, style_key, style_number,
    style_separator, style_string, style_truncation,
};

/// Below these budgets a child is too cramped to bother rendering.
const MIN_ANY_CHILD_BUDGET: usize = 6;
const MIN_CONTAINER_CHILD_BUDGET: usize = 8;
const EDGE_SEP: &str = ", ";

/// A rendered value: the ANSI-styled text and its *visible* width (excluding
/// escape codes), so callers can budget without stripping ANSI.
pub(crate) struct Rendered {
    pub styled: String,
    pub width: usize,
}

impl Rendered {
    fn empty() -> Self {
        Self {
            styled: String::new(),
            width: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.width == 0
    }
}

/// Render a preview to at most `budget` visible chars.
pub(crate) fn render_preview(pv: &Preview, budget: usize) -> Rendered {
    let rendered = match pv {
        Preview::Scalar(s) => render_scalar(s, budget),
        Preview::Composite {
            kind,
            type_name,
            items,
            omitted,
        } => render_composite(*kind, type_name, items, *omitted, budget),
    };
    clamp_to_budget(rendered, budget)
}

/// Enforce the character-budget limit at the render exit point.
/// The reported width and rendered value do not exceed `budget`.
fn clamp_to_budget(rendered: Rendered, budget: usize) -> Rendered {
    if rendered.width <= budget {
        return rendered;
    }

    // No room for body beside the marker: bare (unstyled) clamped ellipsis.
    if budget <= ELLIPSIS.len() {
        return Rendered {
            styled: ELLIPSIS[..budget].to_string(),
            width: budget,
        };
    }

    let keep = budget - ELLIPSIS.len();
    let mut out = String::new();
    let mut visible = 0usize;
    let mut chars = rendered.styled.chars().peekable();
    while let Some(ch) = chars.next() {
        // Copy an SGR escape (`\x1b[…m`) verbatim; it adds no visible width.
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            out.push(ch);
            out.push('[');
            chars.next();
            for code_ch in chars.by_ref() {
                out.push(code_ch);
                if code_ch.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        if visible == keep {
            break;
        }
        out.push(ch);
        visible += 1;
    }

    // Close any span left open by the cut, then append the styled marker.
    out.push_str("\x1b[0m");
    out.push_str(&style_truncation(ELLIPSIS));
    Rendered {
        styled: out,
        width: visible + ELLIPSIS.len(),
    }
}

/// A container/object preview split for multiline display: styled open/close
/// tokens and one styled body per item, each fitted to `item_budget`. Returned
/// only for a `Composite` with more than one item, where splitting is worthwhile.
pub(crate) struct Multiline {
    pub open: String,
    pub items: Vec<String>,
    pub close: String,
}

pub(crate) fn multiline(pv: &Preview, item_budget: usize) -> Option<Multiline> {
    let Preview::Composite {
        kind,
        type_name,
        items,
        omitted,
    } = pv
    else {
        return None;
    };
    if items.len() <= 1 {
        return None;
    }
    let b = brackets(*kind, type_name);
    let open = {
        let mut s = String::new();
        if !b.prefix.is_empty() {
            s.push_str(&style_container_prefix(&b.prefix, *kind));
        }
        s.push_str(&style_delimiter(b.open));
        s
    };
    let close = {
        let mut s = style_delimiter(b.close);
        if !b.suffix.is_empty() {
            s.push_str(&style_delimiter(b.suffix));
        }
        s
    };

    let mut rendered_items: Vec<String> = Vec::with_capacity(items.len());
    let mut dropped_for_budget = 0usize;

    // skip empty lines (lines that don't fit the budget and need to be dropped)
    for edge in items {
        let piece = render_edge(edge, item_budget, b.kv_separator);
        if piece.is_empty() {
            dropped_for_budget += 1;
            continue;
        }
        rendered_items.push(piece.styled);
    }

    let displayed = omitted.combine(dropped_for_budget);
    if let Some(marker) = marker_text(displayed, item_budget) {
        rendered_items.push(style_truncation(&marker));
    }
    Some(Multiline {
        open,
        items: rendered_items,
        close,
    })
}

fn render_scalar(s: &ScalarPreview, budget: usize) -> Rendered {
    match s {
        ScalarPreview::Atom { text, kind } => {
            let fitted = fit_scalar(
                &BodyUnits::Text(text),
                Escape::None,
                &Affixes::default(),
                Omitted::None,
                budget,
            );
            let style = match kind {
                AtomKind::Constant => style_constant as fn(&str) -> String,
                AtomKind::Number => style_number as fn(&str) -> String,
            };
            style_fitted(&fitted, style)
        }
        ScalarPreview::Str(b) => {
            let fitted = fit_scalar(
                &BodyUnits::Text(b.as_str()),
                Escape::Str,
                &Affixes {
                    quote: Some('"'),
                    ..Affixes::default()
                },
                b.omitted,
                budget,
            );
            style_fitted(&fitted, style_string)
        }
        ScalarPreview::Bytes(b) => {
            let fitted = fit_scalar(
                &BodyUnits::Bytes(&b.value),
                Escape::Byte,
                &Affixes {
                    quote: Some('"'),
                    byte_prefix: true,
                    ..Affixes::default()
                },
                b.omitted,
                budget,
            );
            style_fitted(&fitted, style_bytes)
        }
        ScalarPreview::ReprCall { type_name, inner } => {
            let fitted = fit_scalar(
                &BodyUnits::Text(inner.as_str()),
                Escape::Str,
                &Affixes {
                    quote: Some('\''),
                    call: Some(type_name),
                    ..Affixes::default()
                },
                inner.omitted,
                budget,
            );
            // Keep the path's marker inside `Type(...)`, after its quoted string.
            style_fitted(&fitted, style_string)
        }
        ScalarPreview::Addr { type_name, addr } => render_addr(type_name, *addr, budget),
        ScalarPreview::Sentinel(kind) => {
            let text = match kind {
                Sentinel::Unknown => "<?>",
                Sentinel::Recursion => "<recursion>",
            };
            let fitted = fit_scalar(
                &BodyUnits::Text(text),
                Escape::None,
                &Affixes::default(),
                Omitted::None,
                budget,
            );
            style_fitted(&fitted, style_truncation)
        }
    }
}

fn render_addr(type_name: &str, addr: usize, budget: usize) -> Rendered {
    use colored::Colorize;

    let chrome = format!("< at 0x{addr:x}>");
    let chrome_width = chars_count(&chrome);
    let fitted = fit_scalar(
        &BodyUnits::Text(type_name),
        Escape::None,
        &Affixes::default(),
        Omitted::None,
        budget.saturating_sub(chrome_width),
    );

    let mut styled = String::new();
    styled.push_str(&"<".bright_black().to_string());
    styled.push_str(&fitted.body.white().italic().to_string());
    if !fitted.marker.is_empty() {
        styled.push_str(&style_truncation(&fitted.marker));
    }
    styled.push_str(&" at ".bright_black().to_string());
    styled.push_str(&format!("0x{addr:x}").bright_black().italic().to_string());
    styled.push_str(&">".bright_black().to_string());

    Rendered {
        styled,
        width: chrome_width + fitted.width,
    }
}

/// Style a fitted scalar: the body via `body_style`, the trailing marker as
/// truncation, distinct spans.
fn style_fitted(fitted: &FittedScalar, body_style: fn(&str) -> String) -> Rendered {
    let mut styled = String::new();
    if !fitted.body.is_empty() {
        styled.push_str(&body_style(&fitted.body));
    }
    if !fitted.marker.is_empty() {
        styled.push_str(&style_truncation(&fitted.marker));
    }
    if !fitted.suffix.is_empty() {
        styled.push_str(&body_style(fitted.suffix));
    }
    Rendered {
        styled,
        width: fitted.width,
    }
}

/// Bracket/separator vocabulary for a container kind, derived CLI-side from the
/// coarse kind and the resolved type name.
struct Brackets {
    open: &'static str,
    close: &'static str,
    prefix: String,
    suffix: &'static str,
    kv_separator: &'static str,
    empty: String,
    trailing_comma_singleton: bool,
    /// The prefix is unbounded engine data (a generic object's type name) rather
    /// than a fixed literal, so it must be width-fit against the budget.
    dynamic_prefix: bool,
}

fn brackets(kind: NodeKind, type_name: &str) -> Brackets {
    match kind {
        NodeKind::List => Brackets {
            open: "[",
            close: "]",
            prefix: String::new(),
            suffix: "",
            kv_separator: "",
            empty: "[]".to_string(),
            trailing_comma_singleton: false,
            dynamic_prefix: false,
        },
        NodeKind::Tuple => Brackets {
            open: "(",
            close: ")",
            prefix: String::new(),
            suffix: "",
            kv_separator: "",
            empty: "()".to_string(),
            trailing_comma_singleton: true,
            dynamic_prefix: false,
        },
        NodeKind::Dict => Brackets {
            open: "{",
            close: "}",
            prefix: String::new(),
            suffix: "",
            kv_separator: ": ",
            empty: "{}".to_string(),
            trailing_comma_singleton: false,
            dynamic_prefix: false,
        },
        NodeKind::Set if type_name == "frozenset" => Brackets {
            open: "{",
            close: "}",
            prefix: "frozenset(".to_string(),
            suffix: ")",
            kv_separator: "",
            empty: "frozenset()".to_string(),
            trailing_comma_singleton: false,
            dynamic_prefix: false,
        },
        NodeKind::Set => Brackets {
            open: "{",
            close: "}",
            prefix: String::new(),
            suffix: "",
            kv_separator: "",
            empty: "set()".to_string(),
            trailing_comma_singleton: false,
            dynamic_prefix: false,
        },
        // Generic object: `Type<attr=…>`.
        _ => {
            let name = if type_name.is_empty() {
                "object"
            } else {
                type_name
            };
            Brackets {
                open: "<",
                close: ">",
                prefix: name.to_string(),
                suffix: "",
                kv_separator: "=",
                // Unused: a dynamic prefix takes the assembly path even when
                // empty, so the `Type<>` form is built there, not from here.
                empty: String::new(),
                trailing_comma_singleton: false,
                dynamic_prefix: true,
            }
        }
    }
}

fn render_composite(
    kind: NodeKind,
    type_name: &str,
    items: &[Edge],
    planner_omitted: Omitted,
    budget: usize,
) -> Rendered {
    let b = brackets(kind, type_name);

    if items.is_empty() && !planner_omitted.is_some() && !b.dynamic_prefix {
        return style_container_text(&b.empty);
    }

    let suffix_len = chars_count(b.suffix);
    let open_len = chars_count(b.open);
    let close_len = chars_count(b.close);

    // A dynamic prefix (a generic type name) is unbounded engine data, so fit it
    // to what's left after the brackets.
    let (prefix_styled, prefix_len) = fit_prefix(
        &b,
        kind,
        budget.saturating_sub(open_len + close_len + suffix_len),
    );

    let mut inner = String::new(); // styled inner (between open and close)
    let mut inner_width = 0usize; // visible width accumulated into `inner`
    let mut remaining = budget.saturating_sub(prefix_len + suffix_len + open_len + close_len);
    let mut first = true;
    let total = items.len();
    let mut shown = 0usize;

    for edge in items {
        if remaining < MIN_ANY_CHILD_BUDGET {
            break;
        }
        let comma_len = if first { 0 } else { chars_count(EDGE_SEP) };
        if remaining <= comma_len {
            break;
        }
        let edge_budget = remaining - comma_len;

        let mut piece = render_edge(edge, edge_budget, b.kv_separator);
        if piece.is_empty() || piece.width > edge_budget {
            break;
        }

        // Less than `, ...` cannot fit another child. Shorten this one only
        // when a separate marker is needed, then stop rendering children.
        let tail_marker = if edge_budget - piece.width < EDGE_SEP.len() + ELLIPSIS.len() {
            marker_text(
                planner_omitted.combine(total - shown - 1),
                edge_budget.saturating_sub(EDGE_SEP.len()),
            )
        } else {
            None
        };
        if let Some(marker) = &tail_marker {
            let child_budget = edge_budget.saturating_sub(EDGE_SEP.len() + chars_count(marker));
            piece = render_edge(edge, child_budget, b.kv_separator);
            if piece.is_empty() {
                break;
            }
        }

        if !first {
            inner.push_str(&style_separator(EDGE_SEP));
            inner_width += chars_count(EDGE_SEP);
        }
        inner.push_str(&piece.styled);
        inner_width += piece.width;
        remaining = remaining.saturating_sub(comma_len + piece.width);
        first = false;
        shown += 1;
        if tail_marker.is_some() {
            break;
        }
    }

    // Merge planner-omitted children with any dropped for budget.
    let dropped_for_budget = total - shown;
    let displayed = planner_omitted.combine(dropped_for_budget);

    let marker_budget = remaining.saturating_sub(if first { 0 } else { EDGE_SEP.len() });
    if let Some(marker) = marker_text(displayed, marker_budget) {
        if !first {
            inner.push_str(&style_separator(EDGE_SEP));
            inner_width += EDGE_SEP.len();
        }
        inner.push_str(&style_truncation(&marker));
        inner_width += chars_count(&marker);
    } else if b.trailing_comma_singleton && shown == 1 && !displayed.is_some() && remaining >= 1 {
        inner.push_str(&style_separator(","));
        inner_width += 1;
    }

    // Assemble: prefix + open + inner + close + suffix.
    let mut styled = String::new();
    styled.push_str(&prefix_styled);
    styled.push_str(&style_delimiter(b.open));
    styled.push_str(&inner);
    styled.push_str(&style_delimiter(b.close));
    if !b.suffix.is_empty() {
        styled.push_str(&style_delimiter(b.suffix));
    }

    let width = prefix_len + open_len + inner_width + close_len + suffix_len;
    Rendered { styled, width }
}

/// Fit and style a container prefix to `budget`, returning styled text and its
/// visible width. A fixed prefix (`frozenset(`, or none) is emitted whole and
/// the final clamp handles it. A dynamic prefix (a generic type name) is
/// unbounded engine data, so it is width-fit with a counted marker
/// (`LongNa...(+66)`) rather than left to overflow into a bare `...`.
fn fit_prefix(b: &Brackets, kind: NodeKind, budget: usize) -> (String, usize) {
    if b.prefix.is_empty() {
        return (String::new(), 0);
    }
    if !b.dynamic_prefix {
        return (
            style_container_prefix(&b.prefix, kind),
            chars_count(&b.prefix),
        );
    }
    let FittedScalar {
        body,
        marker,
        width,
        ..
    } = fit_scalar(
        &BodyUnits::Text(&b.prefix),
        Escape::Str,
        &Affixes::default(),
        Omitted::None,
        budget,
    );
    let mut styled = style_container_prefix(&body, kind);
    if !marker.is_empty() {
        styled.push_str(&style_truncation(&marker));
    }
    (styled, width)
}

/// Accumulates the styled fragments of one edge while tracking the visible
/// width still available for the rest of it.
struct EdgeBuilder {
    styled: String,
    width: usize,
    remaining: usize,
}

impl EdgeBuilder {
    fn new(budget: usize) -> Self {
        Self {
            styled: String::new(),
            width: 0,
            remaining: budget,
        }
    }

    /// Append already-styled text of known visible width, debiting the budget.
    fn push(&mut self, styled: &str, width: usize) {
        self.styled.push_str(styled);
        self.width += width;
        self.remaining = self.remaining.saturating_sub(width);
    }

    /// Fit `child` into the remaining budget and append it. Returns `None`
    /// when the child needs more room than is left or renders to nothing.
    fn push_child(&mut self, child: &Preview) -> Option<()> {
        let floor = match child {
            Preview::Composite { .. } => MIN_CONTAINER_CHILD_BUDGET,
            Preview::Scalar(_) => MIN_ANY_CHILD_BUDGET,
        };
        if self.remaining < floor {
            return None;
        }
        let rendered = render_preview(child, self.remaining);
        if rendered.is_empty() {
            return None;
        }
        self.push(&rendered.styled, rendered.width);
        Some(())
    }
}

/// Render one edge to at most `budget`, matching its three concrete shapes: a
/// bare list/set element, a `key: value` dict entry, or a `label=value` object
/// attribute.
fn render_edge(edge: &Edge, budget: usize, kv_sep: &'static str) -> Rendered {
    let mut b = EdgeBuilder::new(budget);
    match render_edge_into(&mut b, edge, kv_sep) {
        Some(()) => Rendered {
            styled: b.styled,
            width: b.width,
        },
        None => Rendered::empty(),
    }
}

/// Build the edge into `b`, or return `None` if any part cannot fit. In that
/// case, the caller discards the whole edge.
fn render_edge_into(b: &mut EdgeBuilder, edge: &Edge, kv_sep: &'static str) -> Option<()> {
    let kv_sep_len = chars_count(kv_sep);
    match edge {
        Edge::Value(value) => b.push_child(value),

        Edge::Attr { label, value } => {
            let (label_text, label_width) = render_attr_label(label);
            // Reserve `label=` and leave at least a scalar's minimum for the value.
            if b.remaining < label_width + kv_sep_len + MIN_ANY_CHILD_BUDGET {
                return None;
            }
            b.push(&label_text, label_width);
            b.push(&style_delimiter(kv_sep), kv_sep_len);
            b.push_child(value)
        }

        Edge::KeyValue { key, value } => {
            b.push_child(key)?;
            // Reserve `: ` and leave at least a scalar's minimum for the value.
            if b.remaining < kv_sep_len + MIN_ANY_CHILD_BUDGET {
                return None;
            }
            b.push(&style_delimiter(kv_sep), kv_sep_len);
            b.push_child(value)
        }
    }
}

/// Render an object-attribute label: bare for identifiers, `["not an id"]` for
/// everything else. Returns styled text and its visible width.
fn render_attr_label(label: &Bounded<String>) -> (String, usize) {
    if is_ascii_identifier(label.as_str()) {
        let text = label.as_str();
        (style_key(text), chars_count(text))
    } else {
        // Non-identifier: quote + escape + bracket-wrap, styled as a string key.
        let fitted = fit_scalar(
            &BodyUnits::Text(label.as_str()),
            Escape::Str,
            &Affixes {
                quote: Some('"'),
                brackets: true,
                ..Affixes::default()
            },
            label.omitted,
            usize::MAX,
        );
        let styled = style_string(&fitted.body);
        (styled, fitted.width)
    }
}

/// Escape, width-fit, and style a binding/argument name.
pub(crate) fn render_name(name: &Bounded<String>, budget: usize) -> (String, usize) {
    let scalar = fit_scalar(
        &BodyUnits::Text(name.as_str()),
        Escape::Str,
        &Affixes::default(),
        name.omitted,
        budget,
    );
    let mut styled = style_binding_name(&scalar.body);
    if !scalar.marker.is_empty() {
        styled.push_str(&style_truncation(&scalar.marker));
    }
    (styled, scalar.width)
}

fn is_ascii_identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first == b'_' || first.is_ascii_alphabetic()) {
        return false;
    }
    bytes.all(|b| b == b'_' || b.is_ascii_alphanumeric())
}

fn style_container_text(text: &str) -> Rendered {
    // An empty container marker (`[]`, `set()`, `Type<>`): delimiters dim.
    Rendered {
        styled: style_delimiter(text),
        width: chars_count(text),
    }
}

fn style_container_prefix(prefix: &str, kind: NodeKind) -> String {
    use colored::Colorize;
    match kind {
        // Generic object type name: white italic (matches the old renderer).
        NodeKind::Generic => prefix.white().italic().to_string(),
        // `frozenset(` prefix: dim like a delimiter.
        _ => style_delimiter(prefix),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronon_test_support::strip_ansi;

    fn plain(preview: &Preview, budget: usize) -> String {
        strip_ansi(&render_preview(preview, budget).styled)
    }

    fn atom(text: &str, kind: AtomKind) -> Preview {
        Preview::Scalar(ScalarPreview::Atom {
            text: text.to_string(),
            kind,
        })
    }

    fn str_scalar(value: &str, omitted: Omitted) -> Preview {
        Preview::Scalar(ScalarPreview::Str(Bounded::partial(
            value.to_string(),
            omitted,
        )))
    }

    fn composite(kind: NodeKind, type_name: &str, items: Vec<Edge>, omitted: Omitted) -> Preview {
        Preview::Composite {
            kind,
            type_name: type_name.to_string(),
            items,
            omitted,
        }
    }

    #[test]
    fn scalar_string_is_quoted() {
        assert_eq!(plain(&str_scalar("hello", Omitted::None), 80), "\"hello\"");
    }

    #[test]
    fn string_marker_sits_after_closing_quote() {
        // The counted marker is a separate span *after* the closing quote.
        let pv = str_scalar("AAAA", Omitted::Count(59));
        assert_eq!(plain(&pv, 80), "\"AAAA\"...(+59)");

        let pv = str_scalar("é🦀\nrest", Omitted::Count(59));
        for (budget, expected) in [
            (11, "\"é\"...(+65)"),
            (13, "\"é🦀\"...(+64)"),
            (14, "\"é🦀\\n\"...(+63)"),
        ] {
            assert_eq!(plain(&pv, budget), expected);
        }
        assert_eq!(
            plain(&str_scalar("\u{202e}rest", Omitted::Count(59)), 11),
            "\"\"...(+64)"
        );
    }

    #[test]
    fn bytes_render_as_b_literal() {
        let pv = Preview::Scalar(ScalarPreview::Bytes(Bounded::complete(vec![0xff, b'A'])));
        assert_eq!(plain(&pv, 80), "b\"\\xffA\"");

        let pv = Preview::Scalar(ScalarPreview::Bytes(Bounded::partial(
            vec![0xff, b'A', b'\n'],
            Omitted::Count(9),
        )));
        for (budget, expected) in [
            (14, "b\"\"...(+12)"),
            (16, "b\"\\xffA\"...(+10)"),
            (17, "b\"\\xffA\"...(+10)"),
            (18, "b\"\\xffA\\n\"...(+9)"),
        ] {
            assert_eq!(plain(&pv, budget), expected);
        }
    }

    #[test]
    fn atoms_render_verbatim() {
        assert_eq!(plain(&atom("None", AtomKind::Constant), 80), "None");
        assert_eq!(plain(&atom("42", AtomKind::Number), 80), "42");
    }

    #[test]
    fn empty_and_populated_list() {
        assert_eq!(
            plain(&composite(NodeKind::List, "", vec![], Omitted::None), 80),
            "[]"
        );
        let items = vec![
            Edge::Value(atom("1", AtomKind::Number)),
            Edge::Value(atom("2", AtomKind::Number)),
        ];
        assert_eq!(
            plain(&composite(NodeKind::List, "", items, Omitted::None), 80),
            "[1, 2]"
        );
    }

    #[test]
    fn singleton_tuple_has_trailing_comma() {
        let items = vec![Edge::Value(atom("1", AtomKind::Number))];
        assert_eq!(
            plain(&composite(NodeKind::Tuple, "", items, Omitted::None), 80),
            "(1,)"
        );
    }

    #[test]
    fn dict_uses_kv_separator() {
        let items = vec![Edge::KeyValue {
            key: str_scalar("k", Omitted::None),
            value: atom("1", AtomKind::Number),
        }];
        assert_eq!(
            plain(&composite(NodeKind::Dict, "", items, Omitted::None), 80),
            "{\"k\": 1}"
        );
    }

    #[test]
    fn frozenset_wraps_in_call() {
        let items = vec![Edge::Value(atom("1", AtomKind::Number))];
        assert_eq!(
            plain(
                &composite(NodeKind::Set, "frozenset", items, Omitted::None),
                80
            ),
            "frozenset({1})"
        );
    }

    #[test]
    fn planner_omitted_container_shows_counted_marker() {
        let items = vec![
            Edge::Value(atom("1", AtomKind::Number)),
            Edge::Value(atom("2", AtomKind::Number)),
        ];
        // 12 total, 2 planned -> 10 omitted.
        let pv = composite(NodeKind::List, "", items, Omitted::Count(10));
        assert_eq!(plain(&pv, 80), "[1, 2, ...(+10)]");
    }

    #[test]
    fn object_attrs_render_as_type_angle_brackets() {
        let items = vec![
            Edge::Attr {
                label: Bounded::complete("x".to_string()),
                value: atom("1", AtomKind::Number),
            },
            Edge::Attr {
                label: Bounded::complete("y".to_string()),
                value: atom("2", AtomKind::Number),
            },
        ];
        let pv = composite(NodeKind::Generic, "Point", items, Omitted::None);
        assert_eq!(plain(&pv, 80), "Point<x=1, y=2>");
    }

    #[test]
    fn non_identifier_attr_label_is_bracket_wrapped() {
        let items = vec![Edge::Attr {
            label: Bounded::complete("not an id".to_string()),
            value: atom("1", AtomKind::Number),
        }];
        let pv = composite(NodeKind::Generic, "T", items, Omitted::None);
        assert_eq!(plain(&pv, 80), "T<[\"not an id\"]=1>");
    }

    #[test]
    fn depth_limited_nonempty_container_shows_marker_not_empty() {
        // Composite with no items but Unknown omission (depth cutoff) must render
        // a marker, never look like an empty `[]`.
        let pv = composite(NodeKind::Dict, "", vec![], Omitted::Unknown);
        let out = plain(&pv, 80);
        assert!(out.contains("..."), "expected marker, got {out}");
        assert_ne!(out, "{}");
    }

    #[test]
    fn narrow_budget_never_exceeds_it() {
        // `width` (the reported column count) must stay within budget...
        let items: Vec<Edge> = (0..12)
            .map(|i| Edge::Value(atom(&i.to_string(), AtomKind::Number)))
            .collect();
        let pv = composite(NodeKind::List, "", items, Omitted::Count(0));
        for budget in 4..=40 {
            let w = render_preview(&pv, budget).width;
            assert!(w <= budget, "budget {budget}: width {w}");
        }
    }

    /// Every container shape, empty and populated (incl. a long generic type
    /// name and a boundary singleton), must fit the budget in both the reported
    /// `width` and the actual rendered string, even at a zero budget.
    #[test]
    fn no_container_shape_ever_exceeds_its_budget() {
        let long = "T".repeat(96);
        let one = || vec![Edge::Value(atom("1", AtomKind::Number))];
        let kv = || {
            vec![Edge::KeyValue {
                key: str_scalar("k", Omitted::None),
                value: atom("1", AtomKind::Number),
            }]
        };
        let cases = vec![
            composite(NodeKind::Generic, &long, vec![], Omitted::None),
            composite(NodeKind::Generic, &long, one(), Omitted::None),
            composite(NodeKind::Tuple, "", one(), Omitted::None),
            composite(NodeKind::List, "", one(), Omitted::None),
            composite(NodeKind::Set, "frozenset", one(), Omitted::None),
            composite(NodeKind::Set, "", one(), Omitted::None),
            composite(NodeKind::Dict, "", kv(), Omitted::None),
        ];
        for pv in &cases {
            for budget in 0..=100 {
                let r = render_preview(pv, budget);
                assert!(r.width <= budget, "reported width {} > {budget}", r.width);
                let actual = chars_count(&strip_ansi(&r.styled));
                assert!(
                    actual <= budget,
                    "rendered width {actual} > {budget}: {pv:?}"
                );
            }
        }
    }

    #[test]
    fn clamp_preserves_styling_and_closes_the_span() {
        // A fixed empty container below its literal width is clamped. The cut
        // keeps ANSI styling, ends the body with an explicit reset before the
        // marker (so color can't bleed), and still fits the budget visibly.
        colored::control::set_override(true);
        let pv = composite(NodeKind::Set, "frozenset", vec![], Omitted::None);
        let r = render_preview(&pv, 5);

        assert_eq!(strip_ansi(&r.styled), "fr...");
        assert_eq!(r.width, 5);
        // The body carried color (not a plain cut) ...
        assert!(
            r.styled.contains("\u{1b}["),
            "expected styling preserved: {:?}",
            r.styled
        );
        // ... and a reset precedes the trailing marker, so nothing bleeds.
        assert!(
            r.styled
                .contains(&format!("\u{1b}[0m{}", style_truncation("..."))),
            "expected reset before marker: {:?}",
            r.styled
        );
        colored::control::unset_override();
    }

    #[test]
    fn long_generic_name_is_fit_with_a_counted_marker() {
        // An empty `T…T<>` can exceed the budget on its type name alone. The
        // name is unbounded engine data, so it is width-fit with a
        // *counted* marker inside the angle brackets, not flattened to a bare
        // `...` by the clamp, which would throw the drop count away.

        let pv = composite(NodeKind::Generic, &"T".repeat(96), vec![], Omitted::None);
        let out = plain(&pv, 40);
        assert!(
            chars_count(&out) <= 40,
            "width {}: {out:?}",
            chars_count(&out)
        );
        // 30 kept + `...(+66)` (8) + `<>` (2) = 40; the count survives.
        assert_eq!(out, format!("{}...(+66)<>", "T".repeat(30)));
    }

    #[test]
    fn empty_generic_renders_type_angle_brackets() {
        // A generic with no attrs still shows its (bounded) type name.
        assert_eq!(
            plain(
                &composite(NodeKind::Generic, "Point", vec![], Omitted::None),
                80
            ),
            "Point<>"
        );
    }

    #[test]
    fn singleton_tuple_comma_is_dropped_at_the_boundary() {
        // A singleton whose element fills the budget exactly leaves no column for
        // the trailing comma: it is dropped rather than overflowing. `"abcd"`
        // renders 6 wide, so `("abcd")` is 8 and `("abcd",)` is 9.
        let pv = composite(
            NodeKind::Tuple,
            "",
            vec![Edge::Value(str_scalar("abcd", Omitted::None))],
            Omitted::None,
        );
        assert_eq!(plain(&pv, 8), "(\"abcd\")");
        // With room, the comma returns.
        assert_eq!(plain(&pv, 9), "(\"abcd\",)");
    }

    #[test]
    fn repr_call_wraps_path() {
        let pv = Preview::Scalar(ScalarPreview::ReprCall {
            type_name: "PosixPath".to_string(),
            inner: Bounded::complete("/tmp/x".to_string()),
        });
        assert_eq!(plain(&pv, 80), "PosixPath('/tmp/x')");
    }

    #[test]
    fn addr_scalar_formats_hex() {
        let pv = Preview::Scalar(ScalarPreview::Addr {
            type_name: "module".to_string(),
            addr: 0xabc,
        });
        assert_eq!(plain(&pv, 80), "<module at 0xabc>");
    }

    #[test]
    fn addr_long_type_name_is_fit_with_a_counted_marker() {
        // Only the (unbounded) type name is fit; the address stays whole.
        let pv = Preview::Scalar(ScalarPreview::Addr {
            type_name: "T".repeat(96),
            addr: 0xabc,
        });
        // chrome `< at 0xabc>` = 11; budget 30 leaves 19 for the name: 11 kept
        // + `...(+85)` (8) = 19, then wrapped by the chrome.
        let out = plain(&pv, 30);
        assert!(
            chars_count(&out) <= 30,
            "width {}: {out:?}",
            chars_count(&out)
        );
        assert_eq!(out, format!("<{}...(+85) at 0xabc>", "T".repeat(11)));
    }

    /// The plain (ANSI-stripped) item lines a multiline split produces.
    fn multiline_items(pv: &Preview, item_budget: usize) -> Vec<String> {
        multiline(pv, item_budget)
            .expect("expected multiline split")
            .items
            .iter()
            .map(|item| strip_ansi(item))
            .collect()
    }

    #[test]
    fn multiline_appends_marker_only_when_truncated() {
        // A planner-truncated container ends with a marker line (counted when
        // known, bare for Unknown); a complete one gets none.
        let cases = [
            (Omitted::Count(24), vec!["1", "2", "...(+24)"]),
            (Omitted::Unknown, vec!["1", "2", "..."]),
            (Omitted::None, vec!["1", "2"]),
        ];
        for (omitted, expected) in cases {
            let items = vec![
                Edge::Value(atom("1", AtomKind::Number)),
                Edge::Value(atom("2", AtomKind::Number)),
            ];
            let pv = composite(NodeKind::List, "", items, omitted);
            assert_eq!(multiline_items(&pv, 40), expected);
        }
    }

    #[test]
    fn multiline_skips_edges_that_cannot_fit_and_counts_them() {
        // A dict entry whose key alone exhausts the line budget renders empty in
        // render_edge. It must be skipped, not emitted as a blank comma-only line
        // that swallows the value, and it must be counted in the trailing marker.
        let items = vec![
            Edge::KeyValue {
                key: str_scalar("k", Omitted::None),
                value: atom("1", AtomKind::Number),
            },
            Edge::KeyValue {
                key: str_scalar(&"x".repeat(60), Omitted::None),
                value: atom("2", AtomKind::Number),
            },
        ];
        let pv = composite(NodeKind::Dict, "", items, Omitted::None);
        let lines = multiline_items(&pv, 40);

        // The fittable entry survives; the un-fittable one becomes a counted
        // marker instead of a blank line. No line is empty.
        assert_eq!(lines, vec!["\"k\": 1".to_string(), "...(+1)".to_string()]);
        assert!(
            lines.iter().all(|l| !l.is_empty()),
            "no blank comma-only line: {lines:?}"
        );
    }

    #[test]
    fn multiline_folds_skipped_edges_into_planner_omission() {
        // A dropped-for-budget edge adds to whatever the planner already omitted:
        // one un-fittable entry on top of Count(5) reads as (+6).
        let items = vec![
            Edge::KeyValue {
                key: str_scalar("k", Omitted::None),
                value: atom("1", AtomKind::Number),
            },
            Edge::KeyValue {
                key: str_scalar(&"x".repeat(60), Omitted::None),
                value: atom("2", AtomKind::Number),
            },
        ];
        let pv = composite(NodeKind::Dict, "", items, Omitted::Count(5));
        let lines = multiline_items(&pv, 40);
        assert_eq!(lines, vec!["\"k\": 1".to_string(), "...(+6)".to_string()]);
    }
}

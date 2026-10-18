//! Pure presentation of owned values. Every probe shares the caller's allowance.

use super::fit::{Body, ScalarText};
use super::marker::{chars_count, marker_overhead_for, marker_text};
use super::small_text::SmallText;
use super::style::Style;
use chronon_python_engine::preview::{
    CapturedPart, CapturedValue, ChildItem, MissingData, PathType, PythonString, SimpleValue,
    ValueEntry, ValueIndex, ValueKind, ValueStatus,
};

#[derive(Default)]
pub(crate) struct FormattedText {
    pub styled: String,
    pub width: usize,
    /// The display omitted captured data. Source omission stays in the data.
    pub clipped: bool,
    cost: usize,
}

impl FormattedText {
    pub(crate) fn append(&mut self, other: Self, formatter: &mut Formatter) -> Option<()> {
        let cost = self.cost.checked_add(other.cost)?;
        if !formatter.charge_work(other.cost) || !formatter.reserve_text(&mut self.styled, cost) {
            return None;
        }
        self.styled.push_str(&other.styled);
        self.cost = cost;
        self.width += other.width;
        self.clipped |= other.clipped;
        Some(())
    }
}

pub(crate) struct ValueLines {
    pub open: FormattedText,
    pub items: Vec<FormattedText>,
    pub close: FormattedText,
}

#[derive(Clone, Copy)]
pub(crate) struct FormatOptions {
    pub width: usize,
    pub color: bool,
}

/// One allowance for a dump, including failed probes and discarded fragments.
pub(crate) struct Formatter {
    color: bool,
    work: usize,
    bytes: usize,
    exhausted: bool,
}

impl Formatter {
    pub(crate) fn new(color: bool, work: usize, bytes: usize) -> Self {
        Self {
            color,
            work,
            bytes,
            exhausted: false,
        }
    }

    pub(crate) fn exhausted(&self) -> bool {
        self.exhausted
    }

    pub(crate) fn charge_work(&mut self, amount: usize) -> bool {
        if self.exhausted {
            return false;
        }
        match self.work.checked_sub(amount) {
            Some(left) => {
                self.work = left;
                true
            }
            None => {
                self.exhausted = true;
                false
            }
        }
    }

    pub(crate) fn charge_bytes(&mut self, amount: usize) -> bool {
        if self.exhausted {
            return false;
        }
        match self.bytes.checked_sub(amount) {
            Some(left) => {
                self.bytes = left;
                true
            }
            None => {
                self.exhausted = true;
                false
            }
        }
    }

    pub(crate) fn push<T>(&mut self, output: &mut Vec<T>, value: T) -> Option<()> {
        if self.exhausted {
            return None;
        }
        if output.len() == output.capacity() {
            let capacity = (output.len() + 1).max(output.capacity().saturating_mul(2));
            if !self.charge_bytes(capacity.checked_mul(std::mem::size_of::<T>())?) {
                return None;
            }
            output.reserve_exact(capacity - output.len());
        }
        output.push(value);
        Some(())
    }

    pub(super) fn reserve_text(&mut self, text: &mut String, required: usize) -> bool {
        if required <= text.capacity() {
            return true;
        }
        let capacity = required.max(text.capacity().saturating_mul(2));
        if !self.charge_bytes(capacity) {
            return false;
        }
        text.reserve_exact(capacity - text.len());
        true
    }

    pub(crate) fn token(&mut self, text: &str, style: Style) -> Option<FormattedText> {
        if text.is_empty() {
            return Some(FormattedText::default());
        }
        let mut owned = String::new();
        if !self.reserve_text(&mut owned, text.len().checked_add(16)?) {
            return None;
        }
        owned.push_str(text);
        self.token_owned(owned, style)
    }

    pub(super) fn token_owned(&mut self, mut text: String, style: Style) -> Option<FormattedText> {
        if text.is_empty() {
            return Some(FormattedText::default());
        }
        let cost = text.len().checked_add(16)?;
        if !self.charge_work(cost) || !self.reserve_text(&mut text, cost) {
            return None;
        }
        let width = chars_count(&text);
        if self.color {
            let prefix = SmallText::new(format_args!("\x1b[{}m", style.code()));
            text.insert_str(0, &prefix);
            text.push_str("\x1b[0m");
        }
        Some(FormattedText {
            styled: text,
            width,
            clipped: false,
            cost,
        })
    }

    pub(super) fn omission(
        &mut self,
        omitted: MissingData,
        width: usize,
        clipped: bool,
    ) -> FormattedText {
        let marker = marker_text(omitted, width).unwrap_or_default();
        let marker = &marker[..marker.len().min(width)]; // All marker syntax is ASCII.
        let mut result = self.token(marker, Style::Omission).unwrap_or_default();
        result.clipped = clipped || self.exhausted;
        result
    }

    /// A bounded probe returns reusable text only when all captured content fits.
    pub(crate) fn probe(&mut self, value: &CapturedValue, width: usize) -> Option<FormattedText> {
        self.format_entry(value, value.root(), width, true, 0)
    }

    pub(crate) fn value(&mut self, value: &CapturedValue, width: usize) -> FormattedText {
        if !matches!(value.entry(value.root()), Some(ValueEntry::Simple(_))) {
            if let Some(rendered) = self.probe(value, width) {
                return rendered;
            }
        }
        self.format_entry(value, value.root(), width, false, 0)
            .unwrap_or_else(|| self.omission(MissingData::Unknown, width, true))
    }

    pub(crate) fn name(
        &mut self,
        name: &CapturedPart<PythonString>,
        width: usize,
    ) -> FormattedText {
        self.scalar_text(
            ScalarText {
                body: Body::Points(name.value.codepoints()),
                open: "",
                close: "",
                omitted: name.omitted,
                style: Style::Name,
            },
            width,
            false,
        )
        .unwrap_or_else(|| self.omission(name.omitted.combine(name.value.len()), width, true))
    }

    fn format_entry(
        &mut self,
        value: &CapturedValue,
        id: ValueIndex,
        width: usize,
        exact: bool,
        depth: usize,
    ) -> Option<FormattedText> {
        if !self.charge_work(1) {
            return None;
        }
        // Captured values have depth <= 3. Also bound recursion for public manual arenas.
        if depth >= 64 {
            return if exact {
                None
            } else {
                Some(self.omission(MissingData::Unknown, width, true))
            };
        }
        match value.entry(id)? {
            ValueEntry::Simple(scalar) => self.scalar(scalar, width, exact),
            ValueEntry::Children {
                kind,
                type_name,
                items,
                omitted,
            } => {
                let (open, close) = self.brackets(
                    *kind,
                    type_name,
                    items.is_empty() && !omitted.is_some(),
                    width,
                    exact,
                )?;
                let singleton = *kind == ValueKind::Tuple && items.len() == 1 && !omitted.is_some();
                let fixed = open.width + close.width + usize::from(singleton);
                if fixed > width {
                    return None;
                }
                let mut result = open;
                let mut shown = 0usize;
                for edge in items {
                    let separator = usize::from(shown > 0) * 2;
                    let tail = omitted.combine(items.len() - shown - 1);
                    let reserve = if exact {
                        0
                    } else if tail.is_some() {
                        2 + marker_overhead_for(tail)
                    } else {
                        0
                    };
                    let room = width.saturating_sub(
                        result.width + close.width + separator + usize::from(singleton) + reserve,
                    );
                    let Some(piece) = self.edge(value, edge, room, exact, depth + 1) else {
                        if exact {
                            return None;
                        }
                        break;
                    };
                    if piece.width == 0 {
                        if exact {
                            return None;
                        }
                        break;
                    }
                    if shown > 0 {
                        result.append(self.token(", ", Style::Separator)?, self)?;
                    }
                    result.append(piece, self)?;
                    shown += 1;
                }
                let missing = omitted.combine(items.len() - shown);
                if missing.is_some() {
                    let separator = usize::from(shown > 0) * 2;
                    let room = width.saturating_sub(result.width + close.width + separator);
                    let marker = marker_text(missing, room).unwrap_or_default();
                    if room < marker.len() {
                        return None;
                    }
                    if shown > 0 {
                        result.append(self.token(", ", Style::Separator)?, self)?;
                    }
                    result.append(self.omission(missing, room, shown < items.len()), self)?;
                } else if singleton {
                    result.append(self.token(",", Style::Separator)?, self)?;
                }
                result.append(close, self)?;
                (result.width <= width).then_some(result)
            }
        }
    }

    fn edge(
        &mut self,
        value: &CapturedValue,
        edge: &ChildItem,
        width: usize,
        exact: bool,
        depth: usize,
    ) -> Option<FormattedText> {
        if !self.charge_work(1) {
            return None;
        }
        match edge {
            ChildItem::Value(child) => self.format_entry(value, *child, width, exact, depth),
            ChildItem::KeyValue { key, value: child } => {
                let mut result =
                    self.format_entry(value, *key, width.saturating_sub(3), true, depth)?;
                if result.width + 3 > width {
                    return None;
                }
                result.append(self.token(": ", Style::Separator)?, self)?;
                let room = width.saturating_sub(result.width);
                result.append(self.format_entry(value, *child, room, exact, depth)?, self)?;
                Some(result)
            }
            ChildItem::Attr {
                label,
                value: child,
            } => {
                if !self.charge_work(label.value.len()) {
                    return None;
                }
                let identifier =
                    !label.omitted.is_some() && ascii_identifier(label.value.codepoints());
                let (open, close) = if identifier { ("", "") } else { ("[\"", "\"]") };
                let mut result = self.scalar_text(
                    ScalarText {
                        body: Body::Points(label.value.codepoints()),
                        open,
                        close,
                        omitted: label.omitted,
                        style: Style::Key,
                    },
                    width.saturating_sub(4),
                    exact,
                )?;
                if result.width + 2 > width {
                    return None;
                }
                result.append(self.token("=", Style::Separator)?, self)?;
                let room = width.saturating_sub(result.width);
                result.append(self.format_entry(value, *child, room, exact, depth)?, self)?;
                Some(result)
            }
        }
    }

    fn atom(
        &mut self,
        text: &str,
        style: Style,
        width: usize,
        exact: bool,
    ) -> Option<FormattedText> {
        if text.len() <= width {
            self.token(text, style)
        } else if exact {
            None
        } else {
            Some(self.omission(MissingData::Unknown, width, true))
        }
    }

    fn scalar(&mut self, value: &SimpleValue, width: usize, exact: bool) -> Option<FormattedText> {
        match value {
            SimpleValue::None => self.atom("None", Style::Constant, width, exact),
            SimpleValue::Bool(value) => self.atom(
                if *value { "True" } else { "False" },
                Style::Constant,
                width,
                exact,
            ),
            SimpleValue::Int(value) => self.atom(
                &SmallText::new(format_args!("{value}")),
                Style::Number,
                width,
                exact,
            ),
            SimpleValue::Float(bits) => {
                let value = f64::from_bits(*bits);
                let text = if value.is_nan() {
                    SmallText::new(format_args!("nan"))
                } else {
                    SmallText::new(format_args!("{value:?}"))
                };
                self.atom(&text, Style::Number, width, exact)
            }
            SimpleValue::Str(value) => self.scalar_text(
                ScalarText {
                    body: Body::Points(value.value.codepoints()),
                    open: "\"",
                    close: "\"",
                    omitted: value.omitted,
                    style: Style::String,
                },
                width,
                exact,
            ),
            SimpleValue::Bytes(value) => self.scalar_text(
                ScalarText {
                    body: Body::Bytes(&value.value),
                    open: "b\"",
                    close: "\"",
                    omitted: value.omitted,
                    style: Style::Bytes,
                },
                width,
                exact,
            ),
            SimpleValue::Status(sentinel) => {
                let text = match sentinel {
                    ValueStatus::Recursion => "<recursion>",
                    _ => "<?>",
                };
                self.atom(text, Style::Omission, width, exact)
            }
            SimpleValue::Addr { type_name, addr } => {
                let mut result = self.token("<", Style::Delimiter)?;
                let suffix = SmallText::new(format_args!(" at 0x{addr:x}>"));
                if suffix.len() + 1 > width {
                    return None;
                }
                result.append(
                    self.type_name(type_name, width - suffix.len() - 1, exact)?,
                    self,
                )?;
                result.append(self.token(&suffix, Style::Delimiter)?, self)?;
                Some(result)
            }
            SimpleValue::Path {
                type_name,
                flavor,
                path,
            } => {
                let mut result = self.type_name(type_name, width.saturating_sub(5), exact)?;
                result.append(self.token("(", Style::Delimiter)?, self)?;
                if result.width + 3 > width {
                    return None;
                }
                let body = if *flavor == PathType::Windows {
                    Body::WindowsPath(path.value.codepoints())
                } else {
                    Body::Points(path.value.codepoints())
                };
                let room = width.saturating_sub(result.width + 1);
                result.append(
                    self.scalar_text(
                        ScalarText {
                            body,
                            open: "'",
                            close: "'",
                            omitted: path.omitted,
                            style: Style::String,
                        },
                        room,
                        exact,
                    )?,
                    self,
                )?;
                result.append(self.token(")", Style::Delimiter)?, self)?;
                Some(result)
            }
        }
    }

    fn type_name(
        &mut self,
        name: &CapturedPart<Vec<u8>>,
        width: usize,
        exact: bool,
    ) -> Option<FormattedText> {
        if name.value.is_empty() && !name.omitted.is_some() {
            return self.atom("object", Style::Type, width, exact);
        }
        self.scalar_text(
            ScalarText {
                body: Body::TypeName(&name.value),
                open: "",
                close: "",
                omitted: name.omitted,
                style: Style::Type,
            },
            width,
            exact,
        )
    }

    fn brackets(
        &mut self,
        kind: ValueKind,
        name: &CapturedPart<Vec<u8>>,
        empty: bool,
        width: usize,
        exact: bool,
    ) -> Option<(FormattedText, FormattedText)> {
        let frozen =
            kind == ValueKind::Set && name.value == b"frozenset" && !name.omitted.is_some();
        let (open, close) = match kind {
            ValueKind::List => ("[", "]"),
            ValueKind::Tuple => ("(", ")"),
            ValueKind::Dict => ("{", "}"),
            ValueKind::Set if empty => {
                if frozen {
                    ("frozenset(", ")")
                } else {
                    ("set(", ")")
                }
            }
            ValueKind::Set if frozen => ("frozenset({", "})"),
            ValueKind::Set => ("{", "}"),
            _ => ("<", ">"),
        };
        let mut prefix = if kind == ValueKind::Generic {
            self.type_name(name, width.saturating_sub(2), exact)?
        } else {
            FormattedText::default()
        };
        prefix.append(self.token(open, Style::Delimiter)?, self)?;
        Some((prefix, self.token(close, Style::Delimiter)?))
    }

    pub(crate) fn multiline(&mut self, value: &CapturedValue, width: usize) -> Option<ValueLines> {
        let ValueEntry::Children {
            kind,
            type_name,
            items,
            omitted,
        } = value.entry(value.root())?
        else {
            return None;
        };
        if items.len() <= 1 {
            return None;
        }
        let (open, close) = self.brackets(*kind, type_name, false, width, false)?;
        let mut output = Vec::new();
        let mut shown = 0;
        for edge in items {
            if !self.charge_work(1) {
                break;
            }
            let Some(piece) = self.edge(value, edge, width, false, 1) else {
                break;
            };
            if piece.width == 0 {
                break;
            }
            self.push(&mut output, piece)?;
            shown += 1;
        }
        if omitted.is_some() || shown < items.len() {
            let marker = self.omission(
                omitted.combine(items.len() - shown),
                width,
                shown < items.len(),
            );
            self.push(&mut output, marker)?;
        }
        Some(ValueLines {
            open,
            items: output,
            close,
        })
    }
}

fn ascii_identifier(points: &[u32]) -> bool {
    let is_start = |point: u32| {
        point == u32::from('_') || u8::try_from(point).is_ok_and(|byte| byte.is_ascii_alphabetic())
    };
    points.first().is_some_and(|point| is_start(*point))
        && points.iter().all(|point| {
            is_start(*point) || u8::try_from(*point).is_ok_and(|byte| byte.is_ascii_digit())
        })
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{composite, Child as ChildItem};
    use super::*;
    fn formatter() -> Formatter {
        Formatter::new(true, 100_000_000, 100_000_000)
    }
    fn render_preview(value: &CapturedValue, width: usize) -> FormattedText {
        formatter().value(value, width)
    }
    fn multiline(value: &CapturedValue, width: usize) -> Option<ValueLines> {
        formatter().multiline(value, width)
    }
    use chronon_test_support::strip_ansi;

    fn plain(preview: &CapturedValue, budget: usize) -> String {
        strip_ansi(&render_preview(preview, budget).styled)
    }

    fn int(value: i64) -> CapturedValue {
        CapturedValue::simple(SimpleValue::Int(value))
    }

    fn str_scalar(value: &str, omitted: MissingData) -> CapturedValue {
        CapturedValue::simple(SimpleValue::Str(CapturedPart::partial(
            value.into(),
            omitted,
        )))
    }

    #[test]
    fn allowance_exhaustion_cannot_resume_with_a_smaller_charge() {
        let mut formatter = Formatter::new(false, 10, 10);
        assert!(!formatter.charge_work(11));
        assert!(!formatter.charge_work(1));
        assert!(!formatter.charge_bytes(1));
        assert!(formatter.token("...", Style::Omission).is_none());
        assert!(formatter.push(&mut Vec::with_capacity(1), 1).is_none());
    }

    #[test]
    fn exhausted_container_never_loses_its_omission_marker() {
        let value = composite(
            ValueKind::List,
            "",
            vec![ChildItem::Value(int(1)), ChildItem::Value(int(2))],
            MissingData::Count(3),
        );
        for allowance in 0..2_000 {
            for color in [false, true] {
                let mut formatter = Formatter::new(color, allowance, allowance);
                let rendered = formatter.value(&value, 80);
                let text = strip_ansi(&rendered.styled);
                assert!(
                    text.is_empty() || text.contains("..."),
                    "allowance={allowance}, output={text:?}"
                );
            }
        }
    }

    #[test]
    fn scalar_string_is_quoted() {
        assert_eq!(
            plain(&str_scalar("hello", MissingData::None), 80),
            "\"hello\""
        );
    }

    #[test]
    fn string_marker_sits_after_closing_quote() {
        // The counted marker is a separate span *after* the closing quote.
        let pv = str_scalar("AAAA", MissingData::Count(59));
        assert_eq!(plain(&pv, 80), "\"AAAA\"...(+59)");

        let pv = str_scalar("é🦀\nrest", MissingData::Count(59));
        for (budget, expected) in [
            (11, "\"é\"...(+65)"),
            (13, "\"é🦀\"...(+64)"),
            (14, "\"é🦀\"...(+64)"),
            (15, "\"é🦀\\n\"...(+63)"),
        ] {
            assert_eq!(plain(&pv, budget), expected);
        }
        assert_eq!(
            plain(&str_scalar("\u{202e}rest", MissingData::Count(59)), 11),
            "\"\"...(+64)"
        );
    }

    #[test]
    fn bytes_render_as_b_literal() {
        let pv =
            CapturedValue::simple(SimpleValue::Bytes(CapturedPart::complete(vec![0xff, b'A'])));
        assert_eq!(plain(&pv, 80), "b\"\\xffA\"");

        let pv = CapturedValue::simple(SimpleValue::Bytes(CapturedPart::partial(
            vec![0xff, b'A', b'\n'],
            MissingData::Count(9),
        )));
        for (budget, expected) in [
            (14, "b\"\"...(+12)"),
            (16, "b\"\\xffA\"...(+10)"),
            (17, "b\"\\xffA\\n\"...(+9)"),
            (18, "b\"\\xffA\\n\"...(+9)"),
        ] {
            assert_eq!(plain(&pv, budget), expected);
        }
    }

    #[test]
    fn none_and_integers_render_as_python_literals() {
        assert_eq!(plain(&CapturedValue::simple(SimpleValue::None), 80), "None");
        assert_eq!(plain(&int(42), 80), "42");
    }

    #[test]
    fn empty_and_populated_list() {
        assert_eq!(
            plain(
                &composite(ValueKind::List, "", vec![], MissingData::None),
                80
            ),
            "[]"
        );
        let items = vec![ChildItem::Value(int(1)), ChildItem::Value(int(2))];
        assert_eq!(
            plain(
                &composite(ValueKind::List, "", items, MissingData::None),
                80
            ),
            "[1, 2]"
        );
    }

    #[test]
    fn singleton_tuple_has_trailing_comma() {
        let items = vec![ChildItem::Value(int(1))];
        assert_eq!(
            plain(
                &composite(ValueKind::Tuple, "", items, MissingData::None),
                80
            ),
            "(1,)"
        );
    }

    #[test]
    fn dict_uses_kv_separator() {
        let items = vec![ChildItem::KeyValue {
            key: str_scalar("k", MissingData::None),
            value: int(1),
        }];
        assert_eq!(
            plain(
                &composite(ValueKind::Dict, "", items, MissingData::None),
                80
            ),
            "{\"k\": 1}"
        );
    }

    #[test]
    fn frozenset_wraps_in_call() {
        let items = vec![ChildItem::Value(int(1))];
        assert_eq!(
            plain(
                &composite(ValueKind::Set, "frozenset", items, MissingData::None),
                80
            ),
            "frozenset({1})"
        );
    }

    #[test]
    fn capture_omitted_container_shows_counted_marker() {
        let items = vec![ChildItem::Value(int(1)), ChildItem::Value(int(2))];
        // 12 total, 2 captured, 10 omitted.
        let pv = composite(ValueKind::List, "", items, MissingData::Count(10));
        assert_eq!(plain(&pv, 80), "[1, 2, ...(+10)]");
    }

    #[test]
    fn object_attrs_render_as_type_angle_brackets() {
        let items = vec![
            ChildItem::Attr {
                label: CapturedPart::complete("x".into()),
                value: int(1),
            },
            ChildItem::Attr {
                label: CapturedPart::complete("y".into()),
                value: int(2),
            },
        ];
        let pv = composite(ValueKind::Generic, "Point", items, MissingData::None);
        assert_eq!(plain(&pv, 80), "Point<x=1, y=2>");
    }

    #[test]
    fn non_identifier_attr_label_is_bracket_wrapped() {
        let items = vec![ChildItem::Attr {
            label: CapturedPart::complete("not an id".into()),
            value: int(1),
        }];
        let pv = composite(ValueKind::Generic, "T", items, MissingData::None);
        assert_eq!(plain(&pv, 80), "T<[\"not an id\"]=1>");
    }

    #[test]
    fn depth_limited_nonempty_container_shows_marker_not_empty() {
        // Composite with no items but Unknown omission (depth cutoff) must render
        // a marker, never look like an empty `[]`.
        let pv = composite(ValueKind::Dict, "", vec![], MissingData::Unknown);
        let out = plain(&pv, 80);
        assert!(out.contains("..."), "expected marker, got {out}");
        assert_ne!(out, "{}");
    }

    /// Every container shape, empty and populated (incl. a long generic type
    /// name and a boundary singleton), must fit the budget in both the reported
    /// `width` and the actual rendered string, even at a zero budget.
    #[test]
    fn no_container_shape_ever_exceeds_its_budget() {
        let long = "T".repeat(96);
        let one = || vec![ChildItem::Value(int(1))];
        let kv = || {
            vec![ChildItem::KeyValue {
                key: str_scalar("k", MissingData::None),
                value: int(1),
            }]
        };
        let cases = vec![
            composite(ValueKind::Generic, &long, vec![], MissingData::None),
            composite(ValueKind::Generic, &long, one(), MissingData::None),
            composite(ValueKind::Tuple, "", one(), MissingData::None),
            composite(ValueKind::List, "", one(), MissingData::None),
            composite(
                ValueKind::List,
                "",
                (0..12).map(|i| ChildItem::Value(int(i))).collect(),
                MissingData::Count(0),
            ),
            composite(ValueKind::Set, "frozenset", one(), MissingData::None),
            composite(ValueKind::Set, "", one(), MissingData::None),
            composite(ValueKind::Dict, "", kv(), MissingData::None),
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
    fn a_shape_that_cannot_fit_has_a_closed_omission_span() {
        let pv = composite(ValueKind::Set, "frozenset", vec![], MissingData::None);
        let r = render_preview(&pv, 5);
        assert_eq!(strip_ansi(&r.styled), "...");
        assert!(r.styled.ends_with("\x1b[0m"));
        assert!(r.clipped);
    }

    #[test]
    fn long_generic_name_is_fit_with_a_counted_marker() {
        // An empty `T…T<>` can exceed the budget on its type name alone. The
        // name is unbounded engine data, so it is width-fit with a
        // *counted* marker inside the angle brackets, not flattened to a bare
        // `...` by the clamp, which would throw the drop count away.

        let pv = composite(
            ValueKind::Generic,
            &"T".repeat(96),
            vec![],
            MissingData::None,
        );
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
                &composite(ValueKind::Generic, "Point", vec![], MissingData::None),
                80
            ),
            "Point<>"
        );
    }

    #[test]
    fn singleton_tuple_reserves_its_comma_at_the_width_boundary() {
        let pv = composite(
            ValueKind::Tuple,
            "",
            vec![ChildItem::Value(str_scalar("abcd", MissingData::None))],
            MissingData::None,
        );
        assert_eq!(plain(&pv, 8), "(...,)");
        assert_eq!(plain(&pv, 9), "(\"abcd\",)");
    }

    #[test]
    fn path_renders_type_and_quoted_value() {
        let pv = CapturedValue::simple(SimpleValue::Path {
            type_name: CapturedPart::complete(b"PosixPath".to_vec()),
            flavor: PathType::Posix,
            path: CapturedPart::complete("/tmp/x".into()),
        });
        assert_eq!(plain(&pv, 80), "PosixPath('/tmp/x')");
    }

    #[test]
    fn addr_scalar_formats_hex() {
        let pv = CapturedValue::simple(SimpleValue::Addr {
            type_name: CapturedPart::complete(b"module".to_vec()),
            addr: 0xabc,
        });
        assert_eq!(plain(&pv, 80), "<module at 0xabc>");
    }

    #[test]
    fn addr_long_type_name_is_fit_with_a_counted_marker() {
        // Only the (unbounded) type name is fit; the address stays whole.
        let pv = CapturedValue::simple(SimpleValue::Addr {
            type_name: CapturedPart::complete(vec![b'T'; 96]),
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
    fn multiline_items(pv: &CapturedValue, item_budget: usize) -> Vec<String> {
        multiline(pv, item_budget)
            .expect("expected multiline split")
            .items
            .iter()
            .map(|item| strip_ansi(&item.styled))
            .collect()
    }

    #[test]
    fn multiline_appends_marker_only_when_truncated() {
        // A capture-truncated container ends with a marker line (counted when
        // known, bare for Unknown); a complete one gets none.
        let cases = [
            (MissingData::Count(24), vec!["1", "2", "...(+24)"]),
            (MissingData::Unknown, vec!["1", "2", "..."]),
            (MissingData::None, vec!["1", "2"]),
        ];
        for (omitted, expected) in cases {
            let items = vec![ChildItem::Value(int(1)), ChildItem::Value(int(2))];
            let pv = composite(ValueKind::List, "", items, omitted);
            assert_eq!(multiline_items(&pv, 40), expected);
        }
    }

    #[test]
    fn multiline_counts_unfitted_entries_with_capture_omissions() {
        // A key that cannot fit drops the whole pair. Add it to capture omissions.
        for (omitted, marker) in [
            (MissingData::None, "...(+1)"),
            (MissingData::Count(5), "...(+6)"),
        ] {
            let items = vec![
                ChildItem::KeyValue {
                    key: str_scalar("k", MissingData::None),
                    value: int(1),
                },
                ChildItem::KeyValue {
                    key: str_scalar(&"x".repeat(60), MissingData::None),
                    value: int(2),
                },
            ];
            let pv = composite(ValueKind::Dict, "", items, omitted);
            let lines = multiline_items(&pv, 40);
            assert_eq!(lines, ["\"k\": 1", marker]);
            assert!(
                lines.iter().all(|line| !line.is_empty()),
                "no blank comma-only line: {lines:?}"
            );
        }
    }

    #[test]
    fn color_preserves_content_and_status_under_every_small_limit() {
        let points = PythonString::from_codepoints(vec![
            0x1f980, 0x4e2d, 0x301, 0xd800, 0x1b, 0x200d, 0x10ffff,
        ])
        .unwrap();
        let cases = [
            CapturedValue::simple(SimpleValue::Str(CapturedPart::partial(
                points,
                MissingData::Count(2),
            ))),
            CapturedValue::simple(SimpleValue::Bytes(CapturedPart::complete(
                (0..=255).collect(),
            ))),
            composite(
                ValueKind::Tuple,
                "",
                vec![ChildItem::Value(int(1234))],
                MissingData::None,
            ),
            composite(
                ValueKind::Generic,
                "危険\u{1b}Type",
                vec![ChildItem::Attr {
                    label: CapturedPart::complete("strange\nname".into()),
                    value: str_scalar("🦀中café", MissingData::None),
                }],
                MissingData::Unverified(chronon_python_engine::preview::StopReason::ReadError),
            ),
        ];
        for value in cases {
            for width in 0..=240 {
                for allowance in [0, 1, 16, 64, 256, 1024, 16_384] {
                    let mut plain = Formatter::new(false, allowance, allowance);
                    let mut colored = Formatter::new(true, allowance, allowance);
                    let a = plain.value(&value, width);
                    let b = colored.value(&value, width);
                    assert_eq!(
                        a.styled,
                        strip_ansi(&b.styled),
                        "width={width}, allowance={allowance}"
                    );
                    assert_eq!(
                        (a.width, a.clipped, plain.exhausted()),
                        (b.width, b.clipped, colored.exhausted())
                    );
                    assert!(!a.styled.contains('\x1b'));
                    assert_eq!(a.width, chars_count(&a.styled));
                    assert!(a.width <= width);
                }
            }
        }
    }

    #[test]
    fn fitting_a_long_string_reads_only_a_bounded_prefix() {
        let value = str_scalar(&"x".repeat(1 << 20), MissingData::None);
        let mut formatter = Formatter::new(false, 20_000, 20_000);
        let output = formatter.value(&value, 80);
        assert!(output.styled.contains("...(+"));
        assert!(output.clipped);
        assert!(!formatter.exhausted());
        assert!(output.width <= 80);
    }

    #[test]
    fn repeated_manual_references_cannot_exhaust_unbounded_work() {
        let mut nodes = Vec::new();
        for index in 0..40 {
            nodes.push(ValueEntry::Children {
                kind: ValueKind::List,
                type_name: CapturedPart::complete(Vec::new()),
                items: vec![
                    chronon_python_engine::preview::ChildItem::Value(ValueIndex::new(
                        index + 1
                    ));
                    2
                ],
                omitted: MissingData::None,
            });
        }
        nodes.push(ValueEntry::Simple(SimpleValue::None));
        let value = CapturedValue::new(ValueIndex::new(0), nodes).unwrap();
        let mut formatter = Formatter::new(false, 10_000, 10_000);
        let output = formatter.value(&value, usize::MAX);
        assert!(formatter.exhausted());
        assert!(output.clipped);
    }

    #[test]
    fn python_surrogates_and_invalid_type_bytes_remain_distinct() {
        let value = CapturedValue::simple(SimpleValue::Str(CapturedPart::complete(
            PythonString::from_codepoints(vec![0xd800, 0xfffd]).unwrap(),
        )));
        assert_eq!(plain(&value, 80), "\"\\ud800�\"");
        let value = CapturedValue::simple(SimpleValue::Addr {
            type_name: CapturedPart::complete(vec![b'A', 0xff, 0x1b, b'B']),
            addr: 0x123,
        });
        assert_eq!(plain(&value, 80), "<A\\xff\\x1bB at 0x123>");
    }

    #[test]
    fn floats_keep_the_existing_text_contract_after_moving_to_the_cli() {
        for (value, expected) in [
            (1.0, "1.0"),
            (-0.0, "-0.0"),
            (f64::INFINITY, "inf"),
            (f64::NEG_INFINITY, "-inf"),
            (f64::NAN, "nan"),
            (5e-324, "5e-324"),
        ] {
            assert_eq!(
                plain(
                    &CapturedValue::simple(SimpleValue::Float(value.to_bits())),
                    80
                ),
                expected
            );
        }
    }

    #[test]
    fn empty_address_type_name_respects_every_narrow_width() {
        let value = CapturedValue::simple(SimpleValue::Addr {
            type_name: CapturedPart::complete(Vec::new()),
            addr: 1,
        });
        for color in [false, true] {
            for width in 0..=20 {
                let mut formatter = Formatter::new(color, 100_000, 100_000);
                let probe = formatter.probe(&value, width);
                assert_eq!(probe.is_some(), width >= 15, "width={width}");
                let output = formatter.value(&value, width);
                assert!(
                    output.width <= width,
                    "width={width}, text={:?}",
                    output.styled
                );
                assert_eq!(output.width, chars_count(&strip_ansi(&output.styled)));
                assert_eq!(output.clipped, width < 15);
            }
        }
    }

    #[test]
    fn multiline_source_omission_does_not_claim_display_clipping() {
        for omitted in [
            MissingData::Count(2),
            MissingData::Unknown,
            MissingData::Unverified(chronon_python_engine::preview::StopReason::ReadError),
        ] {
            let value = composite(
                ValueKind::List,
                "",
                vec![ChildItem::Value(int(1)), ChildItem::Value(int(2))],
                omitted,
            );
            let output = formatter().multiline(&value, 80).unwrap();
            assert_eq!(output.items.len(), 3);
            assert!(output.items.iter().all(|item| !item.clipped));
        }
        let value = composite(
            ValueKind::Dict,
            "",
            vec![
                ChildItem::KeyValue {
                    key: str_scalar("key", MissingData::None),
                    value: int(1),
                },
                ChildItem::KeyValue {
                    key: str_scalar(&"x".repeat(100), MissingData::None),
                    value: int(2),
                },
            ],
            MissingData::Count(2),
        );
        let output = formatter().multiline(&value, 20).unwrap();
        assert_eq!(output.items.len(), 2);
        assert!(output.items.last().unwrap().clipped);
    }
}

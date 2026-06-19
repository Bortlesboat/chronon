//! Width, indentation, and ellipsis helpers shared across the formatter.

use std::borrow::Cow;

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
pub(super) const ELLIPSIS: &str = "...";
pub(super) const MARKER_START: &str = "...(+";
pub(super) const MARKER_END: &str = ")";

const DEFAULT_OUTPUT_WIDTH: usize = 120;
const MIN_OUTPUT_WIDTH: usize = 80;
const MAX_OUTPUT_WIDTH: usize = 240;

pub(super) fn continuation_connector(_is_last_frame: bool) -> &'static str {
    ""
}

pub(super) fn output_width() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .map(|value| value.clamp(MIN_OUTPUT_WIDTH, MAX_OUTPUT_WIDTH))
        .unwrap_or(DEFAULT_OUTPUT_WIDTH)
}

pub(super) fn chars_count(value: &str) -> usize {
    if value.is_ascii() {
        value.len()
    } else {
        value.chars().count()
    }
}

fn format_count(n: usize) -> String {
    if n < 1000 {
        n.to_string()
    } else if n < 1_000_000 {
        format!("{}.{}k", n / 1000, (n % 1000) / 100)
    } else {
        format!("{}.{}M", n / 1_000_000, (n % 1_000_000) / 100_000)
    }
}

// format_count's length is non-monotonic at the k -> M boundary
// ("999.9k" = 6 chars, "1.0M" = 4). The widest output for any value in
// [0, chars] sits either at chars itself or at 999_999 = "999.9k" (6).
// Beyond 10^9 the M form keeps growing ("1000.0M" = 7), so it always
// exceeds the equivalent G-boundary value -- no further pivot needed.
fn max_format_len_up_to(chars: usize) -> usize {
    let mut max = chars_count(&format_count(chars));
    if 999_999 < chars {
        max = max.max(chars_count(&format_count(999_999)));
    }
    max
}

// Carries the kept body and the truncation marker (if any) separately so
// callers can apply distinct styling to each without scanning the rendered
// string for in-band markers.
#[derive(Debug)]
pub(super) struct TruncatedValue<'a> {
    pub kept: Cow<'a, str>,
    pub marker: Option<String>,
}

pub(super) fn truncate_chars(value: &str, max_chars: usize) -> TruncatedValue<'_> {
    let chars = chars_count(value);
    if chars <= max_chars {
        return TruncatedValue {
            kept: Cow::Borrowed(value),
            marker: None,
        };
    }
    if max_chars <= ELLIPSIS.len() {
        return TruncatedValue {
            kept: Cow::Borrowed(""),
            marker: Some(ELLIPSIS[..max_chars].to_string()),
        };
    }

    // The marker `...(+N)` shows the count of dropped chars, abbreviated for
    // large N via format_count (e.g. 1234 -> "1.2k", 1_234_567 -> "1.2M").
    // Its width is 6 + len(format_count(N)), but N = chars - take, so the
    // take size depends on a value derived from take itself.
    //
    //   chars = 52, max_chars = 20:
    //     "abcdefghijkl...(+40)"
    //      |  take=12 ||   8  |   total = 20
    //
    // Size against max_format_len_up_to(chars), an upper bound on the
    // marker width for any N <= chars.
    let max_format_len = max_format_len_up_to(chars);
    let marker_overhead = MARKER_START.len() + MARKER_END.len() + max_format_len;
    if max_chars < marker_overhead {
        return TruncatedValue {
            kept: Cow::Borrowed(""),
            marker: Some(ELLIPSIS.to_string()),
        };
    }
    let take = max_chars - marker_overhead;
    let dropped_chars = chars - take;
    let kept: String = value.chars().take(take).collect();
    let mut marker = String::new();
    marker.push_str(MARKER_START);
    marker.push_str(&format_count(dropped_chars));
    marker.push_str(MARKER_END);
    TruncatedValue {
        kept: Cow::Owned(kept),
        marker: Some(marker),
    }
}

pub(super) fn value_width_budget(
    width: usize,
    connector: &str,
    indent: &str,
    name: &str,
    suffix_len: usize,
) -> usize {
    let used = chars_count(FRAME_INDENT)
        + chars_count(connector)
        + chars_count(indent)
        + chars_count(name)
        + suffix_len;
    width.saturating_sub(used).max(MIN_VALUE_WIDTH)
}

pub(super) fn continuation_width_budget(width: usize, connector: &str, indent: &str) -> usize {
    let used = chars_count(FRAME_INDENT) + chars_count(connector) + chars_count(indent);
    width.saturating_sub(used).max(MIN_VALUE_WIDTH)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn total_chars(value: &TruncatedValue<'_>) -> usize {
        chars_count(&value.kept) + value.marker.as_deref().map_or(0, chars_count)
    }

    fn parse_dropped_count(value: &TruncatedValue<'_>) -> usize {
        let marker = value
            .marker
            .as_deref()
            .unwrap_or_else(|| panic!("expected truncation marker in {value:?}"));
        let count_str = marker
            .strip_prefix(MARKER_START)
            .and_then(|s| s.strip_suffix(MARKER_END))
            .unwrap_or_else(|| panic!("unexpected marker shape: {marker:?}"));
        count_str.parse().expect("count should be numeric")
    }

    #[test]
    fn truncate_chars_returns_no_marker_when_value_fits() {
        let out = truncate_chars("hello", 10);
        assert_eq!(out.kept.as_ref(), "hello");
        assert!(out.marker.is_none(), "expected no marker for fitting value");
    }

    #[test]
    fn truncate_chars_returns_only_marker_when_budget_below_overhead() {
        // chars=100 -> format_count is "100" (3 chars) so marker_overhead is
        // 5 + 1 + 3 = 9. Any max_chars in (ELLIPSIS.len(), marker_overhead)
        // -- e.g. 7 -- falls past the first guard (max_chars > 3) but fails
        // the second (max_chars < marker_overhead), so we emit just `...`.
        let value = "x".repeat(100);
        let out = truncate_chars(&value, 7);
        assert_eq!(out.kept.as_ref(), "");
        assert_eq!(out.marker.as_deref(), Some("..."));
    }

    #[test]
    fn truncate_chars_reports_dropped_character_count() {
        let value: String = ('a'..='z').chain('a'..='z').collect();
        let original_chars = chars_count(&value);
        let max_chars = 20;

        let out = truncate_chars(&value, max_chars);

        assert!(total_chars(&out) <= max_chars, "{out:?} exceeds budget");
        let reported = parse_dropped_count(&out);
        assert_eq!(
            chars_count(&out.kept) + reported,
            original_chars,
            "kept chars + reported dropped count must equal original length"
        );
    }

    #[test]
    fn truncate_chars_never_slices_inside_a_codepoint() {
        // 5 crab emojis (4 bytes each) + 10 ASCII = 15 chars, 30 bytes.
        // With max_chars=12 the math gives take=4, dropped=11. The kept
        // body must contain exactly 4 codepoints -- which it will, because
        // the implementation uses `value.chars().take(take).collect()`, not
        // byte slicing.
        let value = format!("{}{}", "🦀".repeat(5), "abcdefghij");
        let out = truncate_chars(&value, 12);
        assert_eq!(out.kept.chars().count(), 4);
        assert!(out.kept.chars().all(|c| c == '🦀'));
        assert_eq!(out.marker.as_deref(), Some("...(+11)"));
    }

    #[test]
    fn truncate_chars_fills_budget_at_marker_boundary() {
        // chars=100 -> format_count is "100" (3 chars) -> marker_overhead =
        // len("...(+") + len(")") + 3 = 5 + 1 + 3 = 9. max_chars == overhead
        // drives take to 0; the marker fills the entire budget.
        let value = "x".repeat(100);
        let max_chars = 9;

        let out = truncate_chars(&value, max_chars);

        assert_eq!(out.kept.as_ref(), "");
        assert_eq!(out.marker.as_deref(), Some("...(+100)"));
        assert!(total_chars(&out) <= max_chars);
    }

    #[test]
    fn truncate_chars_abbreviates_large_dropped_counts() {
        // k-band: chars=10_000, max_chars=20. format("10.0k") = 5 chars,
        // initial overhead = 11, take=9, dropped=9991 ("9.9k", 4).
        let value = "x".repeat(10_000);
        let out = truncate_chars(&value, 20);
        assert!(total_chars(&out) <= 20);
        assert_eq!(out.marker.as_deref(), Some("...(+9.9k)"));

        // M-band: chars=1_234_567, max_chars=20.
        let value = "y".repeat(1_234_567);
        let out = truncate_chars(&value, 20);
        assert!(total_chars(&out) <= 20);
        assert_eq!(out.marker.as_deref(), Some("...(+1.2M)"));
    }

    #[test]
    fn truncate_chars_sizes_for_k_pivot_when_chars_is_in_m_band() {
        // chars=1_000_000 has format_count "1.0M" (4 chars), but the dropped
        // count falls in the high-k range with "999.9k" (6 chars). The
        // 999_999 pivot in max_format_len_up_to is what prevents an overflow:
        // sizing against format(chars) alone would yield take=10 and a
        // 22-col output.
        let value = "x".repeat(1_000_000);
        let out = truncate_chars(&value, 20);
        assert!(total_chars(&out) <= 20);
        assert_eq!(out.marker.as_deref(), Some("...(+999.9k)"));
    }

    #[test]
    fn format_count_examples() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1000), "1.0k");
        assert_eq!(format_count(1234), "1.2k");
        assert_eq!(format_count(12_345), "12.3k");
        assert_eq!(format_count(999_999), "999.9k");
        assert_eq!(format_count(1_000_000), "1.0M");
        assert_eq!(format_count(1_234_567), "1.2M");
    }
}

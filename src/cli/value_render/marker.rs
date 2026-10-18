//! CLI truncation-marker grammar, terminal-width helpers, and marker emission.
//!
//! When a value is clipped for display the CLI leaves a marker telling the
//! reader how much was dropped: `...(+N)` where `N` is the dropped-unit count
//! (characters, codepoints, bytes, or container elements depending on the
//! caller), abbreviated as `1.2k` / `3.4M` for large values. A bare `...` is
//! used when no count is available or the budget is too small for a counted
//! marker.
//!
//! This is a pure display concern: the engine reports *how much* a value dropped
//! as an [`MissingData`], and this module turns that structured count into the
//! rendered token. It emits markers but never parses them back. The omission
//! count travels as data ([`MissingData`]), not as text to be re-lexed.

use super::small_text::SmallText;
use chronon_python_engine::preview::MissingData;

const DEFAULT_OUTPUT_WIDTH: usize = 120;
const MIN_OUTPUT_WIDTH: usize = 80;
const MAX_OUTPUT_WIDTH: usize = 240;

pub(super) const ELLIPSIS: &str = "...";
const MARKER_START: &str = "...(+";
const MARKER_END: &str = ")";

/// Terminal width from `$COLUMNS`, clamped to `[MIN, MAX]`; default otherwise.
pub(crate) fn output_width() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .map(|value| value.clamp(MIN_OUTPUT_WIDTH, MAX_OUTPUT_WIDTH))
        .unwrap_or(DEFAULT_OUTPUT_WIDTH)
}

/// Count characters, fast-pathing ASCII (byte length == char count).
#[must_use]
pub(crate) fn chars_count(value: &str) -> usize {
    if value.is_ascii() {
        value.len()
    } else {
        unicode_width::UnicodeWidthStr::width(value)
    }
}

/// Abbreviate a dropped-unit count: `<1000` verbatim, then `X.Yk` / `X.YM`.
#[must_use]
fn format_count(n: usize) -> SmallText {
    if n < 1000 {
        SmallText::new(format_args!("{n}"))
    } else if n < 1_000_000 {
        SmallText::new(format_args!("{}.{}k", n / 1000, (n % 1000) / 100))
    } else {
        SmallText::new(format_args!(
            "{}.{}M",
            n / 1_000_000,
            (n % 1_000_000) / 100_000
        ))
    }
}

// format_count's length is non-monotonic at the k -> M boundary
// ("999.9k" = 6 chars, "1.0M" = 4), so the widest output in [0, chars] sits at
// either chars itself or at 999_999 = "999.9k". Beyond 10^9 the M form only
// grows, so no further pivot is needed.

#[must_use]
fn max_format_len_up_to(chars: usize) -> usize {
    let mut max = chars_count(&format_count(chars));
    if 999_999 < chars {
        max = max.max(chars_count(&format_count(999_999)));
    }
    max
}

/// Width of a counted marker whose dropped count is bounded by `dropped_upper`.
/// Uses the upper bound so a caller can reserve room before it knows the exact
/// count (which depends on how much it keeps, which depends on this width).
#[must_use]
fn marker_overhead(dropped_upper: usize) -> usize {
    MARKER_START.len() + MARKER_END.len() + max_format_len_up_to(dropped_upper)
}

/// Build a counted marker, e.g. `...(+40)` / `...(+1.2k)`.
#[must_use]
fn count_marker(dropped: usize) -> SmallText {
    SmallText::new(format_args!(
        "{MARKER_START}{}{MARKER_END}",
        format_count(dropped)
    ))
}

/// The marker text for `omitted`, given `budget` chars of room for it.
///
/// Prefers a counted `...(+N)` when the count is known *and* the counted form
/// fits `budget`; otherwise falls back to a bare `...`. Returns `None` when
/// nothing was omitted.
#[must_use]
pub(super) fn marker_text(omitted: MissingData, budget: usize) -> Option<SmallText> {
    match omitted {
        MissingData::None | MissingData::Count(0) => None,
        MissingData::Unknown | MissingData::Unverified(_) => {
            Some(SmallText::new(format_args!("{ELLIPSIS}")))
        }
        MissingData::Count(n) => {
            let counted = count_marker(n);
            if chars_count(&counted) <= budget {
                Some(counted)
            } else {
                Some(SmallText::new(format_args!("{ELLIPSIS}")))
            }
        }
    }
}

/// Upper bound on a counted marker's width for `omitted`, used to reserve room
/// before the exact kept/dropped split is known. A bare/unknown marker is just
/// the ellipsis.
#[must_use]
pub(super) fn marker_overhead_for(omitted: MissingData) -> usize {
    match omitted {
        MissingData::None | MissingData::Count(0) => 0,
        MissingData::Unknown | MissingData::Unverified(_) => ELLIPSIS.len(),
        MissingData::Count(n) => marker_overhead(n),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_count_examples() {
        assert_eq!(&*format_count(0), "0");
        assert_eq!(&*format_count(999), "999");
        assert_eq!(&*format_count(1000), "1.0k");
        assert_eq!(&*format_count(1234), "1.2k");
        assert_eq!(&*format_count(12_345), "12.3k");
        assert_eq!(&*format_count(999_999), "999.9k");
        assert_eq!(&*format_count(1_000_000), "1.0M");
        assert_eq!(&*format_count(1_234_567), "1.2M");
    }

    #[test]
    fn count_marker_shape() {
        assert_eq!(&*count_marker(40), "...(+40)");
        assert_eq!(&*count_marker(9991), "...(+9.9k)");
    }

    #[test]
    fn marker_overhead_covers_the_high_k_pivot_in_the_m_band() {
        // In the M band the widest count is the 6-char "999.9k", not "1.0M" (4);
        // the `999_999` pivot must report that wider width. See max_format_len_up_to.
        assert_eq!(max_format_len_up_to(1_000_000), chars_count("999.9k"));
    }

    #[test]
    fn none_and_zero_emit_no_marker() {
        assert_eq!(marker_text(MissingData::None, 100), None);
        assert_eq!(marker_text(MissingData::Count(0), 100), None);
    }

    #[test]
    fn unknown_is_bare_ellipsis() {
        assert_eq!(
            marker_text(MissingData::Unknown, 100).as_deref(),
            Some("...")
        );
    }

    #[test]
    fn counted_when_it_fits_bare_when_it_doesnt() {
        assert_eq!(
            marker_text(MissingData::Count(5), 100).as_deref(),
            Some("...(+5)")
        );
        // Budget too small for the counted form -> bare ellipsis.
        assert_eq!(
            marker_text(MissingData::Count(5), 4).as_deref(),
            Some("...")
        );
    }
}

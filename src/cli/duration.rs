//! Human-friendly duration parsing for CLI arguments.
//!
//! Accepts a plain decimal number with an optional unit suffix:
//! `ns`, `us`, `ms`, `s`, `m`, `h`. A bare number with no suffix is
//! interpreted in the caller-supplied [`DurationUnit`], which keeps the
//! existing meaning of integer flag values while letting users write things
//! like `--duration 1.5m` or `--poll-interval 250ms`.

use std::time::Duration;

#[derive(Debug, PartialEq, thiserror::Error)]
/// Invalid, out-of-range, or unsupported duration input.
pub(super) enum DurationParseError {
    #[error("invalid duration: '{input}'")]
    Invalid { input: String },
    #[error("duration too large: '{input}'")]
    TooLarge { input: String },
    #[error("duration '{input}' is below 1ns precision")]
    BelowNanosecond { input: String },
    #[error("duration must be greater than zero")]
    Zero,
}

/// Unit applied to a bare numeric value with no suffix.
enum DurationUnit {
    Millis,
    Seconds,
}

const NANOS_PER_MICRO: u64 = 1_000;
const NANOS_PER_MILLI: u64 = 1_000_000;
pub(super) const NANOS_PER_SECOND: u64 = 1_000_000_000;
const NANOS_PER_MINUTE: u64 = 60 * NANOS_PER_SECOND;
const NANOS_PER_HOUR: u64 = 60 * NANOS_PER_MINUTE;

/// Parse a duration with a default unit applied to bare numbers.
///
/// # Errors
///
/// Returns a human-readable message if the input is empty, has an unknown
/// suffix, isn't a plain decimal, overflows a `Duration`, or is positive but
/// rounds to less than 1ns.
fn parse_duration(input: &str, default_unit: DurationUnit) -> Result<Duration, DurationParseError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(invalid(input));
    }

    let default_nanos = match default_unit {
        DurationUnit::Millis => NANOS_PER_MILLI,
        DurationUnit::Seconds => NANOS_PER_SECOND,
    };
    // Longest suffix first, `ms` must beat `s`.
    const SUFFIXES: &[(&[u8], u64)] = &[
        (b"ns", 1),
        (b"us", NANOS_PER_MICRO),
        (b"ms", NANOS_PER_MILLI),
        (b"s", NANOS_PER_SECOND),
        (b"m", NANOS_PER_MINUTE),
        (b"h", NANOS_PER_HOUR),
    ];
    let (num_part, nanos_per) = split_suffix(trimmed, SUFFIXES).unwrap_or((trimmed, default_nanos));

    let nanos = parse_scaled_decimal(num_part, nanos_per).map_err(|error| match error {
        ScaledDecimalError::Invalid => invalid(input),
        ScaledDecimalError::Overflow => DurationParseError::TooLarge {
            input: input.to_string(),
        },
    })?;
    // A positive value that truncates to zero would otherwise be silently
    // accepted as `Duration::ZERO`. Zero means "unlimited" for `--duration`
    // and trips the `parse_positive_millis_default` minimum check with a
    // misleading message. Surface it as a precision error instead.

    if num_part.bytes().any(|digit| matches!(digit, b'1'..=b'9')) && nanos == 0 {
        return Err(DurationParseError::BelowNanosecond {
            input: input.to_string(),
        });
    }
    Ok(Duration::from_nanos(nanos))
}

fn invalid(input: &str) -> DurationParseError {
    DurationParseError::Invalid {
        input: input.to_string(),
    }
}

/// Strip a case-insensitive suffix from `input` against a precedence-ordered
/// table (longest match first). Returns `(prefix, value)` for the first match.
pub(super) fn split_suffix<'a, V: Copy>(
    input: &'a str,
    table: &[(&[u8], V)],
) -> Option<(&'a str, V)> {
    let bytes = input.as_bytes();
    table.iter().find_map(|&(suffix, value)| {
        let len = bytes.len();
        (len >= suffix.len() && bytes[len - suffix.len()..].eq_ignore_ascii_case(suffix))
            .then(|| (&input[..len - suffix.len()], value))
    })
}

/// Failure while converting a decimal value into scaled integer units.
pub(super) enum ScaledDecimalError {
    Invalid,
    Overflow,
}

pub(super) fn parse_scaled_decimal(num_part: &str, scale: u64) -> Result<u64, ScaledDecimalError> {
    let mut parts = num_part.split('.');
    let whole = parts.next().ok_or(ScaledDecimalError::Invalid)?;
    let fraction = parts.next();
    if parts.next().is_some()
        || (whole.is_empty() && fraction.is_none_or(str::is_empty))
        || !whole.bytes().all(|digit| digit.is_ascii_digit())
        || fraction.is_some_and(|digits| !digits.bytes().all(|digit| digit.is_ascii_digit()))
    {
        return Err(ScaledDecimalError::Invalid);
    }

    let whole = whole.bytes().try_fold(0u64, |value, digit| {
        value
            .checked_mul(10)
            .and_then(|value| value.checked_add(u64::from(digit - b'0')))
            .ok_or(ScaledDecimalError::Overflow)
    })?;
    let whole_scaled = whole
        .checked_mul(scale)
        .ok_or(ScaledDecimalError::Overflow)?;

    // Fold from the least significant digit. This computes the truncated
    // fraction in integer arithmetic and avoids floating-point rounding.
    let fractional_scaled = fraction
        .unwrap_or_default()
        .bytes()
        .rev()
        .fold(0u128, |carry, digit| {
            (u128::from(digit - b'0') * u128::from(scale) + carry) / 10
        });
    let fractional_scaled =
        u64::try_from(fractional_scaled).map_err(|_| ScaledDecimalError::Overflow)?;
    whole_scaled
        .checked_add(fractional_scaled)
        .ok_or(ScaledDecimalError::Overflow)
}

/// Format a `Duration` for round-trip parsing by a child `chronon` process.
///
/// Nanosecond precision keeps values like `--poll-interval 250us` exact
/// across subprocess re-invocation.
pub(crate) fn format_for_round_trip(duration: Duration) -> String {
    format!("{}ns", duration.as_nanos())
}

/// Bare numbers count as seconds.
pub(super) fn parse_seconds_default(s: &str) -> Result<Duration, DurationParseError> {
    parse_duration(s, DurationUnit::Seconds)
}

/// Bare numbers count as milliseconds.
fn parse_millis_default(s: &str) -> Result<Duration, DurationParseError> {
    parse_duration(s, DurationUnit::Millis)
}

/// Bare numbers count as milliseconds; zero is rejected.
pub(super) fn parse_positive_millis_default(s: &str) -> Result<Duration, DurationParseError> {
    let parsed = parse_millis_default(s)?;
    if parsed.is_zero() {
        return Err(DurationParseError::Zero);
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_number_uses_default_unit() {
        assert_eq!(parse_seconds_default("30"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_millis_default("500"), Ok(Duration::from_millis(500)));
        assert_eq!(parse_seconds_default("0"), Ok(Duration::ZERO));
    }

    #[test]
    fn suffixes_override_default() {
        assert_eq!(
            parse_seconds_default("500ms"),
            Ok(Duration::from_millis(500))
        );
        assert_eq!(parse_millis_default("1s"), Ok(Duration::from_secs(1)));
        assert_eq!(parse_seconds_default("2m"), Ok(Duration::from_secs(120)));
        assert_eq!(parse_seconds_default("1h"), Ok(Duration::from_secs(3_600)));
        assert_eq!(
            parse_seconds_default("250us"),
            Ok(Duration::from_micros(250))
        );
        assert_eq!(
            parse_seconds_default("750ns"),
            Ok(Duration::from_nanos(750))
        );
    }

    #[test]
    fn fractional_values_with_suffix() {
        assert_eq!(
            parse_seconds_default("1.5s"),
            Ok(Duration::from_millis(1_500))
        );
        assert_eq!(parse_seconds_default("0.5m"), Ok(Duration::from_secs(30)));
        assert_eq!(
            parse_seconds_default("1.5h"),
            Ok(Duration::from_secs(5_400))
        );
        // Trailing dot is fine, `f64::from_str` accepts `34.`.
        assert_eq!(
            parse_seconds_default("34.ms"),
            Ok(Duration::from_millis(34))
        );
    }

    #[test]
    fn case_insensitive_suffix() {
        assert_eq!(
            parse_seconds_default("100MS"),
            Ok(Duration::from_millis(100))
        );
        assert_eq!(parse_seconds_default("1S"), Ok(Duration::from_secs(1)));
    }

    #[test]
    fn rejects_nonsense() {
        assert!(parse_seconds_default("").is_err());
        assert!(parse_seconds_default("   ").is_err());
        assert!(parse_seconds_default("abc").is_err());
        assert!(parse_seconds_default("ms").is_err());
        assert!(parse_seconds_default("-5").is_err());
        assert!(parse_seconds_default("inf").is_err());
        assert!(parse_seconds_default("nan").is_err());
        assert!(parse_seconds_default("1e3").is_err());
        assert!(parse_seconds_default("1.2.3s").is_err());
    }

    #[test]
    fn rejects_overflow() {
        assert!(parse_seconds_default("99999999999999h").is_err());
        assert_eq!(
            parse_seconds_default("18446744073709551615ns"),
            Ok(Duration::from_nanos(u64::MAX))
        );
        assert!(parse_seconds_default("18446744073709551616ns").is_err());
    }

    #[test]
    fn positive_variant_rejects_zero_with_explicit_message() {
        let err = parse_positive_millis_default("0").unwrap_err();
        assert_eq!(err, DurationParseError::Zero);
        assert!(parse_positive_millis_default("0ms").is_err());
        assert!(parse_positive_millis_default("0.0s").is_err());
    }

    #[test]
    fn rejects_positive_value_below_one_nanosecond() {
        // Would otherwise truncate to `Duration::ZERO`, which means
        // "unlimited" for `--duration` and a misleading rejection for
        // `--startup-timeout`.
        assert!(parse_seconds_default("0.999ns").is_err());
        assert!(parse_millis_default("0.0000001ms").is_err());
        assert!(parse_positive_millis_default("0.5ns").is_err());
        // Exact zero is still allowed (it's the unlimited sentinel).
        assert_eq!(parse_seconds_default("0"), Ok(Duration::ZERO));
        assert_eq!(parse_seconds_default("0.0"), Ok(Duration::ZERO));
    }

    #[test]
    fn round_trip_format_preserves_precision_across_parsers() {
        let original = Duration::from_micros(250);
        let formatted = format_for_round_trip(original);
        assert_eq!(parse_millis_default(&formatted), Ok(original));
        assert_eq!(parse_positive_millis_default(&formatted), Ok(original));
        assert_eq!(parse_seconds_default(&formatted), Ok(original));
    }
}

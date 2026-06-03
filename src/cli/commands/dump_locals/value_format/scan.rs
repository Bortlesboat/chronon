//! Lexical scanning helpers for container/generic token rendering.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScalarRole {
    Value,
    Key,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct QuoteScan {
    pub end: usize,
    pub closed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScanBoundary {
    Before,
    After,
}

pub(super) fn scan_quoted(value: &str, start: usize, quote_at: usize) -> QuoteScan {
    let Some(quote) = value[quote_at..].chars().next() else {
        return QuoteScan {
            end: value.len(),
            closed: false,
        };
    };
    let mut escaped = false;
    let after_quote = quote_at + quote.len_utf8();

    for (offset, ch) in value[after_quote..].char_indices() {
        let pos = after_quote + offset;
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == quote {
            return QuoteScan {
                end: pos + ch.len_utf8(),
                closed: true,
            };
        }
    }

    let end = value[start..]
        .char_indices()
        .last()
        .map(|(offset, ch)| start + offset + ch.len_utf8())
        .unwrap_or(value.len());
    QuoteScan { end, closed: false }
}

pub(super) fn scan_angle(value: &str, start: usize) -> usize {
    scan_balanced_until(value, start, |ch, _depth_before, depth_after| {
        (ch == '>' && depth_after == 0).then_some(ScanBoundary::After)
    })
}

pub(super) fn scan_balanced_until(
    value: &str,
    start: usize,
    mut boundary: impl FnMut(char, usize, usize) -> Option<ScanBoundary>,
) -> usize {
    let mut depth = 0usize;
    let mut idx = start;

    while idx < value.len() {
        let Some(ch) = value[idx..].chars().next() else {
            break;
        };

        if ch == '"' || ch == '\'' {
            idx = scan_quoted(value, idx, idx).end;
            continue;
        }

        let depth_before = depth;
        match ch {
            '[' | '(' | '{' | '<' => depth += 1,
            ']' | ')' | '}' | '>' => depth = depth.saturating_sub(1),
            _ => {}
        }
        let depth_after = depth;

        if let Some(boundary) = boundary(ch, depth_before, depth_after) {
            return match boundary {
                ScanBoundary::Before => idx,
                ScanBoundary::After => idx + ch.len_utf8(),
            };
        }

        idx += ch.len_utf8();
    }

    value[start..]
        .char_indices()
        .last()
        .map(|(offset, ch)| start + offset + ch.len_utf8())
        .unwrap_or(value.len())
}

pub(super) fn scan_ascii_word(value: &str, start: usize) -> usize {
    let mut end = start;
    for (offset, ch) in value[start..].char_indices() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            end = start + offset + ch.len_utf8();
        } else {
            break;
        }
    }
    end
}

pub(super) fn scan_number(value: &str, start: usize) -> usize {
    let mut end = start;
    for (offset, ch) in value[start..].char_indices() {
        if ch.is_ascii_digit() || matches!(ch, '-' | '+' | '.' | '_' | 'e' | 'E') {
            end = start + offset + ch.len_utf8();
        } else {
            break;
        }
    }
    end
}

pub(super) fn starts_number(value: &str, start: usize) -> bool {
    let rest = &value[start..];
    let mut chars = rest.chars();
    match chars.next() {
        Some(ch) if ch.is_ascii_digit() => true,
        Some('-') => chars.next().is_some_and(|ch| ch.is_ascii_digit()),
        _ => false,
    }
}

pub(super) fn next_non_space(value: &str, start: usize) -> Option<char> {
    value[start..].chars().find(|ch| !ch.is_whitespace())
}

pub(super) fn scalar_role(value: &str, token_end: usize) -> ScalarRole {
    if matches!(next_non_space(value, token_end), Some(':') | Some('=')) {
        ScalarRole::Key
    } else {
        ScalarRole::Value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_nested_generic_angles() {
        // GIVEN
        let value = "Other<b=Deep<c=1>, d=2>, e=3";

        // WHEN
        let end = scan_angle(value, "Other".len());

        // THEN
        assert_eq!(&value[..end], "Other<b=Deep<c=1>, d=2>");
    }
}

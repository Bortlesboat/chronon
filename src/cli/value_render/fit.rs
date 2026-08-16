//! Width-fitting for CLI scalar previews.
//!
//! Fitting a scalar to a character budget: reserve the affixes' fixed width
//! (quotes, `b` prefix, `Type(…)` call, `[…]` brackets) and a truncation marker,
//! then take leading *whole* units whose escaped width fits the rest — never
//! splitting a code point or an escape sequence.

use chronon_python_engine::preview::Omitted;

use super::escape::{escape_bytes, escape_str, escaped_byte_width, escaped_char_width};
use super::marker::{chars_count, marker_overhead_for, marker_text, ELLIPSIS};

/// The leading `budget` bytes of the ellipsis (`.`, `..`, `...`), for the case
/// where not even a bare `...` fits the remaining room.
fn clamped_ellipsis(budget: usize) -> String {
    ELLIPSIS[..budget.min(ELLIPSIS.len())].to_string()
}

/// How a scalar body is escaped when fitting.
#[derive(Clone, Copy)]
pub(super) enum Escape {
    /// Verbatim UTF-8 (atoms, assembled fragments): renders 1:1.
    None,
    /// A `str` body: per-char escaping, evil-codepoint aware.
    Str,
    /// A `bytes` body: per-octet escaping (`\xNN`).
    Byte,
}

/// The affixes wrapped around a fitted body, whose fixed width is reserved out
/// of the budget and re-applied after the body is cut.
#[derive(Default)]
pub(super) struct Affixes {
    /// Quote char (`'` or `"`) wrapping the body, if any.
    pub(super) quote: Option<char>,
    /// Emit a `b` before the opening quote (Python `bytes` literal).
    pub(super) byte_prefix: bool,
    /// A `Name(…)` call wrapper (pathlib repr).
    pub(super) call: Option<String>,
    /// Wrap the (quoted) body in `[…]` (non-identifier attribute names).
    pub(super) brackets: bool,
}

impl Affixes {
    /// Fixed rendered width the affixes add around the inner body.
    fn width(&self) -> usize {
        (if self.quote.is_some() { 2 } else { 0 })
            + usize::from(self.byte_prefix)
            + self.call.as_ref().map_or(0, |name| chars_count(name) + 2)
            + if self.brackets { 2 } else { 0 }
    }
}

/// A fitted scalar: the escaped, affixed body (without the marker) plus the
/// separated marker text, and the total rendered width. Keeping the marker
/// separate lets the caller style it distinctly from the body.
pub(super) struct FittedScalar {
    /// The affixed, escaped body — e.g. `"hello`, `b"\xff`, `PosixPath('/tm`.
    /// Includes the opening (and, when it fits, closing) affixes.
    pub(super) body: String,
    /// The trailing marker (`...` / `...(+N)`), or empty.
    pub(super) marker: String,
    /// Total rendered width of `body + marker`.
    pub(super) width: usize,
}

/// Fit a scalar body + affixes + source omission to `budget` chars.
///
/// `units` is the raw kept data; `escape` says how to escape it; `source` is
/// what the reader already dropped. Any further drop here is folded into the
/// marker's count. The result never exceeds `budget`.
pub(super) fn fit_scalar(
    body: &BodyUnits<'_>,
    escape: Escape,
    affixes: &Affixes,
    source: Omitted,
    budget: usize,
) -> FittedScalar {
    let affix_w = affixes.width();
    let inner_budget = budget.saturating_sub(affix_w);
    let quote = affixes.quote.unwrap_or('"');

    // Fast path: the whole (escaped) body fits, no further truncation.
    let full_w = body.escaped_width(escape, quote);
    if source == Omitted::None && full_w <= inner_budget {
        let inner = body.escape(escape, quote);
        return finish(inner, String::new(), affixes);
    }

    // Reserve marker overhead, then take whole units that fit what remains.
    let marker_upper = marker_overhead_for(source.combine(body.len()));
    if inner_budget <= marker_upper {
        // No room for body + counted marker: bare marker (clamped to budget).
        let marker = clamped_ellipsis(budget);
        let width = chars_count(&marker);
        return FittedScalar {
            body: String::new(),
            marker,
            width,
        };
    }
    let body_budget = inner_budget - marker_upper;
    let (kept, kept_units) = body.take_to_width(escape, quote, body_budget);
    let dropped = body.len() - kept_units;
    let displayed = source.combine(dropped);
    let inner = kept.escape(escape, quote);
    let marker = marker_text(displayed, inner_budget).unwrap_or_default();
    finish(inner, marker, affixes)
}

/// Apply the outer affixes to an already-escaped inner body + marker, returning
/// the fitted parts. The marker sits *after* the closing quote/wrappers.
fn finish(inner: String, marker: String, affixes: &Affixes) -> FittedScalar {
    let mut body = String::new();
    if let Some(name) = &affixes.call {
        body.push_str(name);
        body.push('(');
    }
    if affixes.brackets {
        body.push('[');
    }
    if affixes.byte_prefix {
        body.push('b');
    }
    if let Some(q) = affixes.quote {
        body.push(q);
    }
    body.push_str(&inner);
    if let Some(q) = affixes.quote {
        body.push(q);
    }
    if affixes.brackets {
        body.push(']');
    }
    if affixes.call.is_some() {
        body.push(')');
    }
    let width = chars_count(&body) + chars_count(&marker);
    FittedScalar {
        body,
        marker,
        width,
    }
}

/// The raw kept units of a scalar body: either text (str/atom/path) or octets
/// (bytes). Abstracts unit counting/taking/escaping so `fit_scalar` is shared.
pub(super) enum BodyUnits<'a> {
    Text(&'a str),
    Bytes(&'a [u8]),
}

impl BodyUnits<'_> {
    /// Number of source units (chars for text, octets for bytes).
    fn len(&self) -> usize {
        match self {
            BodyUnits::Text(s) => chars_count(s),
            BodyUnits::Bytes(b) => b.len(),
        }
    }

    /// Escaped rendered width of the whole body.
    fn escaped_width(&self, escape: Escape, quote: char) -> usize {
        match (self, escape) {
            (BodyUnits::Text(s), Escape::None) => chars_count(s),
            (BodyUnits::Text(s), _) => s.chars().map(|c| escaped_char_width(c, quote)).sum(),
            (BodyUnits::Bytes(b), _) => b.iter().map(|&x| escaped_byte_width(x, quote)).sum(),
        }
    }

    /// Escape the whole body to a string.
    fn escape(&self, escape: Escape, quote: char) -> String {
        match (self, escape) {
            (BodyUnits::Text(s), Escape::None) => (*s).to_string(),
            (BodyUnits::Text(s), _) => escape_str(s, quote),
            (BodyUnits::Bytes(b), _) => escape_bytes(b, quote),
        }
    }

    /// Take leading whole units whose escaped width is `<= width`; return the
    /// kept prefix and its unit count. Never splits a code point or escape.
    fn take_to_width(&self, escape: Escape, quote: char, width: usize) -> (BodyOwned, usize) {
        match self {
            BodyUnits::Text(s) => {
                let mut used = 0;
                let mut kept = String::new();
                let mut n = 0;
                for ch in s.chars() {
                    let w = match escape {
                        Escape::None => 1,
                        _ => escaped_char_width(ch, quote),
                    };
                    if used + w > width {
                        break;
                    }
                    used += w;
                    n += 1;
                    kept.push(ch);
                }
                (BodyOwned::Text(kept), n)
            }
            BodyUnits::Bytes(b) => {
                let mut used = 0;
                let mut kept: Vec<u8> = Vec::new();
                let mut n = 0;
                for &byte in *b {
                    let w = escaped_byte_width(byte, quote);
                    if used + w > width {
                        break;
                    }
                    used += w;
                    n += 1;
                    kept.push(byte);
                }
                (BodyOwned::Bytes(kept), n)
            }
        }
    }
}

/// Owned counterpart of [`BodyUnits`], produced by `take_to_width`.
enum BodyOwned {
    Text(String),
    Bytes(Vec<u8>),
}

impl BodyOwned {
    fn escape(&self, escape: Escape, quote: char) -> String {
        match self {
            BodyOwned::Text(s) => BodyUnits::Text(s).escape(escape, quote),
            BodyOwned::Bytes(b) => BodyUnits::Bytes(b).escape(escape, quote),
        }
    }
}

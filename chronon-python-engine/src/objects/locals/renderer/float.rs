//! Float local rendering parses `PyFloatObject` directly from remote memory.
//!
//! Layout sketch:
//! `PyFloatObject = PyObject_HEAD + ob_fval:f64`
//!
//! Example:
//! value `3.14` is stored in `ob_fval` as IEEE-754 binary64 bits. The parser
//! reads `ob_fval` using debug offsets and reinterprets those bits as `f64`.
//! Float parsing has one fixed payload field, so the only variant axis here is
//! field placement across runtime builds, which is why this path is driven by
//! debug offsets rather than a hand-coded struct layout.

use crate::buffer::get_member_u64;
use crate::offsets::PyDebugOffsets;
use crate::preview::{AtomKind, ScalarPreview};
use chronon_process::{ProcessMemory, RemoteAddress};

fn read_py_float<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> chronon_process::Result<f64> {
    let size = offsets.float_object.size.as_usize();
    let off = offsets.float_object.ob_fval.as_usize();
    let read_len = size.max(off + std::mem::size_of::<f64>());
    let buf = handle.read_memory(addr, read_len)?;
    let bits = get_member_u64(&buf, off)?;
    Ok(f64::from_ne_bytes(bits.to_ne_bytes()))
}

pub(super) fn build_scalar<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> chronon_process::Result<ScalarPreview> {
    read_py_float(handle, offsets, addr).map(format_py_float)
}

/// Approximate Python's repr() for a float. Rust's `{:?}` already keeps the
/// trailing `.0` on whole values (so `1.0` isn't mistaken for an int), emits
/// `inf`/`-inf` for infinities, and uses scientific notation for very small
/// or large magnitudes. The exponent formatting still diverges from CPython
/// (`1e16` vs Python's `1e+16`, `1e-5` vs `1e-05`); accepted because dumps
/// are read by humans, not parsed. The only manual override is `nan`, since
/// `{:?}` emits `NaN` and Python's repr uses lowercase.
fn format_py_float(v: f64) -> ScalarPreview {
    let text = if v.is_nan() {
        "nan".to_string()
    } else {
        format!("{v:?}")
    };
    ScalarPreview::Atom {
        text,
        kind: AtomKind::Number,
    }
}

#[cfg(test)]
mod tests {
    use super::format_py_float;
    use crate::preview::ScalarPreview;

    fn text(v: f64) -> String {
        match format_py_float(v) {
            ScalarPreview::Atom { text, .. } => text,
            other => panic!("expected atom, got {other:?}"),
        }
    }

    #[test]
    fn whole_number_keeps_trailing_zero() {
        assert_eq!(text(1.0), "1.0");
        assert_eq!(text(-0.0), "-0.0");
    }

    #[test]
    fn nan_uses_lowercase_to_match_python() {
        assert_eq!(text(f64::NAN), "nan");
    }

    #[test]
    fn infinities_render_like_python() {
        assert_eq!(text(f64::INFINITY), "inf");
        assert_eq!(text(f64::NEG_INFINITY), "-inf");
    }

    #[test]
    fn subnormal_uses_scientific_notation() {
        // Subnormals like 5e-324 must not expand to hundreds of leading zeros.
        let s = text(5e-324);
        assert!(s.contains('e'), "subnormal should use scientific: {s}");
        assert!(s.len() < 20, "subnormal expansion too long: {s}");
    }
}

//! Int local rendering.
//!
//! CPython stores integers as `PyLongObject`, where sign and digit count live
//! in `lv_tag` and limbs live in `ob_digit[]` with base 2^30 digits.
//!
//! Layout sketch:
//! `PyLongObject = PyObject_HEAD + lv_tag + ob_digit[0..ndigits)`
//!
//! Example:
//! value `2^30 + 5` is represented as digits `[5, 1]`.
//! The parser reads `lv_tag` and `ob_digit` via debug offsets and reconstructs
//! the numeric value from low limb to high limb.
//! Sign lives in `lv_tag` metadata while magnitude lives in limbs, so negative
//! and positive values share the same limb decoding path with sign applied last.

use crate::objects::reading::read_py_long;
use crate::offsets::PyDebugOffsets;
use chronon_process::{ProcessMemory, RemoteAddress};

pub(super) fn render_scalar<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> chronon_process::Result<String> {
    read_py_long(handle, offsets, addr).map(|v| v.to_string())
}

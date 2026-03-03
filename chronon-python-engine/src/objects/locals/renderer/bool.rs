//! Bool local rendering.
//!
//! CPython represents bool as a subtype of int, so the payload follows
//! `PyLongObject` layout semantics.
//!
//! Layout sketch:
//! `PyBoolObject = PyObject_HEAD + lv_tag + ob_digit[]`
//!
//! Example:
//! `False` is encoded like integer zero and `True` is encoded like integer one.
//! The parser reads `lv_tag` and `ob_digit` through debug offsets and then
//! normalizes the numeric result to `False` or `True`.
//! At the memory level this means bool parsing depends on the same limb format
//! and sign/size metadata used by integers, even though CPython exposes two
//! canonical singleton instances at the language level.
//! This shared representation also explains why bool subclass detection is a
//! type-classification concern while payload decoding remains integer-based.

use crate::objects::reading::read_py_long;
use crate::offsets::PyDebugOffsets;
use chronon_process::{ProcessMemory, RemoteAddress};

pub(super) fn render_scalar<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> chronon_process::Result<String> {
    read_py_long(handle, offsets, addr).map(|v| if v != 0 { "True" } else { "False" }.to_string())
}

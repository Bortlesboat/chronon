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
use chronon_process::{ProcessMemory, RemoteAddress};

fn read_py_float<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> chronon_process::Result<f64> {
    let size = offsets.float_object.size as usize;
    let off = offsets.float_object.ob_fval as usize;
    let read_len = size.max(off + std::mem::size_of::<f64>());
    let buf = handle.read_memory(addr, read_len)?;
    let bits = get_member_u64(&buf, off);
    Ok(f64::from_ne_bytes(bits.to_ne_bytes()))
}

pub(super) fn render_scalar<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> chronon_process::Result<String> {
    read_py_float(handle, offsets, addr).map(|v| v.to_string())
}

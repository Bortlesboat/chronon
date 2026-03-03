//! Bytes local rendering for CPython `PyBytesObject`.
//!
//! Memory region sketch:
//! `addr + 0x00    [PyObject_HEAD ...]`
//! `addr + ob_size [payload length]`
//! `addr + ob_sval [byte payload, may include NUL and non-printables]`
//!
//! The bytes reader uses debug offsets to locate `ob_size` and `ob_sval`, then
//! applies bounded decoding before this module formats output as escaped bytes.
//! Unlike unicode, bytes are not code points and have no width or state flags,
//! so parsing is direct length plus payload. The important context is that
//! payload can contain any byte value, including `0x00`, which is why display
//! uses explicit escaping instead of C-string assumptions.

use crate::objects::locals::utils::format_bytes;
use crate::objects::reading::read_py_bytes;
use crate::offsets::PyDebugOffsets;
use chronon_process::{ProcessMemory, RemoteAddress};

pub(super) fn render_scalar<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
    max_chars: usize,
) -> chronon_process::Result<String> {
    read_py_bytes(handle, offsets, addr, max_chars as isize).map(format_bytes)
}

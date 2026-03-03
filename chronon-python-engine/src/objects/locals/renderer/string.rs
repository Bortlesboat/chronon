//! String local rendering for CPython `PyUnicodeObject`.
//!
//! Memory region sketch:
//! `addr + 0x00  [PyObject_HEAD ...]`
//! `addr + state [state bitfield: kind, compact, ascii]`
//! `addr + len   [length]`
//! `addr + ...   [inline data for compact unicode]`
//! `addr + ...   [data pointer for non-compact unicode]`
//!
//! CPython has compact-ascii, compact-non-ascii, and non-compact unicode
//! storage forms, and free-threaded builds use a different state bit layout.
//! The underlying unicode reader resolves these variants via debug offsets.
//! The `kind` bits determine element width as 1-byte, 2-byte, or 4-byte code
//! units, and the compact/ascii bits determine whether payload starts inside the
//! object header or is referenced by an out-of-line pointer. That distinction is
//! the key reason unicode parsing needs explicit state decoding before reading
//! characters from remote memory.

use crate::objects::locals::utils::escape_and_quote_string;
use crate::objects::reading::read_py_str;
use crate::offsets::PyDebugOffsets;
use chronon_process::{ProcessMemory, RemoteAddress};

pub(super) fn render_scalar<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
    max_chars: usize,
) -> chronon_process::Result<String> {
    read_py_str(handle, offsets, addr, max_chars as isize).map(|s| escape_and_quote_string(&s))
}

//! Typed wrappers for reading Python objects from remote memory.
//!
//! Each wrapper stores a fixed-size buffer and interprets its fields using the
//! runtime offsets supplied by `PyDebugOffsets`.

use crate::buffer::get_member_usize;
#[cfg(test)]
use crate::constants::{SIZEOF_CODE_OBJ, SIZEOF_INTERP_FRAME, SIZEOF_THREAD_STATE};
#[cfg(test)]
use crate::offsets::{InterpreterFrameOffsets, PyDebugOffsets};
#[cfg(test)]
use crate::types::address::{CodeObjectAddr, PythonThreadId};
use crate::{ErrorContext, Result};
#[cfg(test)]
use chronon_process::{NativeThreadId, StructOffset};
use chronon_process::{ProcessMemory, RemoteAddress};

/// Read a fixed-size struct buffer from remote memory, naming `what` in the
/// error context.
#[inline]
fn read_fixed<const N: usize, P: ProcessMemory>(
    handle: &P,
    address: RemoteAddress,
    what: &str,
) -> Result<[u8; N]> {
    let mut buffer = [0u8; N];
    handle
        .read(address, &mut buffer)
        .with_context(|| format!("failed to read {what} at 0x{:x}", address.as_usize()))?;
    Ok(buffer)
}

/// Read a pointer-sized member at `offset` within `buffer`, treating a zero
/// offset (field absent from the debug-offset table) or an out-of-bounds field
/// as a null pointer.
#[inline]
fn read_optional_member_ptr(buffer: &[u8], offset: usize) -> Result<RemoteAddress> {
    // An absent field can be encoded as offset zero or fall outside an older
    // copied prefix. Treat both forms as a null compatibility value.
    if offset == 0 || !member_fits_in_buffer(offset, std::mem::size_of::<usize>(), buffer.len()) {
        return Ok(RemoteAddress::NULL);
    }
    Ok(RemoteAddress::new(get_member_usize(buffer, offset)?))
}

#[inline]
#[must_use]
fn member_fits_in_buffer(offset: usize, width: usize, buffer_len: usize) -> bool {
    offset
        .checked_add(width)
        .is_some_and(|end| end <= buffer_len)
}

mod bytes;
mod code;
mod frame;
mod thread;

pub(super) use bytes::RemoteBytesObject;
pub use code::{RemoteCodeObject, TlbcArrayError};
#[cfg(test)]
use frame::FrameNamespaceLayout;
pub use frame::RemoteInterpreterFrame;
pub use thread::{RemoteThreadState, RemoteThreadStateReadSpec};

#[cfg(test)]
#[path = "remote_tests.rs"]
mod tests;

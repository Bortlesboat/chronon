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
use crate::Result;
use chronon_process::RemoteAddress;
#[cfg(test)]
use chronon_process::{NativeThreadId, StructOffset};

/// Macro to implement the common `read()` pattern for remote objects.
///
/// This handles the repetitive pattern of:
/// 1. Creating a fixed-size buffer
/// 2. Reading from remote memory with error context
/// 3. Returning Self with buffer and offsets
///
/// # Variants:
/// - Basic: `impl_remote_read!(pub(super), StructName, SIZEOF_CONST, offsets_field, "description")`
/// - With address: `impl_remote_read!(pub(super), StructName, SIZEOF_CONST, offsets_field, "description", addr_type)`
macro_rules! impl_remote_read {
    // Basic variant: buffer + offsets only, no address conversion
    ($visibility:vis, $struct_name:ident, $size_const:expr, $offsets_field:ident, $desc:literal) => {
        impl $struct_name {
            /// Read from remote process memory.
            ///
            /// # Errors
            /// Returns an error if reading from remote memory fails.
            #[inline]
            $visibility fn read<P: ProcessMemory>(
                handle: &P,
                address: RemoteAddress,
                debug_offsets: &PyDebugOffsets,
            ) -> Result<Self> {
                let mut buffer = [0u8; $size_const];
                handle.read(address, &mut buffer).with_context(|| {
                    format!(
                        concat!("failed to read ", $desc, " at 0x{:x}"),
                        address.as_usize()
                    )
                })?;
                Ok(Self {
                    buffer,
                    offsets: debug_offsets.$offsets_field,
                })
            }
        }
    };

    // Variant with typed address that needs .as_remote() conversion
    ($visibility:vis, $struct_name:ident, $size_const:expr, $offsets_field:ident, $desc:literal, $addr_type:ty) => {
        impl $struct_name {
            /// Read from remote process memory.
            ///
            /// # Errors
            /// Returns an error if reading from remote memory fails.
            #[inline]
            $visibility fn read<P: ProcessMemory>(
                handle: &P,
                address: $addr_type,
                debug_offsets: &PyDebugOffsets,
            ) -> Result<Self> {
                let mut buffer = [0u8; $size_const];
                handle
                    .read(address.as_remote(), &mut buffer)
                    .with_context(|| {
                        format!(
                            concat!("failed to read ", $desc, " at 0x{:x}"),
                            address.as_usize()
                        )
                    })?;
                Ok(Self {
                    buffer,
                    offsets: debug_offsets.$offsets_field,
                })
            }

            #[inline]
            pub const fn buffer_size() -> usize {
                $size_const
            }
        }
    };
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

//! Remote Objects - Typed wrappers for reading Python objects from remote memory.
//!
//! This module provides exquisite type-safe wrappers around raw memory buffers
//! read from a remote Python process. Each wrapper holds a stack-allocated buffer and
//! provides accessor methods that use runtime offsets from `PyDebugOffsets`. This
//! looks overengineered but once you start using it its sooooooooooo good!

use crate::buffer::{
    get_member_i32, get_member_i8, get_member_isize, get_member_u32, get_member_usize,
    RemoteStructReadSize,
};
use crate::constants::{
    SIZEOF_BYTES_OBJ, SIZEOF_CODE_OBJ, SIZEOF_GC_RUNTIME_STATE, SIZEOF_INTERP_FRAME,
    SIZEOF_THREAD_STATE, SIZEOF_UNICODE_OBJ,
};
use crate::offsets::{
    BytesObjectOffsets, CodeObjectOffsets, GCOffsets, InterpreterFrameOffsets, PyDebugOffsets,
    ThreadStateOffsets, UnicodeObjectOffsets, PY_TAG_BITS,
};
use crate::types::address::{CodeObjectAddr, FrameAddr, InterpreterStateAddr, ThreadStateAddr};
use chronon_process::ProcessMemory;
use chronon_process::RemoteAddress;
use chronon_process::{Error, ErrorContext, Result};

/// Macro to implement the common `read()` pattern for remote objects.
///
/// This handles the repetitive pattern of:
/// 1. Creating a fixed-size buffer
/// 2. Reading from remote memory with error context
/// 3. Returning Self with buffer and offsets
///
/// # Variants:
/// - Basic: `impl_remote_read!(StructName, SIZEOF_CONST, offsets_field, "description")`
/// - With address: `impl_remote_read!(StructName, SIZEOF_CONST, offsets_field, "description", addr_type)`
/// - With min size: `impl_remote_read!(StructName, SIZEOF_CONST, offsets_field, "description", @min_size)`
macro_rules! impl_remote_read {
    // Basic variant: buffer + offsets only, no address conversion
    ($struct_name:ident, $size_const:expr, $offsets_field:ident, $desc:literal) => {
        impl $struct_name {
            /// Read from remote process memory.
            ///
            /// # Errors
            /// Returns an error if reading from remote memory fails.
            #[inline]
            pub fn read<P: ProcessMemory>(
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

            #[inline]
            pub const fn buffer_size() -> usize {
                $size_const
            }
        }
    };

    // Variant with typed address that needs .as_remote() conversion
    ($struct_name:ident, $size_const:expr, $offsets_field:ident, $desc:literal, $addr_type:ty) => {
        impl $struct_name {
            /// Read from remote process memory.
            ///
            /// # Errors
            /// Returns an error if reading from remote memory fails.
            #[inline]
            pub fn read<P: ProcessMemory>(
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

    // Variant with min size (reads up to offsets.size bytes)
    ($struct_name:ident, $size_const:expr, $offsets_field:ident, $desc:literal, @min_size) => {
        impl $struct_name {
            /// Read from remote process memory.
            ///
            /// # Errors
            /// Returns an error if reading from remote memory fails.
            #[inline]
            pub fn read<P: ProcessMemory>(
                handle: &P,
                address: RemoteAddress,
                debug_offsets: &PyDebugOffsets,
            ) -> Result<Self> {
                // CPython struct size fits in usize on 64-bit platforms
                let read_size = (debug_offsets.$offsets_field.size as usize).min($size_const);
                let mut buffer = [0u8; $size_const];
                handle
                    .read(address, &mut buffer[..read_size])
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

/// Typed wrapper for reading _`PyInterpreterFrame` from remote memory.
///
/// Holds a stack-allocated buffer and provides typed accessors for frame fields.
/// Uses runtime offsets from `PyDebugOffsets`.
pub struct RemoteInterpreterFrame {
    buffer: [u8; SIZEOF_INTERP_FRAME],
    offsets: InterpreterFrameOffsets,
}

impl_remote_read!(
    RemoteInterpreterFrame,
    SIZEOF_INTERP_FRAME,
    interpreter_frame,
    "interpreter frame",
    FrameAddr
);

impl RemoteInterpreterFrame {
    /// Create from an existing buffer slice (e.g., from stack chunks).
    ///
    /// # Errors
    /// Returns an error if the buffer is too small for an interpreter frame.
    #[inline]
    pub fn from_slice(data: &[u8], debug_offsets: &PyDebugOffsets) -> Result<Self> {
        if data.len() < SIZEOF_INTERP_FRAME {
            return Err(Error::InvalidData(
                "Buffer too small for interpreter frame".into(),
            ));
        }
        let mut buffer = [0u8; SIZEOF_INTERP_FRAME];
        buffer.copy_from_slice(&data[..SIZEOF_INTERP_FRAME]);
        Ok(Self {
            buffer,
            offsets: debug_offsets.interpreter_frame,
        })
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn previous(&self) -> FrameAddr {
        FrameAddr::new(get_member_usize(
            &self.buffer,
            self.offsets.previous as usize,
        ))
    }

    /// Python stores tag bits in the lower 2 bits of the executable pointer.
    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn executable(&self) -> CodeObjectAddr {
        let raw = get_member_usize(&self.buffer, self.offsets.executable as usize);
        CodeObjectAddr::new(raw).clear_low_bits(PY_TAG_BITS)
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn instr_ptr(&self) -> RemoteAddress {
        RemoteAddress::new(get_member_usize(
            &self.buffer,
            self.offsets.instr_ptr as usize,
        ))
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn owner(&self) -> u8 {
        get_member_i8(&self.buffer, self.offsets.owner as usize) as u8
    }

    /// Read `localsplus[0]` (the first local slot) directly from the cached buffer.
    ///
    /// Returns `RemoteAddress::NULL` if the offset is unknown or the slot would
    /// fall outside `SIZEOF_INTERP_FRAME`. Tag bits are stripped so the result
    /// is a clean object pointer (free-threaded `_PyStackRef` compatible).
    #[inline]
    #[must_use]
    pub fn localsplus0(&self) -> RemoteAddress {
        let offset = self.offsets.localsplus as usize;
        if offset == 0 || offset.saturating_add(std::mem::size_of::<usize>()) > self.buffer.len() {
            return RemoteAddress::NULL;
        }
        let raw = get_member_usize(&self.buffer, offset);
        RemoteAddress::new(raw).clear_low_bits(PY_TAG_BITS)
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn stackpointer(&self) -> RemoteAddress {
        RemoteAddress::new(get_member_usize(
            &self.buffer,
            self.offsets.stackpointer as usize,
        ))
    }

    /// Only valid for free-threaded (GIL-disabled) Python builds.
    /// Returns 0 for non-free-threaded builds or if `tlbc_index` offset is not set.
    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn tlbc_index(&self) -> i32 {
        if self.offsets.tlbc_index != 0 {
            get_member_i32(&self.buffer, self.offsets.tlbc_index as usize)
        } else {
            0
        }
    }

    #[inline]
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8] {
        &self.buffer
    }
}

/// Typed wrapper for reading `PyThreadState` from remote memory.
pub struct RemoteThreadState {
    buffer: [u8; SIZEOF_THREAD_STATE],
    offsets: ThreadStateOffsets,
    err_stackitem_exc_value_offset: u64,
}

/// Cached description of the `PyThreadState` bytes Chronon needs to read.
///
/// CPython exposes the full structure size, but stack sampling only touches a
/// fixed subset of fields. Build this once from `PyDebugOffsets` and reuse it
/// on the hot path to avoid recalculating the minimal read length.
#[derive(Debug, Clone, Copy)]
pub struct RemoteThreadStateReadSpec {
    read_len: usize,
    offsets: ThreadStateOffsets,
    err_stackitem_exc_value_offset: u64,
}

fn required_thread_state_bytes(debug_offsets: &PyDebugOffsets) -> usize {
    let offsets = debug_offsets.thread_state;
    let mut read_size = RemoteStructReadSize::new(offsets.size, SIZEOF_THREAD_STATE);

    read_size
        .include::<isize>(offsets.native_thread_id)
        .include::<isize>(offsets.thread_id)
        .include::<usize>(offsets.interp)
        .include::<usize>(offsets.current_frame)
        .include::<usize>(offsets.next)
        .include_optional::<usize>(offsets.base_frame)
        .include_optional::<usize>(offsets.last_profiled_frame)
        .include_optional::<i32>(offsets.holds_gil)
        .include_optional::<i32>(offsets.gil_requested)
        .include_optional::<usize>(offsets.gc_frame)
        .include_optional::<usize>(offsets.current_exception)
        .include_optional::<u32>(offsets.status);

    if offsets.exc_state != 0 {
        read_size.include::<usize>(offsets.exc_state + debug_offsets.err_stackitem.exc_value);
    }

    read_size.finish()
}

impl RemoteThreadState {
    #[inline]
    #[must_use]
    pub fn read_spec(debug_offsets: &PyDebugOffsets) -> RemoteThreadStateReadSpec {
        RemoteThreadStateReadSpec::new(debug_offsets)
    }

    #[inline]
    #[must_use]
    pub fn read_size(debug_offsets: &PyDebugOffsets) -> usize {
        Self::read_spec(debug_offsets).byte_len()
    }

    /// Create from an existing buffer slice.
    ///
    /// # Errors
    /// Returns an error if the buffer is too small for the fields Chronon reads.
    #[inline]
    pub fn from_slice(data: &[u8], debug_offsets: &PyDebugOffsets) -> Result<Self> {
        Self::read_spec(debug_offsets).parse(data)
    }

    /// Read from remote process memory.
    ///
    /// # Errors
    /// Returns an error if reading the thread state from remote memory fails.
    #[inline]
    pub fn read<P: ProcessMemory>(
        handle: &P,
        address: ThreadStateAddr,
        debug_offsets: &PyDebugOffsets,
    ) -> Result<Self> {
        Self::read_spec(debug_offsets).read(handle, address)
    }
}

impl RemoteThreadStateReadSpec {
    #[inline]
    #[must_use]
    pub fn new(debug_offsets: &PyDebugOffsets) -> Self {
        Self {
            read_len: required_thread_state_bytes(debug_offsets),
            offsets: debug_offsets.thread_state,
            err_stackitem_exc_value_offset: debug_offsets.err_stackitem.exc_value,
        }
    }

    #[inline]
    #[must_use]
    pub const fn byte_len(self) -> usize {
        self.read_len
    }

    /// Create a thread-state view from an existing buffer.
    ///
    /// # Errors
    /// Returns an error if the buffer is too small for the fields Chronon reads.
    #[inline]
    pub fn parse(self, data: &[u8]) -> Result<RemoteThreadState> {
        if data.len() < self.read_len {
            return Err(Error::InvalidData(
                "Buffer too small for thread state".into(),
            ));
        }

        let mut buffer = [0u8; SIZEOF_THREAD_STATE];
        buffer[..self.read_len].copy_from_slice(&data[..self.read_len]);
        Ok(RemoteThreadState {
            buffer,
            offsets: self.offsets,
            err_stackitem_exc_value_offset: self.err_stackitem_exc_value_offset,
        })
    }

    /// Read a thread-state view from remote process memory.
    ///
    /// # Errors
    /// Returns an error if reading the thread state from remote memory fails.
    #[inline]
    pub fn read<P: ProcessMemory>(
        self,
        handle: &P,
        address: ThreadStateAddr,
    ) -> Result<RemoteThreadState> {
        let mut buffer = [0u8; SIZEOF_THREAD_STATE];
        handle
            .read(address.as_remote(), &mut buffer[..self.read_len])
            .with_context(|| {
                format!("failed to read thread state at 0x{:x}", address.as_usize())
            })?;
        Ok(RemoteThreadState {
            buffer,
            offsets: self.offsets,
            err_stackitem_exc_value_offset: self.err_stackitem_exc_value_offset,
        })
    }
}

impl RemoteThreadState {
    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn native_thread_id(&self) -> isize {
        get_member_isize(&self.buffer, self.offsets.native_thread_id as usize)
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn thread_id(&self) -> isize {
        get_member_isize(&self.buffer, self.offsets.thread_id as usize)
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn interp(&self) -> InterpreterStateAddr {
        InterpreterStateAddr::new(get_member_usize(&self.buffer, self.offsets.interp as usize))
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn current_frame(&self) -> FrameAddr {
        FrameAddr::new(get_member_usize(
            &self.buffer,
            self.offsets.current_frame as usize,
        ))
    }

    /// Get the base frame address (3.15+ only).
    ///
    /// Returns NULL for Python < 3.15 where `base_frame` doesn't exist.
    /// This allows callers to skip `base_frame` validation on older versions.
    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn base_frame(&self) -> FrameAddr {
        // base_frame is only available in Python 3.15+
        // When offset is 0, the field doesn't exist - return NULL to skip validation
        if self.offsets.base_frame == 0 {
            return FrameAddr::NULL;
        }
        FrameAddr::new(get_member_usize(
            &self.buffer,
            self.offsets.base_frame as usize,
        ))
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn last_profiled_frame(&self) -> FrameAddr {
        FrameAddr::new(get_member_usize(
            &self.buffer,
            self.offsets.last_profiled_frame as usize,
        ))
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn next(&self) -> ThreadStateAddr {
        ThreadStateAddr::new(get_member_usize(&self.buffer, self.offsets.next as usize))
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn holds_gil(&self) -> bool {
        get_member_i32(&self.buffer, self.offsets.holds_gil as usize) != 0
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn gil_requested(&self) -> bool {
        if self.offsets.gil_requested != 0 {
            get_member_i32(&self.buffer, self.offsets.gil_requested as usize) != 0
        } else {
            false
        }
    }

    /// Get the GC frame address from thread state (3.12 fork only).
    ///
    /// Returns NULL when the offset doesn't exist (upstream Python versions
    /// store gc_frame in `_gc_runtime_state` per-interpreter instead).
    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn gc_frame(&self) -> FrameAddr {
        if self.offsets.gc_frame == 0 {
            return FrameAddr::NULL;
        }
        FrameAddr::new(get_member_usize(
            &self.buffer,
            self.offsets.gc_frame as usize,
        ))
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn current_exception(&self) -> RemoteAddress {
        RemoteAddress::new(get_member_usize(
            &self.buffer,
            self.offsets.current_exception as usize,
        ))
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn exc_state_exc_value(&self) -> RemoteAddress {
        let offset = self.offsets.exc_state as usize + self.err_stackitem_exc_value_offset as usize;
        RemoteAddress::new(get_member_usize(&self.buffer, offset))
    }

    /// Check if thread is "active" (for free-threaded builds).
    /// This replaces `holds_gil()` for free-threaded builds where status is a bitfield.
    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn status_active(&self) -> bool {
        if self.offsets.status != 0 {
            let status = get_member_u32(&self.buffer, self.offsets.status as usize);
            // Active bit is at position 4 in ThreadState.status bitfield
            (status >> 4) & 1 != 0
        } else {
            false
        }
    }

    #[inline]
    #[must_use]
    pub const fn buffer_size() -> usize {
        SIZEOF_THREAD_STATE
    }
}

/// Typed wrapper for reading GC runtime state from remote memory.
pub struct RemoteGcRuntimeState {
    buffer: [u8; SIZEOF_GC_RUNTIME_STATE],
    offsets: GCOffsets,
}

impl_remote_read!(RemoteGcRuntimeState, SIZEOF_GC_RUNTIME_STATE, gc, "GC state", @min_size);

impl RemoteGcRuntimeState {
    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn collecting(&self) -> i32 {
        get_member_i32(&self.buffer, self.offsets.collecting as usize)
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn frame(&self) -> RemoteAddress {
        RemoteAddress::new(get_member_usize(&self.buffer, self.offsets.frame as usize))
    }
}

/// Typed wrapper for reading `PyCodeObject` from remote memory.
pub struct RemoteCodeObject {
    buffer: [u8; SIZEOF_CODE_OBJ],
    offsets: CodeObjectOffsets,
    address: CodeObjectAddr,
}

impl RemoteCodeObject {
    /// Read from remote process memory.
    ///
    /// # Errors
    /// Returns an error if reading the code object from remote memory fails.
    #[inline]
    pub fn read<P: ProcessMemory>(
        handle: &P,
        address: CodeObjectAddr,
        debug_offsets: &PyDebugOffsets,
    ) -> Result<Self> {
        let mut buffer = [0u8; SIZEOF_CODE_OBJ];
        handle
            .read(address.as_remote(), &mut buffer)
            .with_context(|| format!("failed to read code object at 0x{:x}", address.as_usize()))?;
        Ok(Self {
            buffer,
            offsets: debug_offsets.code_object,
            address,
        })
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn qualname(&self) -> RemoteAddress {
        RemoteAddress::new(get_member_usize(
            &self.buffer,
            self.offsets.qualname as usize,
        ))
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn filename(&self) -> RemoteAddress {
        RemoteAddress::new(get_member_usize(
            &self.buffer,
            self.offsets.filename as usize,
        ))
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn linetable(&self) -> RemoteAddress {
        RemoteAddress::new(get_member_usize(
            &self.buffer,
            self.offsets.linetable as usize,
        ))
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn firstlineno(&self) -> i32 {
        get_member_i32(&self.buffer, self.offsets.firstlineno as usize)
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn argcount(&self) -> i32 {
        get_member_i32(&self.buffer, self.offsets.argcount as usize)
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn localsplusnames(&self) -> RemoteAddress {
        RemoteAddress::new(get_member_usize(
            &self.buffer,
            self.offsets.localsplusnames as usize,
        ))
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn addr_code_adaptive(&self) -> RemoteAddress {
        self.address.as_remote() + self.offsets.co_code_adaptive as usize
    }

    /// Only valid for free-threaded (GIL-disabled) Python builds.
    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn addr_co_tlbc(&self) -> RemoteAddress {
        if self.offsets.co_tlbc != 0 {
            self.address.as_remote() + self.offsets.co_tlbc as usize
        } else {
            RemoteAddress::NULL
        }
    }

    #[inline]
    #[must_use]
    pub const fn buffer_size() -> usize {
        SIZEOF_CODE_OBJ
    }
}

/// Typed wrapper for reading `PyUnicodeObject` from remote memory.
pub struct RemoteUnicodeObject {
    buffer: [u8; SIZEOF_UNICODE_OBJ],
    offsets: UnicodeObjectOffsets,
}

impl_remote_read!(
    RemoteUnicodeObject,
    SIZEOF_UNICODE_OBJ,
    unicode_object,
    "PyUnicodeObject"
);

impl RemoteUnicodeObject {
    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn length(&self) -> isize {
        get_member_isize(&self.buffer, self.offsets.length as usize)
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub const fn asciiobject_size(&self) -> usize {
        self.offsets.asciiobject_size as usize
    }
}

/// Typed wrapper for reading `PyBytesObject` from remote memory.
pub struct RemoteBytesObject {
    buffer: [u8; SIZEOF_BYTES_OBJ],
    offsets: BytesObjectOffsets,
}

impl_remote_read!(
    RemoteBytesObject,
    SIZEOF_BYTES_OBJ,
    bytes_object,
    "PyBytesObject"
);

impl RemoteBytesObject {
    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn ob_size(&self) -> isize {
        get_member_isize(&self.buffer, self.offsets.ob_size as usize)
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub const fn ob_sval_offset(&self) -> usize {
        self.offsets.ob_sval as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_state_read_size_includes_high_optional_fields() {
        let mut debug_offsets = PyDebugOffsets::default();
        debug_offsets.thread_state.size = SIZEOF_THREAD_STATE as u64;
        debug_offsets.thread_state.last_profiled_frame = 128;
        debug_offsets.thread_state.gc_frame = 256;
        debug_offsets.thread_state.current_exception = 384;
        debug_offsets.thread_state.status = 512;
        debug_offsets.thread_state.exc_state = 700;
        debug_offsets.err_stackitem.exc_value = 24;

        assert_eq!(
            RemoteThreadState::read_size(&debug_offsets),
            700 + 24 + std::mem::size_of::<usize>()
        );
    }

    #[test]
    fn thread_state_read_size_clamps_to_local_buffer_size() {
        let mut debug_offsets = PyDebugOffsets::default();
        debug_offsets.thread_state.size = (SIZEOF_THREAD_STATE * 2) as u64;
        debug_offsets.thread_state.last_profiled_frame = SIZEOF_THREAD_STATE as u64 + 128;

        assert_eq!(
            RemoteThreadState::read_size(&debug_offsets),
            SIZEOF_THREAD_STATE
        );
    }
}

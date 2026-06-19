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
    SIZEOF_THREAD_STATE,
};
use crate::offsets::{
    BytesObjectOffsets, CodeObjectOffsets, GCOffsets, InterpreterFrameOffsets, PyDebugOffsets,
    ThreadStateOffsets, PY_TAG_BITS,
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

#[derive(Debug, Clone, Copy)]
struct FrameNamespaceLayout {
    size: usize,
    executable: usize,
    previous: usize,
    instr_ptr: usize,
    localsplus: usize,
    owner: usize,
    stackpointer: Option<usize>,
    tlbc_index: Option<usize>,
    f_globals: usize,
    f_locals: usize,
}

#[derive(Debug, Clone, Copy)]
struct FrameNamespaceOffsets {
    f_globals: usize,
    f_locals: usize,
}

// Each `FramePrefix` mirrors CPython's `_PyInterpreterFrame` field-for-field so
// `offset_of!`/`size_of!` reproduce the real layout. Only the fields the macro
// names are read; the rest (`stacktop`, `return_offset`, `f_funcobj`, etc.) are
// present solely to position the fields that follow them, matching the C types
// and widths so the computed offsets line up.
mod cpython_frame_prefixes {
    use super::FrameNamespaceLayout;

    macro_rules! frame_namespace_layout {
        ($prefix:ty, executable: $executable:ident, instr_ptr: $instr_ptr:ident $(, stackpointer: $stackpointer:ident)? $(, tlbc_index: $tlbc_index:ident)?) => {
            FrameNamespaceLayout {
                size: std::mem::size_of::<$prefix>(),
                executable: std::mem::offset_of!($prefix, $executable),
                previous: std::mem::offset_of!($prefix, previous),
                instr_ptr: std::mem::offset_of!($prefix, $instr_ptr),
                localsplus: std::mem::offset_of!($prefix, localsplus),
                owner: std::mem::offset_of!($prefix, owner),
                stackpointer: frame_namespace_layout!(@optional $prefix $(, $stackpointer)?),
                tlbc_index: frame_namespace_layout!(@optional $prefix $(, $tlbc_index)?),
                f_globals: std::mem::offset_of!($prefix, f_globals),
                f_locals: std::mem::offset_of!($prefix, f_locals),
            }
        };
        (@optional $prefix:ty) => {
            None
        };
        (@optional $prefix:ty, $field:ident) => {
            Some(std::mem::offset_of!($prefix, $field))
        };
    }

    // CPython 3.12's patched debug-offset fork uses the 3.12 frame layout from
    // Include/internal/pycore_frame.h. The debug-offset field named "executable"
    // points at this layout's f_code.
    pub(super) mod py312 {
        use super::FrameNamespaceLayout;

        #[repr(C)]
        struct FramePrefix {
            f_code: usize,
            previous: usize,
            f_funcobj: usize,
            f_globals: usize,
            f_builtins: usize,
            f_locals: usize,
            frame_obj: usize,
            prev_instr: usize,
            stacktop: i32,
            return_offset: u16,
            owner: i8,
            localsplus: [usize; 1],
        }

        pub(in super::super) fn layout() -> FrameNamespaceLayout {
            frame_namespace_layout!(FramePrefix, executable: f_code, instr_ptr: prev_instr)
        }
    }

    // CPython 3.13 changed f_code to f_executable and prev_instr to instr_ptr,
    // but still used raw PyObject* localsplus slots.
    pub(super) mod py313 {
        use super::FrameNamespaceLayout;

        #[repr(C)]
        struct FramePrefix {
            f_executable: usize,
            previous: usize,
            f_funcobj: usize,
            f_globals: usize,
            f_builtins: usize,
            f_locals: usize,
            frame_obj: usize,
            instr_ptr: usize,
            stacktop: i32,
            return_offset: u16,
            owner: i8,
            localsplus: [usize; 1],
        }

        pub(in super::super) fn layout() -> FrameNamespaceLayout {
            frame_namespace_layout!(FramePrefix, executable: f_executable, instr_ptr: instr_ptr)
        }
    }

    // CPython 3.14 through current 3.16 use _PyStackRef value slots plus an
    // explicit stackpointer. GIL and free-threaded builds differ in the scalar
    // tail after stackpointer, so keep separate structs and validate the
    // exported offsets against the exact build shape.
    pub(super) mod py314 {
        use super::FrameNamespaceLayout;

        #[repr(C)]
        struct GilFramePrefix {
            f_executable: usize,
            previous: usize,
            f_funcobj: usize,
            f_globals: usize,
            f_builtins: usize,
            f_locals: usize,
            frame_obj: usize,
            instr_ptr: usize,
            stackpointer: usize,
            return_offset: u16,
            owner: i8,
            visited: u8,
            localsplus: [usize; 1],
        }

        #[repr(C)]
        struct FreeThreadedFramePrefix {
            f_executable: usize,
            previous: usize,
            f_funcobj: usize,
            f_globals: usize,
            f_builtins: usize,
            f_locals: usize,
            frame_obj: usize,
            instr_ptr: usize,
            stackpointer: usize,
            tlbc_index: i32,
            return_offset: u16,
            owner: i8,
            visited: u8,
            localsplus: [usize; 1],
        }

        pub(in super::super) fn gil_layout() -> FrameNamespaceLayout {
            frame_namespace_layout!(
                GilFramePrefix,
                executable: f_executable,
                instr_ptr: instr_ptr,
                stackpointer: stackpointer
            )
        }

        pub(in super::super) fn free_threaded_layout() -> FrameNamespaceLayout {
            frame_namespace_layout!(
                FreeThreadedFramePrefix,
                executable: f_executable,
                instr_ptr: instr_ptr,
                stackpointer: stackpointer,
                tlbc_index: tlbc_index
            )
        }
    }
}

impl FrameNamespaceLayout {
    #[must_use]
    fn from_debug_offsets(debug_offsets: &PyDebugOffsets) -> Option<Self> {
        match debug_offsets.minor_version() {
            12 => Some(Self::py312()),
            13 => Some(Self::py313()),
            14..=16 => Some(if debug_offsets.free_threaded != 0 {
                Self::py314_free_threaded()
            } else {
                Self::py314_gil()
            }),
            _ => None,
        }
    }

    fn py312() -> Self {
        cpython_frame_prefixes::py312::layout()
    }

    fn py313() -> Self {
        cpython_frame_prefixes::py313::layout()
    }

    fn py314_gil() -> Self {
        cpython_frame_prefixes::py314::gil_layout()
    }

    fn py314_free_threaded() -> Self {
        cpython_frame_prefixes::py314::free_threaded_layout()
    }

    fn matches_debug_offsets(self, offsets: InterpreterFrameOffsets) -> bool {
        offsets.size as usize == self.size
            && offsets.executable as usize == self.executable
            && offsets.previous as usize == self.previous
            && offsets.instr_ptr as usize == self.instr_ptr
            && offsets.localsplus as usize == self.localsplus
            && offsets.owner as usize == self.owner
            && Self::optional_offset_matches(offsets.stackpointer, self.stackpointer)
            && Self::optional_offset_matches(offsets.tlbc_index, self.tlbc_index)
    }

    fn optional_offset_matches(actual: u64, expected: Option<usize>) -> bool {
        match expected {
            Some(expected) => actual as usize == expected,
            None => actual == 0,
        }
    }
}

/// A frame's `f_locals` mapping - the locals store used by frames that have
/// no fast-local store (module bodies, `exec`).
/// `is_globals` records whether that mapping is also the frame's `f_globals`.
/// CPython aliases the two (`f_locals is f_globals`) for `<module>`/`exec`
/// frames.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LocalsMapping {
    pub addr: RemoteAddress,
    pub is_globals: bool,
}

/// Read a pointer-sized member at `offset` within `buffer`, treating a zero
/// offset (field absent from the debug-offset table) or an out-of-bounds field
/// as a null pointer.
#[inline]
#[must_use]
fn read_optional_member_ptr(buffer: &[u8], offset: usize) -> RemoteAddress {
    if offset == 0 || !member_fits_in_buffer(offset, std::mem::size_of::<usize>(), buffer.len()) {
        return RemoteAddress::NULL;
    }
    RemoteAddress::new(get_member_usize(buffer, offset))
}

#[inline]
#[must_use]
fn member_fits_in_buffer(offset: usize, width: usize, buffer_len: usize) -> bool {
    offset
        .checked_add(width)
        .is_some_and(|end| end <= buffer_len)
}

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
        Ok(Self::from_buffer(buffer, debug_offsets))
    }

    fn from_buffer(buffer: [u8; SIZEOF_INTERP_FRAME], debug_offsets: &PyDebugOffsets) -> Self {
        Self {
            buffer,
            offsets: debug_offsets.interpreter_frame,
        }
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
        read_optional_member_ptr(&self.buffer, self.offsets.localsplus as usize)
            .clear_low_bits(PY_TAG_BITS)
    }

    /// Resolve the locals mapping a fast-local-less frame falls back to.
    ///
    /// Returns `None` when the frame exposes no usable locals mapping: either
    /// the namespace prefix could not be validated or `f_locals` is null.
    #[must_use]
    pub(crate) fn locals_mapping(&self, debug_offsets: &PyDebugOffsets) -> Option<LocalsMapping> {
        let namespace = self.namespace_offsets(debug_offsets)?;
        let f_locals_addr = self.namespace_pointer(namespace.f_locals)?;
        if f_locals_addr.is_null() {
            return None;
        }
        Some(LocalsMapping {
            addr: f_locals_addr,
            is_globals: self.namespace_pointer(namespace.f_globals) == Some(f_locals_addr),
        })
    }

    /// Return version-specific namespace field offsets.
    ///
    /// `_Py_DebugOffsets` does not export `f_globals`/`f_locals`, so those two
    /// offsets come from the CPython frame struct for the exact runtime family.
    /// The fields CPython does export must still match that struct before we
    /// read the derived namespace pointers.
    #[must_use]
    fn namespace_offsets(&self, debug_offsets: &PyDebugOffsets) -> Option<FrameNamespaceOffsets> {
        let ptr_size = std::mem::size_of::<usize>();
        let layout = FrameNamespaceLayout::from_debug_offsets(debug_offsets)?;
        if !layout.matches_debug_offsets(self.offsets) {
            return None;
        }

        if !member_fits_in_buffer(layout.f_globals, ptr_size, self.buffer.len())
            || !member_fits_in_buffer(layout.f_locals, ptr_size, self.buffer.len())
        {
            return None;
        }

        Some(FrameNamespaceOffsets {
            f_globals: layout.f_globals,
            f_locals: layout.f_locals,
        })
    }

    #[inline]
    #[must_use]
    fn namespace_pointer(&self, offset: usize) -> Option<RemoteAddress> {
        let ptr_size = std::mem::size_of::<usize>();
        if !member_fits_in_buffer(offset, ptr_size, self.buffer.len()) {
            return None;
        }

        Some(RemoteAddress::new(get_member_usize(&self.buffer, offset)))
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
        self.optional_pointer_field(self.offsets.localsplusnames)
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub fn localspluskinds(&self) -> RemoteAddress {
        self.optional_pointer_field(self.offsets.localspluskinds)
    }

    #[inline]
    fn optional_pointer_field(&self, offset: u64) -> RemoteAddress {
        read_optional_member_ptr(&self.buffer, offset as usize)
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

    fn version(major: u64, minor: u64) -> u64 {
        (major << 24) | (minor << 16)
    }

    fn debug_offsets_for_frame(
        minor: u64,
        free_threaded: bool,
        interpreter_frame: InterpreterFrameOffsets,
    ) -> PyDebugOffsets {
        PyDebugOffsets {
            version: version(3, minor),
            free_threaded: if free_threaded { 1 } else { 0 },
            interpreter_frame,
            ..PyDebugOffsets::default()
        }
    }

    fn offsets_from_layout(layout: FrameNamespaceLayout) -> InterpreterFrameOffsets {
        InterpreterFrameOffsets {
            size: layout.size as u64,
            previous: layout.previous as u64,
            executable: layout.executable as u64,
            instr_ptr: layout.instr_ptr as u64,
            localsplus: layout.localsplus as u64,
            owner: layout.owner as u64,
            stackpointer: layout.stackpointer.unwrap_or(0) as u64,
            tlbc_index: layout.tlbc_index.unwrap_or(0) as u64,
        }
    }

    fn assert_namespace_layout(minor: u64, free_threaded: bool, layout: FrameNamespaceLayout) {
        let debug_offsets =
            debug_offsets_for_frame(minor, free_threaded, offsets_from_layout(layout));
        let frame = RemoteInterpreterFrame::from_buffer([0; SIZEOF_INTERP_FRAME], &debug_offsets);
        let namespace = frame
            .namespace_offsets(&debug_offsets)
            .expect("layout should match debug offsets");

        assert_eq!(namespace.f_globals, layout.f_globals);
        assert_eq!(namespace.f_locals, layout.f_locals);
    }

    #[test]
    fn frame_namespace_layout_handles_312_prefix() {
        assert_namespace_layout(12, false, FrameNamespaceLayout::py312());
    }

    #[test]
    fn frame_namespace_layout_handles_313_prefix() {
        assert_namespace_layout(13, false, FrameNamespaceLayout::py313());
    }

    #[test]
    fn frame_namespace_layout_handles_314_gil_prefix() {
        assert_namespace_layout(14, false, FrameNamespaceLayout::py314_gil());
    }

    #[test]
    fn frame_namespace_layout_handles_314_free_threaded_prefix() {
        assert_namespace_layout(14, true, FrameNamespaceLayout::py314_free_threaded());
    }

    #[test]
    fn frame_namespace_layout_handles_315_and_316_prefixes() {
        assert_namespace_layout(15, false, FrameNamespaceLayout::py314_gil());
        assert_namespace_layout(15, true, FrameNamespaceLayout::py314_free_threaded());
        assert_namespace_layout(16, false, FrameNamespaceLayout::py314_gil());
        assert_namespace_layout(16, true, FrameNamespaceLayout::py314_free_threaded());
    }

    #[test]
    fn frame_namespace_layout_rejects_offsets_from_wrong_version_family() {
        let debug_offsets = debug_offsets_for_frame(
            13,
            false,
            offsets_from_layout(FrameNamespaceLayout::py314_gil()),
        );
        let frame = RemoteInterpreterFrame::from_buffer([0; SIZEOF_INTERP_FRAME], &debug_offsets);

        assert!(frame.namespace_offsets(&debug_offsets).is_none());
    }

    #[test]
    fn frame_namespace_layout_rejects_non_cpython_313_prefix_shape() {
        let debug_offsets = debug_offsets_for_frame(
            13,
            false,
            InterpreterFrameOffsets {
                size: 72,
                previous: 0,
                executable: 8,
                instr_ptr: 16,
                localsplus: 48,
                owner: 46,
                stackpointer: 40,
                tlbc_index: 0,
            },
        );
        let frame = RemoteInterpreterFrame::from_buffer([0; SIZEOF_INTERP_FRAME], &debug_offsets);

        assert!(frame.namespace_offsets(&debug_offsets).is_none());
    }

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
            RemoteThreadState::read_spec(&debug_offsets).byte_len(),
            700 + 24 + std::mem::size_of::<usize>()
        );
    }

    #[test]
    fn thread_state_read_size_clamps_to_local_buffer_size() {
        let mut debug_offsets = PyDebugOffsets::default();
        debug_offsets.thread_state.size = (SIZEOF_THREAD_STATE * 2) as u64;
        debug_offsets.thread_state.last_profiled_frame = SIZEOF_THREAD_STATE as u64 + 128;

        assert_eq!(
            RemoteThreadState::read_spec(&debug_offsets).byte_len(),
            SIZEOF_THREAD_STATE
        );
    }
}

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
    SIZEOF_BYTES_OBJ, SIZEOF_CODE_OBJ, SIZEOF_INTERP_FRAME, SIZEOF_THREAD_STATE,
};
use crate::offsets::{
    BytesObjectOffsets, CodeObjectOffsets, InterpreterFrameOffsets, PyDebugOffsets,
    ThreadStateOffsets, PY_TAG_BITS,
};
use crate::types::address::{
    CodeObjectAddr, FrameAddr, InterpreterStateAddr, PythonThreadId, ThreadStateAddr,
};
use chronon_process::{
    Error, ErrorContext, NativeThreadId, ProcessMemory, RemoteAddress, Result, StructOffset,
};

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

/// Typed wrapper for reading _`PyInterpreterFrame` from remote memory.
///
/// Holds a stack-allocated buffer and provides typed accessors for frame fields.
/// Uses runtime offsets from `PyDebugOffsets`.
pub struct RemoteInterpreterFrame {
    buffer: [u8; SIZEOF_INTERP_FRAME],
    offsets: InterpreterFrameOffsets,
}

impl_remote_read!(
    pub,
    RemoteInterpreterFrame,
    SIZEOF_INTERP_FRAME,
    interpreter_frame,
    "interpreter frame",
    FrameAddr
);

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

    // CPython 3.14 and 3.15 use _PyStackRef value slots plus an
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
            14..=15 => Some(if debug_offsets.free_threaded != 0 {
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

    fn matches_debug_offsets(&self, offsets: InterpreterFrameOffsets) -> bool {
        offsets.size.as_usize() == self.size
            && offsets.executable.as_usize() == self.executable
            && offsets.previous.as_usize() == self.previous
            && offsets.instr_ptr.as_usize() == self.instr_ptr
            && offsets.localsplus.as_usize() == self.localsplus
            && offsets.owner.as_usize() == self.owner
            && Self::optional_offset_matches(offsets.stackpointer, self.stackpointer)
            && Self::optional_offset_matches(offsets.tlbc_index, self.tlbc_index)
    }

    fn optional_offset_matches(actual: Option<StructOffset>, expected: Option<usize>) -> bool {
        actual.map(StructOffset::as_usize) == expected
    }
}

/// A frame's `f_locals` mapping - the locals store used by frames that have
/// no fast-local store (module bodies, `exec`).
/// `is_globals` records whether that mapping is also the frame's `f_globals`.
/// CPython aliases the two (`f_locals is f_globals`) for `<module>`/`exec`
/// frames.
pub(super) struct LocalsMapping {
    pub(super) addr: RemoteAddress,
    pub(super) is_globals: bool,
}

/// Read a pointer-sized member at `offset` within `buffer`, treating a zero
/// offset (field absent from the debug-offset table) or an out-of-bounds field
/// as a null pointer.
#[inline]
fn read_optional_member_ptr(buffer: &[u8], offset: usize) -> Result<RemoteAddress> {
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

    #[inline]
    #[must_use]
    pub fn from_buffer(buffer: [u8; SIZEOF_INTERP_FRAME], debug_offsets: &PyDebugOffsets) -> Self {
        Self {
            buffer,
            offsets: debug_offsets.interpreter_frame,
        }
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub fn previous(&self) -> Result<FrameAddr> {
        Ok(FrameAddr::new(get_member_usize(
            &self.buffer,
            self.offsets.previous.as_usize(),
        )?))
    }

    /// Python stores tag bits in the lower 2 bits of the executable pointer.
    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub fn executable(&self) -> Result<CodeObjectAddr> {
        let raw = get_member_usize(&self.buffer, self.offsets.executable.as_usize())?;
        Ok(CodeObjectAddr::new(raw).clear_low_bits(PY_TAG_BITS))
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub fn instr_ptr(&self) -> Result<RemoteAddress> {
        Ok(RemoteAddress::new(get_member_usize(
            &self.buffer,
            self.offsets.instr_ptr.as_usize(),
        )?))
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub fn owner(&self) -> Result<u8> {
        Ok(get_member_i8(&self.buffer, self.offsets.owner.as_usize())? as u8)
    }

    /// Read `localsplus[0]` (the first local slot) directly from the cached buffer.
    ///
    /// Returns `RemoteAddress::NULL` if the offset is unknown or the slot would
    /// fall outside `SIZEOF_INTERP_FRAME`. Tag bits are stripped so the result
    /// is a clean object pointer (free-threaded `_PyStackRef` compatible).
    #[inline]
    pub fn localsplus0(&self) -> Result<RemoteAddress> {
        Ok(
            read_optional_member_ptr(&self.buffer, self.offsets.localsplus.as_usize())?
                .clear_low_bits(PY_TAG_BITS),
        )
    }

    /// Resolve the locals mapping a fast-local-less frame falls back to.
    ///
    /// Returns `None` when the frame exposes no usable locals mapping: either
    /// the namespace prefix could not be validated or `f_locals` is null.
    pub(super) fn locals_mapping(
        &self,
        debug_offsets: &PyDebugOffsets,
    ) -> Result<Option<LocalsMapping>> {
        let Some(namespace) = self.namespace_offsets(debug_offsets) else {
            return Ok(None);
        };
        let Some(f_locals_addr) = self.namespace_pointer(namespace.f_locals)? else {
            return Ok(None);
        };
        if f_locals_addr.is_null() {
            return Ok(None);
        }
        Ok(Some(LocalsMapping {
            addr: f_locals_addr,
            is_globals: self.namespace_pointer(namespace.f_globals)? == Some(f_locals_addr),
        }))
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
    fn namespace_pointer(&self, offset: usize) -> Result<Option<RemoteAddress>> {
        let ptr_size = std::mem::size_of::<usize>();
        if !member_fits_in_buffer(offset, ptr_size, self.buffer.len()) {
            return Ok(None);
        }

        Ok(Some(RemoteAddress::new(get_member_usize(
            &self.buffer,
            offset,
        )?)))
    }

    /// Only valid for free-threaded (GIL-disabled) Python builds.
    /// Returns 0 for non-free-threaded builds or if `tlbc_index` offset is not set.
    #[inline]
    pub(crate) fn tlbc_index(&self) -> Result<i32> {
        self.offsets.tlbc_index.map_or(Ok(0), |offset| {
            get_member_i32(&self.buffer, offset.as_usize())
        })
    }
}

/// Typed wrapper for reading `PyThreadState` from remote memory.
pub struct RemoteThreadState {
    buffer: [u8; SIZEOF_THREAD_STATE],
    offsets: ThreadStateOffsets,
    exc_state_exc_value_offset: Option<StructOffset>,
}

/// Cached description of the `PyThreadState` bytes Chronon needs to read.
///
/// CPython exposes the full structure size, but stack sampling only touches a
/// fixed subset of fields. Build this once from `PyDebugOffsets` and reuse it
/// on the hot path to avoid recalculating the minimal read length.
#[derive(Clone, Copy)]
pub struct RemoteThreadStateReadSpec {
    read_len: usize,
    offsets: ThreadStateOffsets,
    exc_state_exc_value_offset: Option<StructOffset>,
}

fn required_thread_state_bytes(
    debug_offsets: &PyDebugOffsets,
    exc_state_exc_value_offset: Option<StructOffset>,
) -> Result<usize> {
    let offsets = debug_offsets.thread_state;
    let mut read_size = RemoteStructReadSize::new(Some(offsets.size), SIZEOF_THREAD_STATE);

    read_size
        .include::<isize>(offsets.native_thread_id)
        .include::<isize>(offsets.thread_id)
        .include::<usize>(offsets.interp)
        .include::<usize>(offsets.current_frame)
        .include::<usize>(offsets.next)
        .include_optional_offset::<usize>(offsets.base_frame)
        .include_optional_offset::<usize>(offsets.last_profiled_frame)
        .include_optional_offset::<usize>(offsets.last_profiled_frame_seq)
        .include_optional_offset::<i32>(offsets.holds_gil)
        .include_optional_offset::<i32>(offsets.gil_requested)
        .include_optional_offset::<usize>(offsets.gc_frame)
        .include_optional_offset::<usize>(offsets.current_exception)
        .include_optional_offset::<u32>(offsets.status)
        .include_optional_offset::<usize>(exc_state_exc_value_offset);

    read_size.finish()
}

impl RemoteThreadState {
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
        RemoteThreadStateReadSpec::new(debug_offsets)?.read(handle, address)
    }
}

impl RemoteThreadStateReadSpec {
    #[inline]
    pub fn new(debug_offsets: &PyDebugOffsets) -> Result<Self> {
        let exc_state_exc_value_offset = debug_offsets
            .thread_state
            .exc_state
            .zip(debug_offsets.err_stackitem)
            .map(|(exc_state, err_stackitem)| {
                exc_state
                    .as_usize()
                    .checked_add(err_stackitem.exc_value.as_usize())
                    .map(StructOffset::new)
                    .ok_or(Error::IntegerOverflow("exception state value offset"))
            })
            .transpose()?;
        Ok(Self {
            read_len: required_thread_state_bytes(debug_offsets, exc_state_exc_value_offset)?,
            offsets: debug_offsets.thread_state,
            exc_state_exc_value_offset,
        })
    }

    #[inline]
    #[must_use]
    pub const fn byte_len(self) -> usize {
        self.read_len
    }

    #[inline]
    #[must_use]
    pub fn parse_array(self, buffer: [u8; SIZEOF_THREAD_STATE]) -> RemoteThreadState {
        RemoteThreadState {
            buffer,
            offsets: self.offsets,
            exc_state_exc_value_offset: self.exc_state_exc_value_offset,
        }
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
        Ok(self.parse_array(buffer))
    }
}

impl RemoteThreadState {
    #[inline]
    pub fn native_thread_id(&self) -> Result<Option<NativeThreadId>> {
        let id = get_member_isize(&self.buffer, self.offsets.native_thread_id.as_usize())?;
        if id > 0 {
            let id =
                u64::try_from(id).map_err(|_| Error::InvalidNativeThreadId { tid: id as i128 })?;
            Ok(Some(NativeThreadId::try_from(id)?))
        } else {
            Ok(None)
        }
    }

    #[inline]
    pub fn thread_id(&self) -> Result<PythonThreadId> {
        let id = get_member_isize(&self.buffer, self.offsets.thread_id.as_usize())?;
        let id = u64::try_from(id).map_err(|_| Error::InvalidPythonThreadId { tid: id })?;
        Ok(PythonThreadId::new(id))
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub fn interp(&self) -> Result<InterpreterStateAddr> {
        Ok(InterpreterStateAddr::new(get_member_usize(
            &self.buffer,
            self.offsets.interp.as_usize(),
        )?))
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub fn current_frame(&self) -> Result<FrameAddr> {
        Ok(FrameAddr::new(get_member_usize(
            &self.buffer,
            self.offsets.current_frame.as_usize(),
        )?))
    }

    /// Get the base frame address when the runtime exports its offset.
    ///
    /// Returns NULL when `base_frame` is absent from the wire layout, allowing
    /// callers to skip base-frame validation for those runtimes.
    #[inline]
    pub fn base_frame(&self) -> Result<FrameAddr> {
        self.offsets
            .base_frame
            .map_or(Ok(FrameAddr::NULL), |offset| {
                get_member_usize(&self.buffer, offset.as_usize()).map(FrameAddr::new)
            })
    }

    /// Get the frame-cache marker when the runtime exports its offset.
    #[inline]
    pub fn last_profiled_frame(&self) -> Result<FrameAddr> {
        self.offsets
            .last_profiled_frame
            .map_or(Ok(FrameAddr::NULL), |offset| {
                get_member_usize(&self.buffer, offset.as_usize()).map(FrameAddr::new)
            })
    }

    /// Get the generation paired with the frame-cache marker when exported.
    #[inline]
    pub fn last_profiled_frame_seq(&self) -> Result<Option<usize>> {
        self.offsets
            .last_profiled_frame_seq
            .map(|offset| get_member_usize(&self.buffer, offset.as_usize()))
            .transpose()
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub fn next(&self) -> Result<ThreadStateAddr> {
        Ok(ThreadStateAddr::new(get_member_usize(
            &self.buffer,
            self.offsets.next.as_usize(),
        )?))
    }

    /// Return whether the thread holds the GIL when the runtime exports that field.
    #[inline]
    pub(crate) fn holds_gil(&self) -> Result<Option<bool>> {
        self.offsets
            .holds_gil
            .map(|offset| get_member_i32(&self.buffer, offset.as_usize()).map(|value| value != 0))
            .transpose()
    }

    /// Return whether the thread requested the GIL, or false when unavailable.
    #[inline]
    pub fn gil_requested(&self) -> Result<bool> {
        self.offsets.gil_requested.map_or(Ok(false), |offset| {
            get_member_i32(&self.buffer, offset.as_usize()).map(|value| value != 0)
        })
    }

    /// Get the GC frame address from thread state (3.12 fork only).
    ///
    /// Returns NULL when the offset doesn't exist (upstream Python versions
    /// store gc_frame in `_gc_runtime_state` per-interpreter instead).
    #[inline]
    pub fn gc_frame(&self) -> Result<FrameAddr> {
        self.offsets.gc_frame.map_or(Ok(FrameAddr::NULL), |offset| {
            get_member_usize(&self.buffer, offset.as_usize()).map(FrameAddr::new)
        })
    }

    /// Get the active exception pointer when its offset is available.
    #[inline]
    pub fn current_exception(&self) -> Result<RemoteAddress> {
        self.offsets
            .current_exception
            .map_or(Ok(RemoteAddress::NULL), |offset| {
                get_member_usize(&self.buffer, offset.as_usize()).map(RemoteAddress::new)
            })
    }

    /// Get `exc_state.exc_value` when both component offsets are available.
    #[inline]
    pub fn exc_state_exc_value(&self) -> Result<RemoteAddress> {
        self.exc_state_exc_value_offset
            .map_or(Ok(RemoteAddress::NULL), |offset| {
                get_member_usize(&self.buffer, offset.as_usize()).map(RemoteAddress::new)
            })
    }

    /// Check if thread is "active" (for free-threaded builds).
    /// This replaces `holds_gil()` for free-threaded builds where status is a bitfield.
    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub(crate) fn status_active(&self) -> Result<bool> {
        self.offsets.status.map_or(Ok(false), |offset| {
            get_member_u32(&self.buffer, offset.as_usize()).map(|status| (status >> 4) & 1 != 0)
        })
    }

    /// Clear this thread's frame-cache marker when the runtime exports it.
    ///
    /// # Errors
    /// Returns an error when the marker cannot be written to remote memory.
    pub(super) fn clear_last_profiled_frame<P: ProcessMemory>(
        &self,
        handle: &P,
        address: ThreadStateAddr,
    ) -> Result<()> {
        let Some(offset) = self.offsets.last_profiled_frame else {
            return Ok(());
        };
        let marker_address = crate::types::checked_remote_offset(address.as_remote(), offset)?;
        handle
            .write(marker_address, &0_usize.to_ne_bytes())
            .with_context(|| {
                format!(
                    "failed to clear last-profiled frame at thread state 0x{:x}",
                    address.as_usize()
                )
            })
    }
}

/// Failure while reading a thread-local bytecode array from `PyCodeObject`.
#[derive(Debug, thiserror::Error)]
pub enum TlbcArrayError {
    /// The runtime does not expose `co_tlbc`, or its array pointer is NULL.
    #[error("TLBC array is unavailable")]
    Unavailable,
    /// The remote array length is non-positive, excessive, or overflows locally.
    #[error("invalid TLBC array size")]
    InvalidSize,
    /// A remote memory read failed.
    #[error("failed to read TLBC array")]
    Read(#[source] Error),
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
    pub fn qualname(&self) -> Result<RemoteAddress> {
        Ok(RemoteAddress::new(get_member_usize(
            &self.buffer,
            self.offsets.qualname.as_usize(),
        )?))
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub fn filename(&self) -> Result<RemoteAddress> {
        Ok(RemoteAddress::new(get_member_usize(
            &self.buffer,
            self.offsets.filename.as_usize(),
        )?))
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub fn linetable(&self) -> Result<RemoteAddress> {
        Ok(RemoteAddress::new(get_member_usize(
            &self.buffer,
            self.offsets.linetable.as_usize(),
        )?))
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub fn firstlineno(&self) -> Result<i32> {
        get_member_i32(&self.buffer, self.offsets.firstlineno.as_usize())
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub(super) fn argcount(&self) -> Result<i32> {
        get_member_i32(&self.buffer, self.offsets.argcount.as_usize())
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub(super) fn localsplusnames(&self) -> Result<RemoteAddress> {
        self.optional_pointer_field(self.offsets.localsplusnames)
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub(super) fn localspluskinds(&self) -> Result<RemoteAddress> {
        self.optional_pointer_field(self.offsets.localspluskinds)
    }

    #[inline]
    fn optional_pointer_field(&self, offset: StructOffset) -> Result<RemoteAddress> {
        read_optional_member_ptr(&self.buffer, offset.as_usize())
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub fn addr_code_adaptive(&self) -> Result<RemoteAddress> {
        self.address
            .as_remote()
            .checked_offset(self.offsets.co_code_adaptive)
            .ok_or_else(|| Error::InvalidData("code adaptive address overflow".to_string()))
    }

    /// Read the runtime-owned array of thread-local bytecode pointers.
    ///
    /// # Errors
    /// Returns an error when `co_tlbc` is unavailable, its length is invalid,
    /// or the remote array cannot be read.
    pub fn read_tlbc_array<P: ProcessMemory>(
        &self,
        handle: &P,
        max_entries: usize,
    ) -> std::result::Result<Vec<RemoteAddress>, TlbcArrayError> {
        let field_address = match self.offsets.co_tlbc {
            Some(offset) => crate::types::checked_remote_offset(self.address.as_remote(), offset)
                .map_err(TlbcArrayError::Read)?,
            None => RemoteAddress::NULL,
        };
        if field_address.is_null() {
            return Err(TlbcArrayError::Unavailable);
        }
        let array_address = handle
            .read_ptr(field_address)
            .map_err(TlbcArrayError::Read)?;
        if array_address.is_null() {
            return Err(TlbcArrayError::Unavailable);
        }

        let size = handle
            .read_value::<isize>(array_address)
            .map_err(TlbcArrayError::Read)?;
        if size <= 0 || size as usize > max_entries {
            return Err(TlbcArrayError::InvalidSize);
        }
        let entries = size as usize;
        let ptr_size = std::mem::size_of::<usize>();
        let bytes = entries
            .checked_mul(ptr_size)
            .ok_or(TlbcArrayError::InvalidSize)?;
        let entries_address =
            crate::types::checked_remote_add(array_address, std::mem::size_of::<isize>())
                .map_err(TlbcArrayError::Read)?;
        let data = handle
            .read_memory(entries_address, bytes)
            .map_err(TlbcArrayError::Read)?;

        Ok(data
            .chunks_exact(ptr_size)
            .map(|entry| {
                let mut bytes = [0; std::mem::size_of::<usize>()];
                bytes.copy_from_slice(entry);
                RemoteAddress::new(usize::from_ne_bytes(bytes))
            })
            .collect())
    }
}

/// Typed wrapper for reading `PyBytesObject` from remote memory.
pub(super) struct RemoteBytesObject {
    buffer: [u8; SIZEOF_BYTES_OBJ],
    offsets: BytesObjectOffsets,
}

impl_remote_read!(
    pub(super),
    RemoteBytesObject,
    SIZEOF_BYTES_OBJ,
    bytes_object,
    "PyBytesObject"
);

impl RemoteBytesObject {
    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    pub(super) fn ob_size(&self) -> Result<isize> {
        get_member_isize(&self.buffer, self.offsets.ob_size.as_usize())
    }

    // CPython offset values fit in usize on 64-bit platforms
    #[inline]
    #[must_use]
    pub(super) const fn ob_sval_offset(&self) -> usize {
        self.offsets.ob_sval.as_usize()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronon_test_support::MockProcess;

    fn version(major: u64, minor: u64) -> u64 {
        (major << 24) | (minor << 16)
    }

    fn debug_offsets_for_frame(
        minor: u64,
        free_threaded: bool,
        interpreter_frame: InterpreterFrameOffsets,
    ) -> PyDebugOffsets {
        let mut offsets = crate::offsets::test_offsets();
        offsets.version = version(3, minor);
        offsets.free_threaded = if free_threaded { 1 } else { 0 };
        offsets.interpreter_frame = interpreter_frame;
        offsets
    }

    fn offsets_from_layout(layout: &FrameNamespaceLayout) -> InterpreterFrameOffsets {
        InterpreterFrameOffsets {
            size: crate::offsets::RemoteStructSize::from_wire(layout.size as u64)
                .expect("nonzero interpreter-frame test size"),
            previous: StructOffset::new(layout.previous),
            executable: StructOffset::new(layout.executable),
            instr_ptr: StructOffset::new(layout.instr_ptr),
            localsplus: StructOffset::new(layout.localsplus),
            owner: StructOffset::new(layout.owner),
            stackpointer: layout.stackpointer.map(StructOffset::new),
            tlbc_index: layout.tlbc_index.map(StructOffset::new),
        }
    }

    fn tlbc_code_object(
        process: &MockProcess,
        array: Option<&[usize]>,
    ) -> (RemoteCodeObject, MockProcess) {
        let code_address = CodeObjectAddr::new(0x1000);
        let array_address = 0x2000usize;
        let mut offsets = crate::offsets::test_offsets();
        offsets.code_object.co_tlbc = Some(StructOffset::new(16));

        let mut code = [0u8; SIZEOF_CODE_OBJ];
        let pointer = array.map_or(0, |_| array_address);
        code[16..16 + std::mem::size_of::<usize>()].copy_from_slice(&pointer.to_ne_bytes());
        process.set_memory(code_address.as_usize(), &code);

        if let Some(entries) = array {
            let mut bytes =
                Vec::with_capacity(std::mem::size_of::<isize>() + std::mem::size_of_val(entries));
            bytes.extend_from_slice(&(entries.len() as isize).to_ne_bytes());
            for entry in entries {
                bytes.extend_from_slice(&entry.to_ne_bytes());
            }
            process.set_memory(array_address, &bytes);
        }

        let code = RemoteCodeObject::read(process, code_address, &offsets).unwrap();
        (code, process.clone())
    }

    #[test]
    fn reads_thread_local_bytecode_array() {
        let process = MockProcess::new(1);
        let (code, process) = tlbc_code_object(&process, Some(&[0x3000, 0, 0x5000]));

        assert_eq!(
            code.read_tlbc_array(&process, 3).unwrap(),
            [
                RemoteAddress::new(0x3000),
                RemoteAddress::NULL,
                RemoteAddress::new(0x5000),
            ]
        );
    }

    #[test]
    fn rejects_unavailable_or_invalid_thread_local_bytecode_arrays() {
        let process = MockProcess::new(1);
        let (code, process) = tlbc_code_object(&process, None);
        assert!(matches!(
            code.read_tlbc_array(&process, 3),
            Err(TlbcArrayError::Unavailable)
        ));

        let process = MockProcess::new(1);
        let (code, process) = tlbc_code_object(&process, Some(&[0x3000, 0x4000]));
        assert!(matches!(
            code.read_tlbc_array(&process, 1),
            Err(TlbcArrayError::InvalidSize)
        ));
    }

    fn assert_namespace_layout(minor: u64, free_threaded: bool, layout: FrameNamespaceLayout) {
        let debug_offsets =
            debug_offsets_for_frame(minor, free_threaded, offsets_from_layout(&layout));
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
    fn frame_namespace_layout_handles_315_prefixes() {
        assert_namespace_layout(15, false, FrameNamespaceLayout::py314_gil());
        assert_namespace_layout(15, true, FrameNamespaceLayout::py314_free_threaded());
    }

    #[test]
    fn frame_namespace_layout_rejects_316() {
        let debug_offsets = debug_offsets_for_frame(
            16,
            false,
            offsets_from_layout(&FrameNamespaceLayout::py314_gil()),
        );
        let frame = RemoteInterpreterFrame::from_buffer([0; SIZEOF_INTERP_FRAME], &debug_offsets);

        assert!(frame.namespace_offsets(&debug_offsets).is_none());
    }

    #[test]
    fn frame_namespace_layout_rejects_offsets_from_wrong_version_family() {
        let debug_offsets = debug_offsets_for_frame(
            13,
            false,
            offsets_from_layout(&FrameNamespaceLayout::py314_gil()),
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
                size: crate::offsets::RemoteStructSize::from_wire(72)
                    .expect("nonzero interpreter-frame test size"),
                previous: StructOffset::ZERO,
                executable: StructOffset::new(8),
                instr_ptr: StructOffset::new(16),
                localsplus: StructOffset::new(48),
                owner: StructOffset::new(46),
                stackpointer: Some(StructOffset::new(40)),
                tlbc_index: None,
            },
        );
        let frame = RemoteInterpreterFrame::from_buffer([0; SIZEOF_INTERP_FRAME], &debug_offsets);

        assert!(frame.namespace_offsets(&debug_offsets).is_none());
    }

    #[test]
    fn thread_state_read_size_includes_high_optional_fields() -> Result<()> {
        let mut debug_offsets = crate::offsets::test_offsets();
        debug_offsets.thread_state.size =
            crate::offsets::RemoteStructSize::from_wire(SIZEOF_THREAD_STATE as u64)
                .expect("nonzero thread-state test size");
        debug_offsets.thread_state.last_profiled_frame = Some(StructOffset::new(128));
        debug_offsets.thread_state.gc_frame = Some(StructOffset::new(256));
        debug_offsets.thread_state.current_exception = Some(StructOffset::new(384));
        debug_offsets.thread_state.status = Some(StructOffset::new(512));
        debug_offsets.thread_state.exc_state = Some(StructOffset::new(700));
        debug_offsets.err_stackitem = Some(crate::offsets::ErrStackItemOffsets {
            exc_value: StructOffset::new(24),
        });

        assert_eq!(
            RemoteThreadStateReadSpec::new(&debug_offsets)?.byte_len(),
            700 + 24 + std::mem::size_of::<usize>()
        );
        Ok(())
    }

    #[test]
    fn thread_state_read_size_rejects_fields_outside_local_buffer() {
        let mut debug_offsets = crate::offsets::test_offsets();
        debug_offsets.thread_state.size =
            crate::offsets::RemoteStructSize::from_wire((SIZEOF_THREAD_STATE * 2) as u64)
                .expect("nonzero oversized thread-state test size");
        debug_offsets.thread_state.last_profiled_frame =
            Some(StructOffset::new(SIZEOF_THREAD_STATE + 128));

        assert!(RemoteThreadStateReadSpec::new(&debug_offsets).is_err());
    }

    #[test]
    fn thread_state_reads_last_profiled_frame_sequence() -> Result<()> {
        let mut debug_offsets = crate::offsets::test_offsets();
        debug_offsets.thread_state.size =
            crate::offsets::RemoteStructSize::from_wire(SIZEOF_THREAD_STATE as u64)
                .expect("nonzero thread-state test size");
        debug_offsets.thread_state.last_profiled_frame_seq = Some(StructOffset::new(128));
        let mut buffer = [0; SIZEOF_THREAD_STATE];
        buffer[128..128 + std::mem::size_of::<usize>()].copy_from_slice(&73usize.to_ne_bytes());

        let state = RemoteThreadStateReadSpec::new(&debug_offsets)?.parse_array(buffer);
        assert_eq!(state.last_profiled_frame_seq()?, Some(73));
        Ok(())
    }

    #[test]
    fn absent_thread_offsets_do_not_read_the_first_field() -> Result<()> {
        let mut debug_offsets = crate::offsets::test_offsets();
        debug_offsets.thread_state.size =
            crate::offsets::RemoteStructSize::from_wire(SIZEOF_THREAD_STATE as u64)
                .expect("nonzero thread-state test size");
        debug_offsets.thread_state.holds_gil = None;
        debug_offsets.thread_state.last_profiled_frame_seq = None;
        debug_offsets.thread_state.current_exception = None;
        debug_offsets.thread_state.exc_state = None;
        debug_offsets.err_stackitem = None;
        let mut buffer = [0; SIZEOF_THREAD_STATE];
        buffer[..std::mem::size_of::<usize>()].copy_from_slice(&usize::MAX.to_ne_bytes());
        let state = RemoteThreadStateReadSpec::new(&debug_offsets)?.parse_array(buffer);

        assert_eq!(state.holds_gil()?, None);
        assert_eq!(state.last_profiled_frame_seq()?, None);
        assert_eq!(state.current_exception()?, RemoteAddress::NULL);
        assert_eq!(state.exc_state_exc_value()?, RemoteAddress::NULL);
        Ok(())
    }

    #[test]
    fn thread_identifiers_keep_python_and_native_domains_distinct() -> Result<()> {
        let mut debug_offsets = crate::offsets::test_offsets();
        debug_offsets.thread_state.size =
            crate::offsets::RemoteStructSize::from_wire(SIZEOF_THREAD_STATE as u64)
                .expect("nonzero thread-state test size");
        debug_offsets.thread_state.native_thread_id = StructOffset::new(8);
        debug_offsets.thread_state.thread_id = StructOffset::new(16);
        let mut buffer = [0; SIZEOF_THREAD_STATE];
        buffer[8..16].copy_from_slice(&42isize.to_ne_bytes());
        buffer[16..24].copy_from_slice(&99usize.to_ne_bytes());
        let state = RemoteThreadStateReadSpec::new(&debug_offsets)?.parse_array(buffer);

        let native_thread_id = NativeThreadId::try_from(42)?;
        assert_eq!(state.native_thread_id()?, Some(native_thread_id));
        assert_eq!(state.thread_id()?, PythonThreadId::new(99));

        buffer[8..16].copy_from_slice(&(-1isize).to_ne_bytes());
        let state = RemoteThreadStateReadSpec::new(&debug_offsets)?.parse_array(buffer);
        assert_eq!(state.native_thread_id()?, None);
        Ok(())
    }
}

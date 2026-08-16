//! Remote `_PyInterpreterFrame` reading and layout validation.

use super::{member_fits_in_buffer, read_optional_member_ptr};
use crate::buffer::{get_member_i32, get_member_i8, get_member_usize};
use crate::constants::SIZEOF_INTERP_FRAME;
use crate::offsets::{InterpreterFrameOffsets, PyDebugOffsets, PY_TAG_BITS};
use crate::types::address::{CodeObjectAddr, FrameAddr};
use crate::{Error, ErrorContext, Result};
use chronon_process::{ProcessMemory, RemoteAddress, StructOffset};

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

pub(super) struct FrameNamespaceLayout {
    pub(super) size: usize,
    pub(super) executable: usize,
    pub(super) previous: usize,
    pub(super) instr_ptr: usize,
    pub(super) localsplus: usize,
    pub(super) owner: usize,
    pub(super) stackpointer: Option<usize>,
    pub(super) tlbc_index: Option<usize>,
    pub(super) f_globals: usize,
    pub(super) f_locals: usize,
}

pub(super) struct FrameNamespaceOffsets {
    pub(super) f_globals: usize,
    pub(super) f_locals: usize,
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

    pub(super) fn py312() -> Self {
        cpython_frame_prefixes::py312::layout()
    }

    pub(super) fn py313() -> Self {
        cpython_frame_prefixes::py313::layout()
    }

    pub(super) fn py314_gil() -> Self {
        cpython_frame_prefixes::py314::gil_layout()
    }

    pub(super) fn py314_free_threaded() -> Self {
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
pub(in crate::objects) struct LocalsMapping {
    pub(in crate::objects) addr: RemoteAddress,
    pub(in crate::objects) is_globals: bool,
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
    pub(in crate::objects) fn locals_mapping(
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
    pub(super) fn namespace_offsets(
        &self,
        debug_offsets: &PyDebugOffsets,
    ) -> Option<FrameNamespaceOffsets> {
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

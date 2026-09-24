//! Remote `PyThreadState` reading.

use crate::buffer::{
    get_member_i32, get_member_isize, get_member_u32, get_member_usize, RemoteStructReadSize,
};
use crate::constants::SIZEOF_THREAD_STATE;
use crate::offsets::{PyDebugOffsets, ThreadStateOffsets};
use crate::types::address::{FrameAddr, InterpreterStateAddr, PythonThreadId, ThreadStateAddr};
use crate::{Error, ErrorContext, Result};
use chronon_process::{NativeThreadId, ProcessMemory, RemoteAddress, StructOffset};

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
    /// Compute the smallest prefix that contains every sampled field.
    ///
    /// This includes nested `exc_state.exc_value` when both offsets exist.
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
    /// Parse a buffer whose first [`Self::byte_len`] bytes were read from the target.
    pub fn parse_array(self, buffer: [u8; SIZEOF_THREAD_STATE]) -> RemoteThreadState {
        // Callers fill only `read_len`; the unused tail stays zero. All selected
        // offsets were checked against the prefix when the spec was built.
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
        // CPython keeps native_thread_id after unbinding for diagnostics.
        // Detached states (for example a thread in sleep()) still have useful stacks.
        if let Some(offset) = self.offsets.status {
            const UNBOUND: u32 = 1 << 2;
            const CLEARED: u32 = 1 << 6;
            const FINALIZED: u32 = 1 << 7;
            let status = get_member_u32(&self.buffer, offset.as_usize())?;
            if status & (UNBOUND | CLEARED | FINALIZED) != 0 {
                return Ok(None);
            }
        }
        let id = get_member_isize(&self.buffer, self.offsets.native_thread_id.as_usize())?;
        if id > 0 {
            let id = u64::try_from(id).map_err(|_| {
                Error::from(chronon_process::Error::InvalidNativeThreadId { tid: id as i128 })
            })?;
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
    pub(in crate::objects) fn clear_last_profiled_frame<P: ProcessMemory>(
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

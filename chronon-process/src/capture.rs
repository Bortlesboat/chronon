//! Thread capture contracts for native unwinding backends.
//!
//! Implement [`ThreadCapture`] to provide a custom thread state capture
//! backend. The trait produces [`CapturedState`] containing CPU registers
//! and a way to read stack memory, which the DWARF unwinder in
//! `chronon-native-engine` consumes to walk the call stack.

use crate::{CapturedRegs, NativeThreadId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("stack memory is unavailable at 0x{address:x}")]
pub struct StackReadError {
    pub address: u64,
}

/// Identity that ties captured registers and stack memory to the stopped thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapturedThreadIdentity {
    /// Native operating-system thread identifier.
    Native(NativeThreadId),
    /// Controller-scoped Mach thread port name.
    #[cfg(target_os = "macos")]
    MachPort(u32),
}

impl From<NativeThreadId> for CapturedThreadIdentity {
    fn from(thread_id: NativeThreadId) -> Self {
        Self::Native(thread_id)
    }
}

/// Trait for reading thread state for native unwinding.
pub trait ThreadCapture: Send {
    /// Capture thread state for a stopped thread.
    fn capture_inner(&self, tid: NativeThreadId) -> crate::Result<CapturedState>;

    /// Recycle captured state after consumers are done with it.
    ///
    /// Backends that allocate owned capture buffers can override this to keep
    /// those buffers out of the allocator on high-frequency sampling paths.
    fn recycle(&self, _captured: CapturedState) {}

    /// Enumerate thread IDs known to this capture backend.
    ///
    /// Live backends can usually return an empty list and rely on the process
    /// controller or `/proc` instead. Core-file backends should return the
    /// threads captured in the core notes.
    fn thread_ids(&self) -> Vec<NativeThreadId> {
        Vec::new()
    }
}

/// Captured state that works for both live processes and core files.
pub struct CapturedState {
    /// Identity of the thread that was captured.
    pub thread_identity: CapturedThreadIdentity,
    /// Captured CPU registers (IP, SP, BP/FP, etc.)
    pub regs: CapturedRegs,
    /// How to read stack memory during unwinding
    pub stack: StackAccess,
}

/// How to read stack memory during DWARF unwinding.
pub enum StackAccess {
    /// Pre-captured buffer (live processes via ptrace/Mach).
    Buffer {
        /// Stack memory bytes
        data: Vec<u8>,
        /// Base address (stack pointer at capture time)
        base: u64,
    },
    /// Pre-captured buffer whose initialized storage may be larger than the
    /// valid stack snapshot. Bytes beyond `valid_len` must not be read.
    BoundedBuffer {
        /// Stack memory bytes; only the first `valid_len` bytes are valid.
        data: Vec<u8>,
        /// Base address (stack pointer at capture time).
        base: u64,
        /// Number of bytes copied from the target process.
        valid_len: usize,
    },
    /// Pre-captured buffer with on-demand fallback for out-of-range reads.
    BufferedReader {
        /// Stack memory bytes captured at the stack pointer.
        data: Vec<u8>,
        /// Base address (stack pointer at capture time)
        base: u64,
        /// Fallback reader for addresses outside the captured buffer.
        reader: Box<dyn FnMut(u64) -> Option<u64> + Send>,
    },
    /// On-demand reader (core files).
    Reader(Box<dyn FnMut(u64) -> Option<u64> + Send>),
}

/// Try to read a native-endian `u64` from `data` at `addr - base`.
fn read_u64_from_buffer(data: &[u8], base: u64, addr: u64) -> Option<u64> {
    let offset = addr.checked_sub(base)? as usize;
    let end = offset.checked_add(8)?;
    let bytes: [u8; 8] = data.get(offset..end)?.try_into().ok()?;
    Some(u64::from_ne_bytes(bytes))
}

impl StackAccess {
    /// Read a u64 from the stack at the given address.
    pub fn read_u64(&mut self, addr: u64) -> Option<u64> {
        match self {
            StackAccess::Buffer { data, base } => read_u64_from_buffer(data, *base, addr),
            StackAccess::BoundedBuffer {
                data,
                base,
                valid_len,
            } => read_u64_from_buffer(&data[..(*valid_len).min(data.len())], *base, addr),
            StackAccess::BufferedReader { data, base, reader } => {
                read_u64_from_buffer(data, *base, addr).or_else(|| reader(addr))
            }
            StackAccess::Reader(read_fn) => read_fn(addr),
        }
    }

    pub fn as_detailed_read_fn(&mut self) -> impl FnMut(u64) -> Result<u64, StackReadError> + '_ {
        move |address| self.read_u64(address).ok_or(StackReadError { address })
    }
}

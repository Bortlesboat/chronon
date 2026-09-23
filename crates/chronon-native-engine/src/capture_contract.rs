//! Thread capture contracts for native unwinding backends.
//!
//! Implement [`ThreadCapture`] to provide a custom thread state capture
//! backend. The trait produces [`CapturedState`] containing CPU registers
//! and a way to read stack memory, which the DWARF unwinder in
//! `chronon-native-engine` consumes to walk the call stack.

//!
//! # Writing a custom thread capture backend
//!
//! Implement [`ThreadCapture`] to provide thread state (registers
//! + stack memory) for DWARF-based native unwinding:
//!
//! ```rust,no_run
//! use chronon_native_engine::capture_contract::{
//!     CapturedState, CapturedThreadIdentity, StackAccess, ThreadCapture,
//! };
//! use chronon_process::{CapturedRegs, X86_64Regs};
//!
//! struct ReplayCapture {
//!     stack_snapshot: Vec<u8>,
//!     stack_base: u64,
//!     registers: X86_64Regs,
//! }
//!
//! impl ThreadCapture for ReplayCapture {
//!     fn capture_inner(
//!         &self,
//!         identity: CapturedThreadIdentity,
//!     ) -> chronon_process::Result<CapturedState> {
//!         let stack = self.stack_snapshot.clone();
//!         let stack_base = self.stack_base;
//!         let regs = self.registers;
//!         Ok(CapturedState {
//!             regs: CapturedRegs::X86_64(regs),
//!             #[cfg(target_os = "linux")]
//!             syscall: chronon_process::syscall::SyscallCapture::Unavailable,
//!             stack: StackAccess::Reader(Box::new(move |address| {
//!                 let offset = usize::try_from(address.checked_sub(stack_base)?).ok()?;
//!                 let bytes: [u8; 8] = stack.get(offset..offset.checked_add(8)?)?.try_into().ok()?;
//!                 Some(u64::from_ne_bytes(bytes))
//!             })),
//!         })
//!     }
//! }
//! ```

use chronon_process::{CapturedRegs, NativeThreadId};

/// Identity that ties captured registers and stack memory to the stopped thread.
pub enum CapturedThreadIdentity {
    /// Native operating-system thread identifier.
    Native(NativeThreadId),
    /// Controller-scoped Mach thread identity.
    #[cfg(target_os = "macos")]
    MachThread {
        /// Mach thread port owned by the controller.
        port: u32,
        /// Native thread ID used to prevent cache aliasing if a port name is reused.
        thread_id: NativeThreadId,
    },
}

/// Trait for reading thread state for native unwinding.
/// Captures registers and stack access while the identified thread is stopped.
pub trait ThreadCapture: Send {
    /// Capture thread state for a stopped thread.
    /// Captures state from one stop. Registers, syscall data, and stack bytes
    /// must all describe that same stop.
    fn capture_inner(
        &self,
        identity: CapturedThreadIdentity,
    ) -> chronon_process::Result<CapturedState>;

    /// Recycle captured state after consumers are done with it.
    ///
    /// Backends that allocate owned capture buffers can override this to keep
    /// those buffers out of the allocator on high-frequency sampling paths.
    fn recycle(&self, _captured: CapturedState) {}

    /// Discard cached capture resources for threads that are no longer active.
    /// Each item is the Mach thread port paired with its native thread ID.
    #[cfg(target_os = "macos")]
    fn retain_threads(&self, _active: &mut dyn Iterator<Item = (u32, NativeThreadId)>) {}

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
    /// Captured CPU registers (IP, SP, BP/FP, etc.)
    pub regs: CapturedRegs,
    /// Syscall registers captured at the same stop as the stack.
    #[cfg(target_os = "linux")]
    pub syscall: chronon_process::syscall::SyscallCapture,
    /// How to read stack memory during unwinding
    /// Stack-memory access tied to the same stop as `regs`.
    pub stack: StackAccess,
}

/// How to read stack memory during DWARF unwinding.
pub enum StackAccess {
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
    /// Reads one native-endian word, with no partial-read result.
    pub fn read_u64(&mut self, addr: u64) -> Option<u64> {
        match self {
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
}

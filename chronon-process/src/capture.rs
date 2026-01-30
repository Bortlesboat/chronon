//! Thread capture contracts for native unwinding backends.
//!
//! Implement [`ThreadCapture`] to provide a custom thread state capture
//! backend. The trait produces [`CapturedState`] containing CPU registers
//! and a way to read stack memory, which the DWARF unwinder in
//! `chronon-native-engine` consumes to walk the call stack.

use crate::{CapturedRegs, NativeThreadId};

/// Trait for reading thread state for native unwinding.
pub trait ThreadCapture: Send {
    /// Capture thread state for a stopped thread.
    fn capture_inner(&self, tid: NativeThreadId) -> Option<CapturedState>;
}

/// Captured state that works for both live processes and core files.
pub struct CapturedState {
    /// Thread ID that was captured
    pub tid: i32,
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
    /// On-demand reader (core files).
    Reader(Box<dyn FnMut(u64) -> Option<u64> + Send>),
}

impl StackAccess {
    /// Read a u64 from the stack at the given address.
    pub fn read_u64(&mut self, addr: u64) -> Option<u64> {
        match self {
            StackAccess::Buffer { data, base } => {
                // 64-bit platform: u64 address fits in usize
                let offset = addr.checked_sub(*base)? as usize;
                if offset + 8 > data.len() {
                    return None;
                }
                let bytes: [u8; 8] = data[offset..offset + 8].try_into().ok()?;
                Some(u64::from_ne_bytes(bytes))
            }
            StackAccess::Reader(read_fn) => read_fn(addr),
        }
    }

    /// Create a read function closure for use with framehop.
    pub fn as_read_fn(&mut self) -> impl FnMut(u64) -> Result<u64, ()> + '_ {
        move |addr| self.read_u64(addr).ok_or(())
    }
}

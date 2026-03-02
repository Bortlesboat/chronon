//! Ptrace-based register and stack memory reading for native unwinding.
//!
//! This module reads native thread state (registers and stack memory) from
//! already-stopped threads. The captured state is used by framehop for DWARF-based
//! stack unwinding.
//!
//! Thread suspension is handled by `blocking::LinuxThreadStopper`. This module
//! only performs read operations on stopped threads.

use crate::error::{Error, Result};
use crate::CapturedThreadState;
use chronon_process::CapturedRegs;
use chronon_python_engine::constants::DEFAULT_NATIVE_STACK_SIZE;
use nix::sys::ptrace;
use nix::unistd::Pid;
use std::io::IoSliceMut;

/// Ptrace-based thread state reader.
///
/// Reads registers via `PTRACE_GETREGS` and stack memory via `process_vm_readv`
/// from threads that are already stopped.
pub struct PtraceCapture {
    /// Stack capture size in bytes
    stack_size: usize,
}

impl PtraceCapture {
    /// Create a new ptrace capture for the given process.
    #[must_use]
    pub fn new(_pid: i32) -> Self {
        Self {
            stack_size: DEFAULT_NATIVE_STACK_SIZE,
        }
    }

    /// Set the stack capture size.
    #[must_use]
    pub fn with_stack_size(mut self, size: usize) -> Self {
        self.stack_size = size;
        self
    }

    /// Capture thread state from an already-stopped thread.
    ///
    /// Reads registers and stack memory from a thread that has been suspended
    /// via `blocking::LinuxThreadStopper`.
    ///
    /// # Arguments
    ///
    /// * `tid` - Thread ID (must already be stopped via ptrace)
    ///
    /// # Errors
    /// Returns an error if reading registers or stack memory fails.
    #[tracing::instrument(name = "ptrace: capture registers+stack", level = "trace", skip(self))]
    pub fn capture_stopped_thread(&self, tid: i32) -> Result<CapturedThreadState> {
        let nix_tid = Pid::from_raw(tid);
        let regs = Self::get_registers(nix_tid)?;
        let sp = regs.sp();
        let stack_data = self.read_stack_memory(tid, sp)?;

        Ok(CapturedThreadState {
            regs,
            stack_data,
            stack_base: sp,
            tid,
        })
    }

    /// Get registers from a stopped thread via `PTRACE_GETREGS`.
    #[tracing::instrument(name = "ptrace: read registers", level = "trace")]
    fn get_registers(tid: Pid) -> Result<CapturedRegs> {
        let regs = ptrace::getregs(tid).map_err(|e| {
            // Preserve the OS errno so callers can distinguish ESRCH (thread gone)
            // from EPERM (permission denied) and other failures.
            Error::Io(std::io::Error::from(e))
        })?;

        Ok(CapturedRegs::from_ptrace_regs(&regs))
    }

    /// Read stack memory from the target process.
    ///
    /// Uses `process_vm_readv` for efficient remote memory reading.
    #[tracing::instrument(name = "ptrace: read stack memory", level = "trace", skip(self), fields(sp = %format!("0x{:x}", sp)))]
    // 64-bit only target: u64 stack pointer fits in usize
    fn read_stack_memory(&self, tid: i32, sp: u64) -> Result<Vec<u8>> {
        let mut buffer = vec![0u8; self.stack_size];
        let mut local_iov = [IoSliceMut::new(&mut buffer)];
        let remote_iov = [nix::sys::uio::RemoteIoVec {
            base: sp as usize,
            len: self.stack_size,
        }];

        let nix_pid = Pid::from_raw(tid);
        match nix::sys::uio::process_vm_readv(nix_pid, &mut local_iov, &remote_iov) {
            Ok(bytes_read) => {
                buffer.truncate(bytes_read);
                Ok(buffer)
            }
            Err(e) => {
                // Try reading less if we hit unmapped memory
                // This can happen if we're near the end of the stack
                tracing::debug!(
                    name: "Ptrace peek failed",
                    "process_vm_readv failed for tid {} at sp 0x{:x}: {}",
                    tid,
                    sp,
                    e
                );

                // Try reading page by page
                self.read_stack_memory_fallback(tid, sp)
            }
        }
    }

    /// Fallback stack reading that handles partial reads.
    // 64-bit only target: u64 stack pointer fits in usize
    fn read_stack_memory_fallback(&self, tid: i32, sp: u64) -> Result<Vec<u8>> {
        let page_size = 4096usize;
        let mut buffer = Vec::with_capacity(self.stack_size);
        let nix_pid = Pid::from_raw(tid);
        let mut last_error: Option<nix::errno::Errno> = None;

        let mut offset = 0usize;
        while offset < self.stack_size {
            let chunk_size = std::cmp::min(page_size, self.stack_size - offset);
            let mut chunk = vec![0u8; chunk_size];

            let mut local_iov = [IoSliceMut::new(&mut chunk)];
            let remote_iov = [nix::sys::uio::RemoteIoVec {
                base: (sp as usize) + offset,
                len: chunk_size,
            }];

            match nix::sys::uio::process_vm_readv(nix_pid, &mut local_iov, &remote_iov) {
                Ok(bytes_read) if bytes_read > 0 => {
                    buffer.extend_from_slice(&chunk[..bytes_read]);
                    offset += bytes_read;
                }
                Ok(_) => break,
                Err(e) => {
                    last_error = Some(e);
                    break;
                }
            }
        }

        if buffer.is_empty() {
            // Preserve the OS errno when available so callers can distinguish
            // ESRCH (process gone) from EFAULT (bad address) etc.
            let source = match last_error {
                Some(e) => std::io::Error::from(e),
                None => std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "process_vm_readv returned 0 bytes",
                ),
            };
            Err(Error::MemoryRead {
                address: sp as usize,
                size: self.stack_size,
                source,
            })
        } else {
            Ok(buffer)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronon_process::X86_64Regs;

    #[test]
    fn test_captured_thread_state_read_stack() {
        let state = CapturedThreadState {
            regs: CapturedRegs::X86_64(X86_64Regs::new(0x1000, 0x7fff_0000, 0x7fff_0100)),
            stack_data: vec![
                0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, // First u64
                0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, // Second u64
            ],
            stack_base: 0x7fff_0000,
            tid: 1234,
        };

        // Read first u64
        let val = state.read_stack_u64(0x7fff_0000).unwrap();
        assert_eq!(
            val,
            u64::from_ne_bytes([0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08])
        );

        // Read second u64
        let val = state.read_stack_u64(0x7fff_0008).unwrap();
        assert_eq!(
            val,
            u64::from_ne_bytes([0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18])
        );

        // Out of range
        assert!(state.read_stack_u64(0x7fff_0010).is_none());
        assert!(state.read_stack_u64(0x7ffe_ffff).is_none()); // Before stack base
    }
}

//! Mach-based register and stack memory capture for native unwinding on macOS.
//!
//! This module reads native thread state (registers and stack memory) from
//! already-stopped threads using Mach kernel APIs. The captured state is then
//! used by framehop for DWARF-based stack unwinding.
//!
//! Thread suspension is handled by `blocking::ProcessController`. This module
//! only performs read operations on stopped threads.

use super::check_kern_return;
use crate::error::{Error, Result};
use crate::CapturedThreadState;
#[cfg(target_arch = "aarch64")]
use chronon_process::Aarch64Regs;
use chronon_process::CapturedRegs;
#[cfg(target_arch = "x86_64")]
use chronon_process::X86_64Regs;
use chronon_python_engine::constants::DEFAULT_NATIVE_STACK_SIZE;
use mach2::kern_return::KERN_SUCCESS;
use mach2::mach_types::thread_act_t;
use mach2::message::mach_msg_type_number_t;
use mach2::port::mach_port_t;
use mach2::task::task_threads;
use mach2::thread_act::thread_get_state;
use mach2::thread_status::thread_state_t;
use mach2::traps::mach_task_self;
use mach2::vm::{mach_vm_deallocate, mach_vm_read_overwrite};
use mach2::vm_types::{mach_vm_address_t, mach_vm_size_t};
use std::mem;

#[cfg(target_arch = "x86_64")]
use mach2::{structs::x86_thread_state64_t, thread_status::x86_THREAD_STATE64};

#[cfg(target_arch = "aarch64")]
use mach2::{structs::arm_thread_state64_t, thread_status::ARM_THREAD_STATE64};

#[cfg(target_arch = "aarch64")]
use std::sync::OnceLock;

/// Thread act port array type (matches mach2's typedef)
type ThreadActPortArrayT = *mut thread_act_t;

/// Information about a Mach thread.
#[derive(Debug, Clone)]
pub struct MachThreadInfo {
    /// The Mach thread port
    pub thread_act: thread_act_t,
    /// Thread ID (from `thread_identifier_info`)
    pub thread_id: u64,
}

/// Mach-based thread state capturer.
///
/// Handles the Mach dance (suspend, `get_state`, resume) and
/// stack memory reading via `mach_vm_read_overwrite`.
pub struct MachCapture {
    /// Mach task port for the target process
    task: mach_port_t,
    /// Stack capture size in bytes
    stack_size: usize,
}

impl MachCapture {
    /// Create a new Mach capture for the given task.
    #[must_use]
    pub fn new(task: mach_port_t) -> Self {
        Self {
            task,
            stack_size: DEFAULT_NATIVE_STACK_SIZE,
        }
    }

    /// Set the stack capture size.
    #[must_use]
    pub fn with_stack_size(mut self, size: usize) -> Self {
        self.stack_size = size;
        self
    }

    /// Get the list of threads in the task.
    ///
    /// # Errors
    /// Returns an error if the Mach `task_threads` call fails.
    #[tracing::instrument(name = "Mach: get thread list", level = "trace", skip(self))]
    pub fn get_thread_list(&self) -> Result<Vec<thread_act_t>> {
        let mut thread_list: ThreadActPortArrayT = std::ptr::null_mut();
        let mut thread_count: mach_msg_type_number_t = 0;

        // SAFETY: task_threads is a Mach kernel call that:
        // - self.task is a valid task port from task_for_pid
        // - thread_list/thread_count are valid output pointers
        // - The kernel allocates the thread array, which we must deallocate
        let kr = unsafe { task_threads(self.task, &raw mut thread_list, &raw mut thread_count) };
        check_kern_return(kr, "task_threads failed")?;

        // SAFETY: task_threads succeeded, so:
        // - thread_list points to a valid kernel-allocated array
        // - thread_count is the exact number of elements
        // - We copy the data before deallocating
        let thread_acts =
            unsafe { std::slice::from_raw_parts(thread_list, thread_count as usize) }.to_owned();

        // SAFETY: Deallocating the kernel-allocated thread array:
        // - mach_task_self() is always valid
        // - thread_list is the pointer returned by task_threads
        // - Size calculation matches what the kernel allocated
        unsafe {
            mach_vm_deallocate(
                mach_task_self(),
                thread_list as usize as mach_vm_address_t,
                (thread_count as usize * mem::size_of::<thread_act_t>()) as mach_vm_size_t,
            );
        }

        Ok(thread_acts)
    }

    /// Capture thread state from an already-stopped thread.
    ///
    /// Reads registers and stack memory from a thread that has been suspended
    /// via `blocking::ProcessController` or `blocking::MacOSSuspension`.
    ///
    /// Callers must ensure the thread is already suspended before invoking this.
    ///
    /// # Errors
    /// Returns an error if reading registers or stack memory fails.
    #[tracing::instrument(name = "Mach: capture registers+stack", level = "trace", skip(self))]
    pub fn capture_stopped_thread_inner(
        &self,
        thread_act: thread_act_t,
    ) -> Result<CapturedThreadState> {
        // 1. Get registers
        let regs = Self::get_registers(thread_act)?;

        // 2. Read stack memory
        let sp = regs.sp();
        let stack_data = self.read_stack_memory(sp)?;

        Ok(CapturedThreadState {
            regs,
            stack_data,
            stack_base: sp,
            // Mach thread_act_t (u32) reinterpreted as i32 thread id
            tid: thread_act as i32,
        })
    }

    /// Get registers from a suspended thread via thread_get_state.
    #[cfg(target_arch = "x86_64")]
    #[tracing::instrument(name = "Mach: read registers", level = "trace")]
    fn get_registers(thread_act: thread_act_t) -> Result<CapturedRegs> {
        // SAFETY: x86_thread_state64_t is a repr(C) struct of primitive types.
        // Zero-initialization is valid, and thread_get_state will overwrite it.
        let mut state: x86_thread_state64_t = unsafe { mem::zeroed() };
        let mut count = x86_thread_state64_t::count();

        // SAFETY: thread_get_state is a Mach kernel call that:
        // - thread_act is a valid thread port from task_threads
        // - x86_THREAD_STATE64 is the correct flavor for x86_64
        // - state is a valid mutable buffer of the correct size
        // - count is initialized to the correct struct size
        let kr = unsafe {
            thread_get_state(
                thread_act,
                x86_THREAD_STATE64,
                &mut state as *mut _ as thread_state_t,
                &mut count,
            )
        };
        check_kern_return(kr, "thread_get_state failed")?;

        Ok(CapturedRegs::X86_64(X86_64Regs::new(
            state.__rip,
            state.__rsp,
            state.__rbp,
        )))
    }

    /// Get registers from a suspended thread via `thread_get_state`.
    #[cfg(target_arch = "aarch64")]
    #[tracing::instrument(name = "Mach: read registers", level = "trace")]
    fn get_registers(thread_act: thread_act_t) -> Result<CapturedRegs> {
        // SAFETY: arm_thread_state64_t is a repr(C) struct of primitive types.
        // Zero-initialization is valid, and thread_get_state will overwrite it.
        let mut state: arm_thread_state64_t = unsafe { mem::zeroed() };
        let mut count = arm_thread_state64_t::count();

        // SAFETY: thread_get_state is a Mach kernel call that:
        // - thread_act is a valid thread port from task_threads
        // - ARM_THREAD_STATE64 is the correct flavor for aarch64
        // - state is a valid mutable buffer of the correct size
        // - count is initialized to the correct struct size
        let kr = unsafe {
            thread_get_state(
                thread_act,
                ARM_THREAD_STATE64,
                &raw mut state as thread_state_t,
                &raw mut count,
            )
        };
        check_kern_return(kr, "thread_get_state failed")?;

        // Strip pointer authentication bits on arm64e
        let mask = get_ptr_auth_mask();

        Ok(CapturedRegs::Aarch64(Aarch64Regs::new(
            state.__pc & mask,
            state.__sp,
            state.__fp,
            state.__lr & mask,
        )))
    }

    /// Read stack memory from the target process.
    ///
    /// Uses `mach_vm_read_overwrite` for efficient remote memory reading.
    #[tracing::instrument(name = "Mach: read stack memory", level = "trace", skip(self), fields(sp = %format!("0x{:x}", sp)))]
    fn read_stack_memory(&self, sp: u64) -> Result<Vec<u8>> {
        let mut buffer = vec![0u8; self.stack_size];
        let mut bytes_read: mach_vm_size_t = 0;

        // SAFETY: mach_vm_read_overwrite is a Mach kernel call that:
        // - self.task is a valid task port from task_for_pid
        // - sp is the stack pointer from the target thread's registers
        // - buffer is a valid mutable buffer of self.stack_size bytes
        // - bytes_read is a valid output pointer
        let kr = unsafe {
            mach_vm_read_overwrite(
                self.task,
                sp as mach_vm_address_t,
                self.stack_size as mach_vm_size_t,
                buffer.as_mut_ptr() as mach_vm_address_t,
                &raw mut bytes_read,
            )
        };

        if kr != KERN_SUCCESS {
            // Try reading less if we hit unmapped memory
            tracing::debug!(
                name: "Mach memory read failed",
                "mach_vm_read_overwrite failed at sp 0x{:x}: kern_return {}",
                sp,
                kr
            );
            return self.read_stack_memory_fallback(sp);
        }

        // 64-bit platform: Mach byte count fits in usize
        buffer.truncate(bytes_read as usize);
        Ok(buffer)
    }

    /// Fallback stack reading that handles partial reads.
    // 64-bit platform: Mach u64 addresses/sizes fit in usize
    fn read_stack_memory_fallback(&self, sp: u64) -> Result<Vec<u8>> {
        let page_size = 4096usize;
        let mut buffer = Vec::with_capacity(self.stack_size);

        let mut offset = 0usize;
        while offset < self.stack_size {
            let chunk_size = std::cmp::min(page_size, self.stack_size - offset);
            let mut chunk = vec![0u8; chunk_size];
            let mut bytes_read: mach_vm_size_t = 0;

            // SAFETY: mach_vm_read_overwrite is a Mach kernel call that:
            // - self.task is a valid task port
            // - sp + offset is within the target's stack region
            // - chunk is a valid mutable buffer of chunk_size bytes
            // - bytes_read is a valid output pointer
            let kr = unsafe {
                mach_vm_read_overwrite(
                    self.task,
                    (sp as usize + offset) as mach_vm_address_t,
                    chunk_size as mach_vm_size_t,
                    chunk.as_mut_ptr() as mach_vm_address_t,
                    &raw mut bytes_read,
                )
            };

            if kr == KERN_SUCCESS && bytes_read > 0 {
                buffer.extend_from_slice(&chunk[..bytes_read as usize]);
                offset += bytes_read as usize;
            } else {
                // Stop reading on any error
                break;
            }
        }

        if buffer.is_empty() {
            Err(Error::MemoryRead {
                address: sp as usize,
                size: self.stack_size,
                source: std::io::Error::other("Failed to read any stack memory"),
            })
        } else {
            Ok(buffer)
        }
    }
}

/// Get the pointer authentication mask for stripping PAC bits on aarch64.
///
/// On Apple Silicon, pointers can have pointer authentication codes (PAC)
/// embedded in the upper bits. These must be stripped before using addresses
/// for unwinding.
#[cfg(target_arch = "aarch64")]
fn get_ptr_auth_mask() -> u64 {
    static PTR_AUTH_MASK: OnceLock<u64> = OnceLock::new();

    *PTR_AUTH_MASK.get_or_init(|| {
        // Try to read machdep.virtual_address_size sysctl
        let addr_bits = get_virtual_address_size().unwrap_or(47);
        u64::MAX >> (64 - addr_bits)
    })
}

/// Read the `machdep.virtual_address_size` sysctl to determine pointer width.
#[cfg(target_arch = "aarch64")]
fn get_virtual_address_size() -> Option<u32> {
    let name = c"machdep.virtual_address_size";
    let mut value: i32 = 0;
    let mut size = std::mem::size_of::<i32>();

    // SAFETY: sysctlbyname is a BSD system call that:
    // - name is a valid null-terminated C string literal
    // - value is a valid mutable i32 buffer
    // - size is initialized to size_of::<i32>() and will be updated
    // - No new value is being set (null_mut, 0)
    let result = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut value).cast::<libc::c_void>(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };

    if result == 0 && value > 0 && value <= 64 {
        let value = value as u32;
        Some(value)
    } else {
        None
    }
}

/// Get thread identifier info for a Mach thread.
///
/// This retrieves the thread ID (tid) that can be matched against
/// Python's `native_thread_id`.
///
/// # Errors
/// Returns an error if the Mach `thread_info` call fails.
#[tracing::instrument(name = "Mach: get thread ID", level = "trace")]
pub fn get_thread_id(thread_act: thread_act_t) -> Result<u64> {
    #[repr(C)]
    #[derive(Default)]
    struct ThreadIdentifierInfo {
        thread_id: u64,
        thread_handle: u64,
        dispatch_qaddr: u64,
    }

    const THREAD_IDENTIFIER_INFO: u32 = 4;
    // Struct size in i32 units fits in u32
    const THREAD_IDENTIFIER_INFO_COUNT: u32 =
        (std::mem::size_of::<ThreadIdentifierInfo>() / std::mem::size_of::<i32>()) as u32;

    let mut info = ThreadIdentifierInfo::default();
    let mut count = THREAD_IDENTIFIER_INFO_COUNT;

    // FFI declaration for thread_info
    extern "C" {
        fn thread_info(
            target_act: thread_act_t,
            flavor: u32,
            thread_info_out: *mut i32,
            thread_info_outCnt: *mut u32,
        ) -> i32;
    }

    // SAFETY: thread_info is a Mach kernel call that:
    // - thread_act is a valid thread port from task_threads
    // - THREAD_IDENTIFIER_INFO is a valid info flavor
    // - info is a valid mutable ThreadIdentifierInfo buffer
    // - count is initialized to the correct struct size in i32 units
    let kr = unsafe {
        thread_info(
            thread_act,
            THREAD_IDENTIFIER_INFO,
            (&raw mut info).cast::<i32>(),
            &raw mut count,
        )
    };
    check_kern_return(kr, "thread_info(THREAD_IDENTIFIER_INFO) failed")?;

    Ok(info.thread_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronon_process::X86_64Regs;

    #[test]
    fn test_captured_thread_state_read_stack() {
        let state = CapturedThreadState {
            regs: CapturedRegs::X86_64(X86_64Regs::new(0x1000, 0x7fff0000, 0x7fff0100)),
            stack_data: vec![
                0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, // First u64
                0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, // Second u64
            ],
            stack_base: 0x7fff0000,
            tid: 1234,
        };

        // Read first u64
        let val = state.read_stack_u64(0x7fff0000).unwrap();
        assert_eq!(
            val,
            u64::from_ne_bytes([0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08])
        );

        // Read second u64
        let val = state.read_stack_u64(0x7fff0008).unwrap();
        assert_eq!(
            val,
            u64::from_ne_bytes([0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18])
        );

        // Out of range
        assert!(state.read_stack_u64(0x7fff0010).is_none());
        assert!(state.read_stack_u64(0x7ffeffff).is_none()); // Before stack base
    }
}

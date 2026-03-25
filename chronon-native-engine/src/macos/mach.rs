//! Mach-based register and stack memory capture for native unwinding on macOS.
//!
//! This module reads native thread state (registers and stack memory) from
//! already-stopped threads using Mach kernel APIs. The captured state is then
//! used by framehop for DWARF-based stack unwinding.
//!
//! Thread suspension is handled by `blocking::ProcessController`. This module
//! only performs read operations on stopped threads.

use super::check_kern_return;
use super::remote_memory::ForeignMemory;
use crate::capture::CapturedThreadState;
use crate::error::{Error, Result};
#[cfg(target_arch = "aarch64")]
use chronon_process::Aarch64Regs;
use chronon_process::CapturedRegs;
#[cfg(target_arch = "x86_64")]
use chronon_process::X86_64Regs;
use chronon_python_engine::constants::DEFAULT_NATIVE_STACK_SIZE;
use mach2::mach_types::thread_act_t;
use mach2::message::mach_msg_type_number_t;
use mach2::port::mach_port_t;
use mach2::task::task_threads;
use mach2::thread_act::thread_get_state;
use mach2::thread_status::thread_state_t;
use mach2::traps::mach_task_self;
use mach2::vm::mach_vm_deallocate;
use mach2::vm_types::{mach_vm_address_t, mach_vm_size_t};
use std::mem;

#[cfg(target_arch = "x86_64")]
use mach2::{structs::x86_thread_state64_t, thread_status::x86_THREAD_STATE64};

#[cfg(target_arch = "aarch64")]
use mach2::{structs::arm_thread_state64_t, thread_status::ARM_THREAD_STATE64};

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
/// stack memory reading via remapped task pages.
pub(crate) struct MachCapture {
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
        self.set_stack_size(size);
        self
    }

    #[must_use]
    pub fn stack_size(&self) -> usize {
        self.stack_size
    }

    pub fn set_stack_size(&mut self, size: usize) {
        self.stack_size = if size == 0 {
            DEFAULT_NATIVE_STACK_SIZE
        } else {
            size
        };
    }

    /// Get the Mach task port.
    #[must_use]
    pub fn task(&self) -> mach_port_t {
        self.task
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

    /// Capture thread state using a caller-provided remapped-memory cache.
    ///
    /// Reusing the same `ForeignMemory` across samples avoids remapping the
    /// same stack pages every time we capture a thread.
    #[tracing::instrument(
        name = "Mach: capture registers+stack (cached memory)",
        level = "trace",
        skip(self, memory)
    )]
    pub(crate) fn capture_stopped_thread_with_memory(
        &self,
        thread_act: thread_act_t,
        memory: &mut ForeignMemory,
    ) -> Result<CapturedThreadState> {
        self.capture_stopped_thread(thread_act, |sp| {
            self.read_stack_memory_with_memory(memory, sp)
        })
    }

    fn capture_stopped_thread<F>(
        &self,
        thread_act: thread_act_t,
        read_stack_memory: F,
    ) -> Result<CapturedThreadState>
    where
        F: FnOnce(u64) -> Result<Vec<u8>>,
    {
        // 1. Get registers
        let regs = Self::get_registers(thread_act)?;

        // 2. Read stack memory
        let sp = regs.sp();
        let stack_data = read_stack_memory(sp)?;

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

        Ok(CapturedRegs::Aarch64(Aarch64Regs::new(
            state.__pc, state.__sp, state.__fp, state.__lr,
        )))
    }

    fn read_stack_memory_with_memory(
        &self,
        memory: &mut ForeignMemory,
        sp: u64,
    ) -> Result<Vec<u8>> {
        memory
            .copy_prefix(sp, self.stack_size)
            .map_err(|source| Error::MemoryRead {
                address: sp as usize,
                size: self.stack_size,
                source: std::io::Error::other(source.to_string()),
            })
    }
}

/// Find the Mach thread port matching the given thread ID.
#[must_use]
pub fn find_thread_act(thread_acts: &[thread_act_t], tid: u64) -> Option<thread_act_t> {
    thread_acts
        .iter()
        .copied()
        .find(|&thread_act| get_thread_id(thread_act).is_ok_and(|id| id == tid))
}

/// Get thread identifier info for a Mach thread.
///
/// This retrieves the thread ID (tid) that can be matched against
/// Python's `native_thread_id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreadIdentifierInfo {
    /// System-wide unique thread identifier.
    pub thread_id: u64,
    /// libproc thread handle used by `proc_pidinfo(PROC_PIDTHREADINFO, ...)`.
    pub thread_handle: u64,
}

/// Get thread identifier info for a Mach thread.
///
/// The returned `thread_id` is the system-wide unique thread ID. The returned
/// `thread_handle` is the libproc handle expected by APIs such as
/// `proc_pidinfo(PROC_PIDTHREADINFO, ...)`.
///
/// # Errors
/// Returns an error if the Mach `thread_info` call fails.
#[tracing::instrument(name = "Mach: get thread identifier", level = "trace")]
pub fn get_thread_identifier(thread_act: thread_act_t) -> Result<ThreadIdentifierInfo> {
    #[repr(C)]
    #[derive(Default)]
    struct RawThreadIdentifierInfo {
        thread_id: u64,
        thread_handle: u64,
        dispatch_qaddr: u64,
    }

    const THREAD_IDENTIFIER_INFO: u32 = 4;
    // Struct size in i32 units fits in u32
    const THREAD_IDENTIFIER_INFO_COUNT: u32 =
        (std::mem::size_of::<RawThreadIdentifierInfo>() / std::mem::size_of::<i32>()) as u32;

    let mut info = RawThreadIdentifierInfo::default();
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
    // - info is a valid mutable RawThreadIdentifierInfo buffer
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

    Ok(ThreadIdentifierInfo {
        thread_id: info.thread_id,
        thread_handle: info.thread_handle,
    })
}

/// Get the system-wide unique thread ID for a Mach thread.
///
/// # Errors
/// Returns an error if the Mach `thread_info` call fails.
#[tracing::instrument(name = "Mach: get thread ID", level = "trace")]
pub fn get_thread_id(thread_act: thread_act_t) -> Result<u64> {
    Ok(get_thread_identifier(thread_act)?.thread_id)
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

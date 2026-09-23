//! Mach-based register and stack memory capture for native unwinding on macOS.
//!
//! This module reads native thread state (registers and stack memory) from
//! already-stopped threads using Mach kernel APIs. The captured state is then
//! used by framehop for DWARF-based stack unwinding.
//!
//! Thread suspension is handled by `chronon-suspend`; this module only reads
//! threads that the caller has already stopped.

use super::check_kern_return;
use super::remote_memory::ForeignMemory;
use crate::error::{Error, Result};
#[cfg(target_arch = "aarch64")]
use chronon_process::Aarch64Regs;
#[cfg(target_arch = "x86_64")]
use chronon_process::X86_64Regs;
use chronon_process::{CapturedRegs, LibprocThreadHandle, NativeThreadId};
use mach2::mach_types::thread_act_t;
use mach2::thread_act::thread_get_state;
use mach2::thread_status::thread_state_t;
use std::mem;

#[cfg(target_arch = "x86_64")]
use mach2::{structs::x86_thread_state64_t, thread_status::x86_THREAD_STATE64};

#[cfg(target_arch = "aarch64")]
use mach2::{structs::arm_thread_state64_t, thread_status::ARM_THREAD_STATE64};

pub(crate) fn capture_stopped_thread(
    stack_size: usize,
    thread_act: thread_act_t,
    memory: &mut ForeignMemory,
    stack_buffer: Vec<u8>,
) -> Result<(CapturedRegs, Vec<u8>)> {
    // Registers and stack bytes must describe the same stop. The caller owns
    // suspension and must keep the thread stopped until capture returns.
    let regs = get_registers(thread_act)?;
    let sp = regs.sp();
    let stack_data = memory
        .copy_prefix_into(sp, stack_size, stack_buffer)
        .map_err(|source| Error::MemoryRead {
            address: sp as usize,
            size: stack_size,
            source: Box::new(source),
        })?;
    Ok((regs, stack_data))
}

/// Get registers from a suspended thread via `thread_get_state`.
#[cfg(target_arch = "x86_64")]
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

    Ok(CapturedRegs::X86_64(X86_64Regs {
        rip: state.__rip,
        rax: state.__rax,
        rbx: state.__rbx,
        rcx: state.__rcx,
        rdx: state.__rdx,
        rsi: state.__rsi,
        rdi: state.__rdi,
        rsp: state.__rsp,
        rbp: state.__rbp,
        r8: state.__r8,
        r9: state.__r9,
        r10: state.__r10,
        r11: state.__r11,
        r12: state.__r12,
        r13: state.__r13,
        r14: state.__r14,
        r15: state.__r15,
    }))
}

/// Get registers from a suspended thread via `thread_get_state`.
#[cfg(target_arch = "aarch64")]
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

/// Find the Mach thread port matching the given thread ID.
/// Ports for which `thread_info` fails are skipped. The first matching
/// system-wide thread ID wins.
#[must_use]
pub fn find_thread_act(thread_acts: &[thread_act_t], tid: NativeThreadId) -> Option<thread_act_t> {
    thread_acts.iter().copied().find(|&thread_act| {
        get_thread_identifier(thread_act).is_ok_and(|info| info.thread_id == tid)
    })
}

/// Get thread identifier info for a Mach thread.
///
/// This retrieves the thread ID (tid) that can be matched against
/// Python's `native_thread_id`.
/// Identifiers used to match one Mach thread across OS interfaces.
pub struct ThreadIdentifierInfo {
    /// System-wide unique thread identifier.
    pub thread_id: NativeThreadId,
    /// libproc thread handle used by `proc_pidinfo(PROC_PIDTHREADINFO, ...)`.
    pub thread_handle: LibprocThreadHandle,
}

/// Get thread identifier info for a Mach thread.
///
/// The returned `thread_id` is the system-wide unique thread ID. The returned
/// `thread_handle` is the libproc handle expected by APIs such as
/// `proc_pidinfo(PROC_PIDTHREADINFO, ...)`.
///
/// # Errors
/// Returns an error if the Mach `thread_info` call fails.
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
        thread_id: NativeThreadId::try_from(info.thread_id)
            .map_err(chronon_process::Error::from)?,
        thread_handle: LibprocThreadHandle::new(info.thread_handle),
    })
}

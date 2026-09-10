use scroll::{Endian, Pread};

use crate::types::address::NativeThreadId;
#[cfg(target_arch = "aarch64")]
use crate::types::registers::Aarch64Regs;
use crate::types::registers::CapturedRegs;
#[cfg(target_arch = "x86_64")]
use crate::types::registers::X86_64Regs;
use crate::{Error, Result};

#[repr(C)]
struct ElfSiginfo {
    signo: i32,
    code: i32,
    errno: i32,
}

#[repr(C)]
struct PrTimeval {
    tv_sec: i64,
    tv_usec: i64,
}

#[cfg(target_arch = "x86_64")]
#[repr(C)]
struct ElfPrstatus {
    pr_info: ElfSiginfo,
    pr_cursig: i16,
    _pad1: [u8; 2],
    pr_sigpend: u64,
    pr_sighold: u64,
    pr_pid: i32,
    pr_ppid: i32,
    pr_pgrp: i32,
    pr_sid: i32,
    pr_utime: PrTimeval,
    pr_stime: PrTimeval,
    pr_cutime: PrTimeval,
    pr_cstime: PrTimeval,
    pr_reg: [u64; 27],
    pr_fpvalid: i32,
}

#[cfg(target_arch = "aarch64")]
#[repr(C)]
struct ElfPrstatus {
    pr_info: ElfSiginfo,
    pr_cursig: i16,
    _pad1: [u8; 2],
    pr_sigpend: u64,
    pr_sighold: u64,
    pr_pid: i32,
    pr_ppid: i32,
    pr_pgrp: i32,
    pr_sid: i32,
    pr_utime: PrTimeval,
    pr_stime: PrTimeval,
    pr_cutime: PrTimeval,
    pr_cstime: PrTimeval,
    pr_reg: [u64; 34],
    pr_fpvalid: i32,
}

const PRSTATUS_PR_PID_OFFSET: usize = std::mem::offset_of!(ElfPrstatus, pr_pid);
const PRSTATUS_PR_REG_OFFSET: usize = std::mem::offset_of!(ElfPrstatus, pr_reg);

#[cfg(target_arch = "x86_64")]
const X86_64_REG_RSP: usize = libc::RSP as usize;

#[cfg(target_arch = "aarch64")]
const AARCH64_REG_FP: usize = 29;
#[cfg(target_arch = "aarch64")]
const AARCH64_REG_LR: usize = 30;
#[cfg(target_arch = "aarch64")]
const AARCH64_REG_SP: usize = 31;
#[cfg(target_arch = "aarch64")]
const AARCH64_REG_PC: usize = 32;

#[cfg(any(target_arch = "aarch64", test))]
pub(super) const ARM_PAC_MASK_SIZE: usize = 2 * std::mem::size_of::<u64>();

/// A native thread ID and register set saved in `NT_PRSTATUS`.
pub struct CoreThreadState {
    /// Native thread ID from the note header.
    pub tid: NativeThreadId,
    /// Architecture-specific register subset used for unwinding.
    pub regs: CapturedRegs,
}

#[cfg(target_arch = "x86_64")]
pub(super) fn parse_prstatus(data: &[u8], endian: Endian) -> Result<CoreThreadState> {
    let min_size = PRSTATUS_PR_REG_OFFSET + (X86_64_REG_RSP + 1) * 8;
    if data.len() < min_size {
        return Err(Error::InvalidData(format!(
            "NT_PRSTATUS too small: {} bytes",
            data.len()
        )));
    }
    let invalid = |source| Error::CoreThreadStateParse { source };
    let tid: i32 = data
        .pread_with(PRSTATUS_PR_PID_OFFSET, endian)
        .map_err(&invalid)?;
    let tid = native_thread_id(tid)?;
    let read_reg = |register: usize| {
        data.pread_with(PRSTATUS_PR_REG_OFFSET + register * 8, endian)
            .map_err(&invalid)
    };
    Ok(CoreThreadState {
        tid,
        regs: CapturedRegs::X86_64(X86_64Regs {
            rip: read_reg(libc::RIP as usize)?,
            rax: read_reg(libc::RAX as usize)?,
            rbx: read_reg(libc::RBX as usize)?,
            rcx: read_reg(libc::RCX as usize)?,
            rdx: read_reg(libc::RDX as usize)?,
            rsi: read_reg(libc::RSI as usize)?,
            rdi: read_reg(libc::RDI as usize)?,
            rsp: read_reg(libc::RSP as usize)?,
            rbp: read_reg(libc::RBP as usize)?,
            r8: read_reg(libc::R8 as usize)?,
            r9: read_reg(libc::R9 as usize)?,
            r10: read_reg(libc::R10 as usize)?,
            r11: read_reg(libc::R11 as usize)?,
            r12: read_reg(libc::R12 as usize)?,
            r13: read_reg(libc::R13 as usize)?,
            r14: read_reg(libc::R14 as usize)?,
            r15: read_reg(libc::R15 as usize)?,
        }),
    })
}

#[cfg(target_arch = "aarch64")]
pub(super) fn parse_prstatus(data: &[u8], endian: Endian) -> Result<CoreThreadState> {
    let min_size = PRSTATUS_PR_REG_OFFSET + (AARCH64_REG_PC + 1) * 8;
    if data.len() < min_size {
        return Err(Error::InvalidData(format!(
            "NT_PRSTATUS too small: {} bytes",
            data.len()
        )));
    }
    let invalid = |source| Error::CoreThreadStateParse { source };
    let raw_tid = data
        .pread_with(PRSTATUS_PR_PID_OFFSET, endian)
        .map_err(&invalid)?;
    let tid = native_thread_id(raw_tid)?;
    let fp = data
        .pread_with(PRSTATUS_PR_REG_OFFSET + AARCH64_REG_FP * 8, endian)
        .map_err(&invalid)?;
    let lr = data
        .pread_with(PRSTATUS_PR_REG_OFFSET + AARCH64_REG_LR * 8, endian)
        .map_err(&invalid)?;
    let sp = data
        .pread_with(PRSTATUS_PR_REG_OFFSET + AARCH64_REG_SP * 8, endian)
        .map_err(&invalid)?;
    let pc = data
        .pread_with(PRSTATUS_PR_REG_OFFSET + AARCH64_REG_PC * 8, endian)
        .map_err(&invalid)?;
    Ok(CoreThreadState {
        tid,
        regs: CapturedRegs::Aarch64(Aarch64Regs::new(pc, sp, fp, lr)),
    })
}

fn native_thread_id(tid: i32) -> Result<NativeThreadId> {
    if tid <= 0 {
        return Err(Error::InvalidCoreThreadId { tid });
    }
    let value = u64::try_from(tid).map_err(|_| Error::InvalidCoreThreadId { tid })?;
    let value = std::num::NonZeroU64::new(value).ok_or(Error::InvalidCoreThreadId { tid })?;
    Ok(NativeThreadId::new(value))
}

#[cfg(any(target_arch = "aarch64", test))]
pub(super) fn parse_arm_code_pointer_mask(data: &[u8], endian: Endian) -> Result<u64> {
    if data.len() < ARM_PAC_MASK_SIZE {
        return Err(Error::InvalidData(format!(
            "NT_ARM_PAC_MASK too small: {} bytes",
            data.len()
        )));
    }
    let instruction_mask = data
        .pread_with::<u64>(std::mem::size_of::<u64>(), endian)
        .map_err(|source| Error::CoreDataParse {
            context: "NT_ARM_PAC_MASK".to_string(),
            source: Box::new(source),
        })?;
    // The note stores authentication bits. Captured registers store bits to keep.
    Ok(!instruction_mask)
}

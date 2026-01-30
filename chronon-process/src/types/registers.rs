//! Architecture-specific register types for native stack unwinding.
//!
//! This module provides register structures for `x86_64` and aarch64 architectures,
//! including conversion to framehop-compatible types.
//!
//! On Linux, registers are captured via ptrace. On macOS, they are captured
//! via Mach `thread_get_state`.

/// `x86_64` registers captured via `PTRACE_GETREGS`
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct X86_64Regs {
    /// Instruction pointer (RIP)
    pub rip: u64,
    /// Stack pointer (RSP)
    pub rsp: u64,
    /// Base/frame pointer (RBP)
    pub rbp: u64,
}

impl X86_64Regs {
    /// Create new `x86_64` registers
    #[must_use]
    pub fn new(rip: u64, rsp: u64, rbp: u64) -> Self {
        Self { rip, rsp, rbp }
    }

    /// Get instruction pointer
    #[must_use]
    pub fn ip(&self) -> u64 {
        self.rip
    }

    /// Get stack pointer
    #[must_use]
    pub fn sp(&self) -> u64 {
        self.rsp
    }

    /// Get base/frame pointer
    #[must_use]
    pub fn bp(&self) -> u64 {
        self.rbp
    }
}

/// aarch64 registers captured via `PTRACE_GETREGS`
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct Aarch64Regs {
    /// Program counter (PC)
    pub pc: u64,
    /// Stack pointer (SP / x31)
    pub sp: u64,
    /// Frame pointer (FP / x29)
    pub fp: u64,
    /// Link register (LR / x30) - contains return address
    pub lr: u64,
}

impl Aarch64Regs {
    /// Create new aarch64 registers
    #[must_use]
    pub fn new(pc: u64, sp: u64, fp: u64, lr: u64) -> Self {
        Self { pc, sp, fp, lr }
    }

    /// Get program counter
    #[must_use]
    pub fn ip(&self) -> u64 {
        self.pc
    }

    /// Get stack pointer
    #[must_use]
    pub fn sp(&self) -> u64 {
        self.sp
    }

    /// Get frame pointer
    #[must_use]
    pub fn fp(&self) -> u64 {
        self.fp
    }

    /// Get link register (return address)
    #[must_use]
    pub fn lr(&self) -> u64 {
        self.lr
    }
}

/// Architecture-independent container for captured registers.
///
/// This enum allows code to work with registers from either architecture
/// without needing compile-time architecture selection everywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapturedRegs {
    /// `x86_64` registers
    X86_64(X86_64Regs),
    /// aarch64 registers
    Aarch64(Aarch64Regs),
}

impl CapturedRegs {
    /// Get the instruction pointer / program counter
    #[must_use]
    pub fn ip(&self) -> u64 {
        match self {
            CapturedRegs::X86_64(r) => r.ip(),
            CapturedRegs::Aarch64(r) => r.ip(),
        }
    }

    /// Get the stack pointer
    #[must_use]
    pub fn sp(&self) -> u64 {
        match self {
            CapturedRegs::X86_64(r) => r.sp(),
            CapturedRegs::Aarch64(r) => r.sp(),
        }
    }

    /// Create from ptrace `user_regs_struct` on `x86_64` (Linux only)
    #[must_use]
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub fn from_ptrace_regs(regs: &libc::user_regs_struct) -> Self {
        CapturedRegs::X86_64(X86_64Regs::new(regs.rip, regs.rsp, regs.rbp))
    }

    /// Create from ptrace user_regs_struct on aarch64 (Linux only)
    #[must_use]
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    pub fn from_ptrace_regs(regs: &libc::user_regs_struct) -> Self {
        // On aarch64, user_regs_struct has regs[0..30] for x0-x30, sp, pc, pstate
        CapturedRegs::Aarch64(Aarch64Regs::new(
            regs.pc,
            regs.sp,
            regs.regs[29], // x29 = FP
            regs.regs[30], // x30 = LR
        ))
    }
}

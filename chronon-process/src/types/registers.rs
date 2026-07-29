//! Architecture-specific register types for native stack unwinding.
//!
//! This module provides register structures for `x86_64` and aarch64 architectures,
//! including conversion to framehop-compatible types.
//!
//! On Linux, registers are captured via ptrace. On macOS, they are captured
//! via Mach `thread_get_state`.

/// `x86_64` registers captured via `PTRACE_GETREGS`
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct X86_64Regs {
    /// Instruction pointer (RIP)
    pub rip: u64,
    /// Stack pointer (RSP)
    pub rsp: u64,
    /// Base/frame pointer (RBP)
    pub rbp: u64,
}

/// aarch64 registers captured via `PTRACE_GETREGS`
#[derive(Debug, Clone, Copy)]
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
    /// Bits that may contain code addresses after stripping pointer authentication.
    ///
    /// This uses framehop's keep-mask convention. Linux exposes the inverse
    /// (the bits occupied by PAC signatures) through `NT_ARM_PAC_MASK`.
    pub code_pointer_mask: u64,
}

impl Aarch64Regs {
    /// Create new aarch64 registers
    #[must_use]
    pub fn new(pc: u64, sp: u64, fp: u64, lr: u64) -> Self {
        Self {
            pc,
            sp,
            fp,
            lr,
            code_pointer_mask: u64::MAX,
        }
    }

    /// Set the mask of bits that may contain code addresses.
    #[must_use]
    pub fn with_code_pointer_mask(mut self, code_pointer_mask: u64) -> Self {
        self.code_pointer_mask = code_pointer_mask;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::Aarch64Regs;

    #[test]
    fn aarch64_code_pointer_mask_defaults_to_all_bits() {
        assert_eq!(Aarch64Regs::new(1, 2, 3, 4).code_pointer_mask, u64::MAX);
    }

    #[test]
    fn aarch64_code_pointer_mask_can_be_set() {
        let expected = !0x007f_0000_0000_0000;
        assert_eq!(
            Aarch64Regs::new(1, 2, 3, 4)
                .with_code_pointer_mask(expected)
                .code_pointer_mask,
            expected
        );
    }
}

/// Architecture-independent container for captured registers.
///
/// This enum allows code to work with registers from either architecture
/// without needing compile-time architecture selection everywhere.
#[derive(Debug, Clone, Copy)]
pub enum CapturedRegs {
    /// `x86_64` registers
    X86_64(X86_64Regs),
    /// aarch64 registers
    Aarch64(Aarch64Regs),
}

impl CapturedRegs {
    /// Get the stack pointer
    #[must_use]
    pub fn sp(&self) -> u64 {
        match self {
            CapturedRegs::X86_64(r) => r.rsp,
            CapturedRegs::Aarch64(r) => r.sp,
        }
    }

    /// Create from ptrace `user_regs_struct` on `x86_64` (Linux only)
    #[must_use]
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub fn from_ptrace_regs(regs: &libc::user_regs_struct) -> Self {
        CapturedRegs::X86_64(X86_64Regs {
            rip: regs.rip,
            rsp: regs.rsp,
            rbp: regs.rbp,
        })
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

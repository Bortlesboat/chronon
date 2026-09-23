use std::io::Read;

#[cfg(target_arch = "x86_64")]
use nix::sys::ptrace;
use nix::unistd::Pid;

use crate::NativeThreadId;

#[cfg(target_arch = "x86_64")]
const X32_SYSCALL_BIT: i64 = 0x4000_0000;

#[cfg(target_arch = "aarch64")]
const NT_ARM_SYSTEM_CALL: libc::c_ulong = 0x404;

/// A syscall captured from a stopped thread's registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyscallSnapshot {
    /// Architecture-specific syscall number.
    pub number: i64,
    /// Syscall arguments in Linux ABI order.
    pub argument_registers: [u64; 6],
    /// Instruction pointer reported with the syscall snapshot.
    #[cfg(target_arch = "aarch64")]
    pub instruction_pointer: u64,
}

/// The syscall state observed for one sample.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SyscallCapture {
    /// The syscall state could not be read safely or authoritatively.
    #[default]
    Unavailable,
    /// The thread was running when observed.
    Running,
    /// The thread was blocked outside a syscall.
    OutsideSyscall,
    /// The thread was blocked in a syscall.
    Blocked(SyscallSnapshot),
    /// An interrupt stop captured a syscall after it completed but before
    /// control returned to the wrapper in userspace.
    Completed(SyscallSnapshot),
    /// An ARM interrupt stop rewound a syscall and cleared its syscall number.
    Restarted(SyscallSnapshot),
}

#[derive(Clone, Copy, Debug)]
pub(super) struct PreStopObservation {
    syscall: SyscallCapture,
    pub(super) thread_id: NativeThreadId,
    linux_state: Option<u8>,
}

pub(super) struct SyscallObserver {
    pid: Pid,
}

impl SyscallObserver {
    #[must_use]
    pub(super) fn new(pid: Pid) -> Option<Self> {
        (crate::state::process_word_size(pid) == Some(std::mem::size_of::<usize>()))
            .then_some(Self { pid })
    }

    #[must_use]
    pub(super) fn observe(&self, thread_id: NativeThreadId) -> PreStopObservation {
        PreStopObservation::capture(self.pid, thread_id)
    }
}

impl PreStopObservation {
    #[must_use]
    fn capture(pid: Pid, thread_id: NativeThreadId) -> Self {
        let syscall = read_procfs(pid, thread_id).unwrap_or_default();
        let linux_state = crate::state::linux_thread_state(pid, thread_id);
        Self {
            syscall,
            thread_id,
            linux_state,
        }
    }

    #[must_use]
    pub(super) fn cpu_state(self) -> crate::state::CpuState {
        crate::state::cpu_state_from_linux_state(self.linux_state)
    }

    #[must_use]
    pub(super) fn is_kernel_blocked(self) -> bool {
        matches!(self.linux_state, Some(b'D' | b'P'))
    }

    #[must_use]
    pub(super) fn is_uninterruptible(self) -> bool {
        crate::state::is_uninterruptible_linux_state(self.linux_state)
    }

    #[must_use]
    pub(super) fn without_ptrace(self) -> SyscallCapture {
        match self.cpu_state() {
            crate::state::CpuState::Running => SyscallCapture::Running,
            crate::state::CpuState::Idle => self.syscall,
            crate::state::CpuState::Unknown => SyscallCapture::Unavailable,
        }
    }

    #[must_use]
    pub(super) fn reconcile(
        self,
        stopped: SyscallCapture,
        is_interrupt_stop: bool,
    ) -> SyscallCapture {
        // Procfs describes the pre-stop instant. Stopped registers are useful
        // only for a profiler interrupt, because another stop can change the
        // syscall state for reasons unrelated to sampling.
        if self.is_kernel_blocked() || !is_interrupt_stop {
            return self.without_ptrace();
        }
        let cpu_state = self.cpu_state();
        if cpu_state == crate::state::CpuState::Unknown {
            return SyscallCapture::Unavailable;
        }
        if cpu_state == crate::state::CpuState::Running || self.syscall == SyscallCapture::Running {
            return self
                .restarted_syscall(stopped)
                .unwrap_or(SyscallCapture::Running);
        }
        #[cfg(target_arch = "aarch64")]
        if stopped == SyscallCapture::Unavailable {
            return self.syscall;
        }
        #[cfg(target_arch = "aarch64")]
        return self
            .restarted_syscall(stopped)
            .unwrap_or(SyscallCapture::Unavailable);
        #[cfg(target_arch = "x86_64")]
        match stopped {
            SyscallCapture::Blocked(syscall) if syscall.number == libc::SYS_restart_syscall => {
                self.restarted_syscall(stopped).unwrap_or(self.syscall)
            }
            SyscallCapture::Blocked(_) | SyscallCapture::Completed(_) => stopped,
            SyscallCapture::OutsideSyscall => SyscallCapture::OutsideSyscall,
            SyscallCapture::Unavailable => self.syscall,
            SyscallCapture::Running => SyscallCapture::Running,
            SyscallCapture::Restarted(_) => SyscallCapture::Unavailable,
        }
    }

    #[cfg(target_arch = "x86_64")]
    fn restarted_syscall(self, stopped: SyscallCapture) -> Option<SyscallCapture> {
        match stopped {
            SyscallCapture::Blocked(syscall) if syscall.number == libc::SYS_restart_syscall => {
                match self.syscall {
                    SyscallCapture::Blocked(original)
                        if original.number != libc::SYS_restart_syscall =>
                    {
                        Some(SyscallCapture::Blocked(original))
                    }
                    _ => None,
                }
            }
            SyscallCapture::Blocked(_) | SyscallCapture::Completed(_) => Some(stopped),
            _ => None,
        }
    }

    #[cfg(target_arch = "aarch64")]
    fn restarted_syscall(self, stopped: SyscallCapture) -> Option<SyscallCapture> {
        aarch64_restarted_syscall(self.syscall, stopped)
    }
}

#[cfg(target_arch = "aarch64")]
fn aarch64_restarted_syscall(
    observed: SyscallCapture,
    stopped: SyscallCapture,
) -> Option<SyscallCapture> {
    // arm64 restores x0 and rewinds pc to the svc instruction before the
    // ptrace stop; procfs observed the pc immediately after that instruction.
    let SyscallCapture::Blocked(observed) = observed else {
        return None;
    };
    let (stopped, arguments_match) = match stopped {
        SyscallCapture::Restarted(stopped) => (
            stopped,
            observed.argument_registers == stopped.argument_registers,
        ),
        SyscallCapture::Blocked(stopped) => (
            stopped,
            observed.number == stopped.number
                && is_restart_error(stopped.argument_registers[0])
                && observed.argument_registers[1..] == stopped.argument_registers[1..],
        ),
        _ => return None,
    };
    (arguments_match
        && observed.number != libc::SYS_restart_syscall
        && stopped.instruction_pointer.checked_add(4) == Some(observed.instruction_pointer))
    .then_some(SyscallCapture::Blocked(observed))
}

impl SyscallSnapshot {
    /// Capture the syscall registers of a stopped Linux thread.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    pub fn from_stopped_thread(thread_id: NativeThreadId) -> crate::Result<SyscallCapture> {
        let tid =
            i32::try_from(thread_id.as_u64()).map_err(|_| crate::Error::InvalidNativeThreadId {
                tid: i128::from(thread_id.as_u64()),
            })?;
        let tid = Pid::from_raw(tid);
        #[cfg(target_arch = "x86_64")]
        let regs = ptrace::getregs(tid).map_err(|error| crate::Error::NativeOperationFailed {
            operation: "read thread registers",
            target: Some(thread_id.as_u64()),
            code: error as i32,
        })?;
        #[cfg(target_arch = "aarch64")]
        let regs = stopped_aarch64_registers(tid)?;
        Self::from_ptrace_regs(tid.as_raw(), &regs)
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    /// Classify stopped x86-64 registers after confirming the thread ABI.
    ///
    /// x32 and non-x86-64 syscall ABIs return `Unavailable` because their
    /// argument layouts differ from this snapshot type.
    pub fn from_ptrace_regs(
        tid: i32,
        regs: &libc::user_regs_struct,
    ) -> crate::Result<SyscallCapture> {
        let number = i64::from(regs.orig_rax as u32 as i32);
        if number < 0 {
            return Ok(SyscallCapture::OutsideSyscall);
        }
        let arch = stopped_syscall_arch(Pid::from_raw(tid))?;
        Ok(Self::from_ptrace_regs_for_arch(regs, arch))
    }

    #[cfg(target_arch = "x86_64")]
    fn from_ptrace_regs_for_arch(regs: &libc::user_regs_struct, arch: u32) -> SyscallCapture {
        let number = i64::from(regs.orig_rax as u32 as i32);
        if number < 0 {
            return SyscallCapture::OutsideSyscall;
        }
        if arch != linux_raw_sys::ptrace::AUDIT_ARCH_X86_64 || number & X32_SYSCALL_BIT != 0 {
            return SyscallCapture::Unavailable;
        }
        let snapshot = Self {
            number,
            argument_registers: [regs.rdi, regs.rsi, regs.rdx, regs.r10, regs.r8, regs.r9],
        };
        if is_restart_error(regs.rax) {
            SyscallCapture::Blocked(snapshot)
        } else {
            SyscallCapture::Completed(snapshot)
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    /// Classify stopped aarch64 registers and read the kernel syscall-number regset.
    pub fn from_ptrace_regs(
        tid: i32,
        regs: &libc::user_regs_struct,
    ) -> crate::Result<SyscallCapture> {
        let number = stopped_aarch64_syscall_number(Pid::from_raw(tid))?;
        Ok(Self::from_aarch64_registers(number, &regs.regs, regs.pc))
    }

    #[cfg(target_arch = "aarch64")]
    fn from_aarch64_registers(number: i64, registers: &[u64; 31], pc: u64) -> SyscallCapture {
        if number < -1 {
            return SyscallCapture::Unavailable;
        }
        if number >= 0 && !is_restart_error(registers[0]) {
            return SyscallCapture::OutsideSyscall;
        }
        let snapshot = Self {
            number,
            argument_registers: [
                registers[0],
                registers[1],
                registers[2],
                registers[3],
                registers[4],
                registers[5],
            ],
            instruction_pointer: pc,
        };
        if number < 0 {
            SyscallCapture::Restarted(snapshot)
        } else {
            SyscallCapture::Blocked(snapshot)
        }
    }
}

fn is_restart_error(value: u64) -> bool {
    matches!(value as i64, -512 | -513 | -514 | -516)
}

#[cfg(target_arch = "aarch64")]
fn stopped_aarch64_registers(tid: Pid) -> crate::Result<libc::user_regs_struct> {
    let mut registers = std::mem::MaybeUninit::<libc::user_regs_struct>::uninit();
    let mut iov = libc::iovec {
        iov_base: registers.as_mut_ptr().cast(),
        iov_len: std::mem::size_of::<libc::user_regs_struct>(),
    };
    // SAFETY: `iov` points to writable storage for the complete NT_PRSTATUS regset.
    let result = unsafe {
        libc::ptrace(
            libc::PTRACE_GETREGSET,
            tid,
            libc::NT_PRSTATUS as usize as *mut libc::c_void,
            &raw mut iov,
        )
    };
    if result < 0 {
        return Err(crate::Error::NativeOperationFailed {
            operation: "read thread registers",
            target: u64::try_from(tid.as_raw()).ok(),
            code: nix::errno::Errno::last_raw(),
        });
    }
    if iov.iov_len < std::mem::size_of::<libc::user_regs_struct>() {
        return Err(crate::Error::InvalidData(
            "truncated ARM register set".to_string(),
        ));
    }
    // SAFETY: ptrace initialized the complete register set, as checked above.
    Ok(unsafe { registers.assume_init() })
}

#[cfg(target_arch = "aarch64")]
fn stopped_aarch64_syscall_number(tid: Pid) -> crate::Result<i64> {
    let mut number = -1_i32;
    let mut iov = libc::iovec {
        iov_base: (&raw mut number).cast(),
        iov_len: std::mem::size_of_val(&number),
    };
    // SAFETY: `iov` points to writable storage for one i32, which is the
    // complete NT_ARM_SYSTEM_CALL regset exposed by Linux.
    let result = unsafe {
        libc::ptrace(
            libc::PTRACE_GETREGSET,
            tid,
            NT_ARM_SYSTEM_CALL as *mut libc::c_void,
            &raw mut iov,
        )
    };
    if result < 0 {
        return Err(crate::Error::NativeOperationFailed {
            operation: "read ARM syscall number",
            target: u64::try_from(tid.as_raw()).ok(),
            code: nix::errno::Errno::last_raw(),
        });
    }
    if iov.iov_len < std::mem::size_of_val(&number) {
        return Err(crate::Error::InvalidData(
            "truncated ARM syscall number regset".to_string(),
        ));
    }
    Ok(i64::from(number))
}

#[cfg(target_arch = "x86_64")]
fn stopped_syscall_arch(tid: Pid) -> crate::Result<u32> {
    let mut info = std::mem::MaybeUninit::<linux_raw_sys::ptrace::ptrace_syscall_info>::zeroed();
    // SAFETY: ptrace writes at most the supplied structure size to `info`.
    let result = unsafe {
        libc::ptrace(
            linux_raw_sys::ptrace::PTRACE_GET_SYSCALL_INFO as _,
            tid,
            std::mem::size_of_val(&info),
            info.as_mut_ptr(),
        )
    };
    if result < 0 {
        return Err(crate::Error::NativeOperationFailed {
            operation: "read syscall ABI",
            target: u64::try_from(tid.as_raw()).ok(),
            code: nix::errno::Errno::last_raw(),
        });
    }
    // SAFETY: a successful ptrace call initialized the fixed header containing `arch`.
    Ok(unsafe { info.assume_init() }.arch)
}

fn read_procfs(pid: Pid, thread_id: NativeThreadId) -> Option<SyscallCapture> {
    let file = std::fs::File::open(format!(
        "/proc/{}/task/{}/syscall",
        pid.as_raw(),
        thread_id.as_u64()
    ))
    .ok()?;
    #[cfg(target_arch = "aarch64")]
    let snapshot = SyscallCapture::from_read_raw(file);
    #[cfg(not(target_arch = "aarch64"))]
    let snapshot = SyscallCapture::from_read(file);
    snapshot.ok()
}

/// Failure to read or parse Linux's `/proc/TID/syscall` record.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    /// The procfs file could not be read as text.
    #[error("could not read the snapshot: {0}")]
    Read(#[source] std::io::Error),
    /// The record ended before a required field.
    #[error("the snapshot ended before the {0}")]
    Incomplete(&'static str),
    /// A named decimal or hexadecimal field was invalid.
    #[error("invalid {field} value `{value}`: {source}")]
    Invalid {
        /// Name of the invalid field.
        field: &'static str,
        /// Text read from procfs.
        value: String,
        #[source]
        /// Integer parse failure.
        source: std::num::ParseIntError,
    },
}

impl SyscallCapture {
    #[must_use]
    pub(super) fn snapshot(self) -> Option<SyscallSnapshot> {
        match self {
            Self::Blocked(snapshot) | Self::Completed(snapshot) | Self::Restarted(snapshot) => {
                Some(snapshot)
            }
            Self::Unavailable | Self::Running | Self::OutsideSyscall => None,
        }
    }

    pub(super) fn from_read(mut reader: impl Read) -> Result<Self, SnapshotError> {
        // `restart_syscall` does not identify the original call. Reconciliation
        // can recover it only when a separate pre-stop snapshot is available.
        let snapshot = Self::from_read_raw(&mut reader)?;
        Ok(match snapshot {
            Self::Blocked(syscall) if syscall.number == libc::SYS_restart_syscall => {
                Self::Unavailable
            }
            snapshot => snapshot,
        })
    }

    fn from_read_raw(mut reader: impl Read) -> Result<Self, SnapshotError> {
        let mut contents = String::new();
        reader
            .read_to_string(&mut contents)
            .map_err(SnapshotError::Read)?;
        Self::parse(&contents)
    }

    fn parse(contents: &str) -> Result<Self, SnapshotError> {
        let mut fields = contents.split_whitespace();
        let first = fields
            .next()
            .ok_or(SnapshotError::Incomplete("syscall number"))?;
        if first == "running" {
            return Ok(Self::Running);
        }

        let syscall_number = parse_decimal(first, "syscall number")?;
        if syscall_number == -1 {
            parse_hex(next(&mut fields, "stack pointer")?, "stack pointer")?;
            parse_hex(next(&mut fields, "program counter")?, "program counter")?;
            return Ok(Self::OutsideSyscall);
        }
        #[cfg(target_arch = "x86_64")]
        if syscall_number & X32_SYSCALL_BIT != 0 {
            return Ok(Self::Unavailable);
        }

        let mut argument_registers = [0; 6];
        for argument in &mut argument_registers {
            *argument = parse_hex(next(&mut fields, "argument register")?, "argument register")?;
        }
        parse_hex(next(&mut fields, "stack pointer")?, "stack pointer")?;
        #[cfg(target_arch = "aarch64")]
        let instruction_pointer =
            parse_hex(next(&mut fields, "program counter")?, "program counter")?;
        #[cfg(not(target_arch = "aarch64"))]
        parse_hex(next(&mut fields, "program counter")?, "program counter")?;

        Ok(Self::Blocked(SyscallSnapshot {
            number: syscall_number,
            argument_registers,
            #[cfg(target_arch = "aarch64")]
            instruction_pointer,
        }))
    }
}

fn next<'a>(
    fields: &mut impl Iterator<Item = &'a str>,
    field: &'static str,
) -> Result<&'a str, SnapshotError> {
    fields.next().ok_or(SnapshotError::Incomplete(field))
}

fn parse_decimal(value: &str, field: &'static str) -> Result<i64, SnapshotError> {
    value.parse().map_err(|source| SnapshotError::Invalid {
        field,
        value: value.to_string(),
        source,
    })
}

fn parse_hex(value: &str, field: &'static str) -> Result<u64, SnapshotError> {
    let digits = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value);
    u64::from_str_radix(digits, 16).map_err(|source| SnapshotError::Invalid {
        field,
        value: value.to_string(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::{PreStopObservation, SnapshotError, SyscallCapture, SyscallSnapshot};
    use std::error::Error;

    #[cfg(target_arch = "aarch64")]
    use super::aarch64_restarted_syscall;

    #[cfg(target_arch = "x86_64")]
    fn blocked(number: i64, argument_registers: [u64; 6]) -> SyscallCapture {
        blocked_at(number, argument_registers, 0)
    }

    #[cfg(target_arch = "x86_64")]
    fn completed(number: i64, argument_registers: [u64; 6]) -> SyscallCapture {
        SyscallCapture::Completed(SyscallSnapshot {
            number,
            argument_registers,
            #[cfg(target_arch = "aarch64")]
            instruction_pointer: 0,
        })
    }

    fn blocked_at(
        number: i64,
        argument_registers: [u64; 6],
        _instruction_pointer: u64,
    ) -> SyscallCapture {
        SyscallCapture::Blocked(SyscallSnapshot {
            number,
            argument_registers,
            #[cfg(target_arch = "aarch64")]
            instruction_pointer: _instruction_pointer,
        })
    }

    #[cfg(target_arch = "aarch64")]
    fn restarted_at(argument_registers: [u64; 6], instruction_pointer: u64) -> SyscallCapture {
        SyscallCapture::Restarted(SyscallSnapshot {
            number: -1,
            argument_registers,
            instruction_pointer,
        })
    }

    fn observation(syscall: SyscallCapture, linux_state: Option<u8>) -> PreStopObservation {
        PreStopObservation {
            syscall,
            thread_id: crate::NativeThreadId::try_from(1).unwrap(),
            linux_state,
        }
    }

    #[test]
    fn parses_running_snapshot() {
        // GIVEN
        let contents = "running\n";

        // WHEN
        let snapshot = SyscallCapture::from_read(contents.as_bytes());

        // THEN
        assert_eq!(snapshot.unwrap(), SyscallCapture::Running);
    }

    #[test]
    fn parses_blocked_syscall_snapshot() {
        // GIVEN
        let contents = "0 0x3 0x7f00 0x20 0x0 0x10 0x1000 0x7fff 0x7f01\n";

        // WHEN
        let snapshot = SyscallCapture::from_read(contents.as_bytes());

        // THEN
        assert_eq!(
            snapshot.unwrap(),
            blocked_at(0, [3, 0x7f00, 0x20, 0, 0x10, 0x1000], 0x7f01)
        );
    }

    #[test]
    fn hides_kernel_restart_syscall_snapshot() {
        let contents = format!("{} 0 0 0 0 0 0 0 0\n", libc::SYS_restart_syscall);

        assert_eq!(
            SyscallCapture::from_read(contents.as_bytes()).unwrap(),
            SyscallCapture::Unavailable
        );
    }

    #[test]
    fn parses_kernel_outside_syscall_snapshot() {
        // GIVEN
        let contents = "-1 0x7fff 0x7f01\n";

        // WHEN
        let snapshot = SyscallCapture::from_read(contents.as_bytes());

        // THEN
        assert_eq!(snapshot.unwrap(), SyscallCapture::OutsideSyscall);
    }

    #[test]
    #[cfg(target_arch = "x86_64")]
    fn rejects_x32_procfs_snapshot() {
        let contents = "1073741824 0x3 0x7f00 0x20 0x0 0x10 0x1000 0x7fff 0x7f01\n";

        assert_eq!(
            SyscallCapture::from_read(contents.as_bytes()).unwrap(),
            SyscallCapture::Unavailable
        );
    }

    #[test]
    fn classifies_short_snapshot_as_incomplete() {
        // GIVEN
        let contents = "0 0x3 0x7f00\n";

        // WHEN
        let error = SyscallCapture::from_read(contents.as_bytes()).unwrap_err();

        // THEN
        assert!(matches!(
            error,
            SnapshotError::Incomplete("argument register")
        ));
    }

    #[test]
    fn invalid_snapshot_field_preserves_parse_source() {
        // GIVEN
        let contents = "invalid 0x7fff 0x7f01\n";

        // WHEN
        let error = SyscallCapture::from_read(contents.as_bytes()).unwrap_err();

        // THEN
        assert!(matches!(
            error,
            SnapshotError::Invalid {
                field: "syscall number",
                ..
            }
        ));
        assert!(error.source().is_some());
    }

    #[test]
    #[cfg(target_arch = "x86_64")]
    fn maps_x86_64_syscall_registers() {
        // SAFETY: every field in this kernel register structure accepts zero.
        let mut regs: libc::user_regs_struct = unsafe { std::mem::zeroed() };
        regs.orig_rax = libc::SYS_read as u64;
        regs.rdi = 1;
        regs.rsi = 2;
        regs.rdx = 3;
        regs.r10 = 4;
        regs.r8 = 5;
        regs.r9 = 6;
        regs.rax = (-512_i64) as u64;
        let capture = |regs: &libc::user_regs_struct| {
            SyscallSnapshot::from_ptrace_regs_for_arch(
                regs,
                linux_raw_sys::ptrace::AUDIT_ARCH_X86_64,
            )
        };

        assert_eq!(capture(&regs), blocked(libc::SYS_read, [1, 2, 3, 4, 5, 6]));

        regs.rax = 0;
        assert_eq!(
            capture(&regs),
            completed(libc::SYS_read, [1, 2, 3, 4, 5, 6])
        );
        regs.rax = (-512_i64) as u64;

        regs.orig_rax = u64::MAX;
        assert_eq!(capture(&regs), SyscallCapture::OutsideSyscall);
        regs.orig_rax = 0xfeed_beef_0000_0000 | libc::SYS_read as u64;
        assert!(matches!(
            capture(&regs),
            SyscallCapture::Blocked(snapshot) if snapshot.number == libc::SYS_read
        ));
        assert_eq!(
            SyscallSnapshot::from_ptrace_regs_for_arch(&regs, 0),
            SyscallCapture::Unavailable
        );
        regs.orig_rax = (super::X32_SYSCALL_BIT | libc::SYS_read) as u64;
        assert_eq!(capture(&regs), SyscallCapture::Unavailable);
    }

    #[test]
    #[cfg(target_arch = "aarch64")]
    fn maps_aarch64_syscall_registers() {
        let mut registers = [0; 31];
        registers[..6].copy_from_slice(&[(-512_i64) as u64, 2, 3, 4, 5, 6]);

        assert_eq!(
            SyscallSnapshot::from_aarch64_registers(libc::SYS_read, &registers, 7),
            blocked_at(libc::SYS_read, [(-512_i64) as u64, 2, 3, 4, 5, 6], 7)
        );

        assert_eq!(
            SyscallSnapshot::from_aarch64_registers(-1, &registers, 7),
            restarted_at([(-512_i64) as u64, 2, 3, 4, 5, 6], 7)
        );
        assert_eq!(
            SyscallSnapshot::from_aarch64_registers(-2, &registers, 7),
            SyscallCapture::Unavailable
        );
        registers[0] = 0;
        assert_eq!(
            SyscallSnapshot::from_aarch64_registers(libc::SYS_read, &registers, 7),
            SyscallCapture::OutsideSyscall
        );
    }

    #[test]
    #[cfg(target_arch = "aarch64")]
    fn reconciles_aarch64_profiler_induced_restart() {
        let before = blocked_at(libc::SYS_read, [1, 2, 3, 4, 5, 6], 0x1004);
        let stopped = restarted_at([1, 2, 3, 4, 5, 6], 0x1000);
        assert_eq!(aarch64_restarted_syscall(before, stopped), Some(before));
        let stopped = blocked_at(libc::SYS_read, [(-512_i64) as u64, 2, 3, 4, 5, 6], 0x1000);
        assert_eq!(aarch64_restarted_syscall(before, stopped), Some(before));

        for mismatch in [
            blocked_at(libc::SYS_write, [1, 2, 3, 4, 5, 6], 0x1000),
            restarted_at([1, 2, 3, 4, 5, 6], 0x1004),
            restarted_at([1, 2, 3, 4, 5, 6], u64::MAX),
            restarted_at([9, 2, 3, 4, 5, 6], 0x1000),
        ] {
            assert_eq!(aarch64_restarted_syscall(before, mismatch), None);
        }
    }

    #[test]
    #[cfg(target_arch = "aarch64")]
    fn rejects_aarch64_restart_syscall_without_an_original() {
        let restart = blocked_at(libc::SYS_restart_syscall, [7, 8, 9, 10, 11, 12], 0x1004);
        let stopped = restarted_at([7, 8, 9, 10, 11, 12], 0x1000);

        assert_eq!(aarch64_restarted_syscall(restart, stopped), None);
    }

    #[test]
    #[cfg(target_arch = "x86_64")]
    fn reconciles_only_authoritative_interrupt_stops() {
        let read = blocked(libc::SYS_read, [1; 6]);
        let write = blocked(libc::SYS_write, [2; 6]);
        let completed_write = completed(libc::SYS_write, [2; 6]);
        let restart = blocked(libc::SYS_restart_syscall, [0; 6]);
        let cases = [
            (read, Some(b'S'), write, true, write),
            (read, Some(b'S'), completed_write, true, completed_write),
            (read, Some(b'S'), write, false, read),
            (read, Some(b'S'), completed_write, false, read),
            (read, Some(b'D'), write, true, read),
            (read, Some(b'R'), write, true, write),
            (read, Some(b'R'), completed_write, true, completed_write),
            (read, Some(b'R'), write, false, SyscallCapture::Running),
            (read, Some(b'R'), restart, true, read),
            (read, Some(b'R'), read, true, read),
            (SyscallCapture::Running, Some(b'S'), write, true, write),
            (
                SyscallCapture::Running,
                Some(b'S'),
                completed_write,
                true,
                completed_write,
            ),
            (read, None, write, true, SyscallCapture::Unavailable),
            (read, None, write, false, SyscallCapture::Unavailable),
            (
                read,
                Some(b'S'),
                SyscallCapture::OutsideSyscall,
                true,
                SyscallCapture::OutsideSyscall,
            ),
            (read, Some(b'S'), SyscallCapture::Unavailable, true, read),
            (read, Some(b'S'), restart, true, read),
            (
                SyscallCapture::OutsideSyscall,
                Some(b'S'),
                restart,
                true,
                SyscallCapture::OutsideSyscall,
            ),
            (
                SyscallCapture::Unavailable,
                Some(b'S'),
                restart,
                true,
                SyscallCapture::Unavailable,
            ),
        ];
        for (before, linux_state, stopped, owned, expected) in cases {
            assert_eq!(
                observation(before, linux_state).reconcile(stopped, owned),
                expected
            );
        }
    }

    #[test]
    #[cfg(target_arch = "aarch64")]
    fn reconciles_aarch64_only_when_registers_match_the_procfs_restart() {
        let before = blocked_at(libc::SYS_read, [1, 2, 3, 4, 5, 6], 0x1004);
        let restarted = restarted_at([1, 2, 3, 4, 5, 6], 0x1000);
        let mismatch = blocked_at(libc::SYS_write, [1, 2, 3, 4, 5, 6], 0x1000);

        assert_eq!(
            observation(before, Some(b'S')).reconcile(restarted, true),
            before
        );
        assert_eq!(
            observation(before, Some(b'R')).reconcile(restarted, true),
            before
        );
        assert_eq!(
            observation(before, Some(b'S')).reconcile(mismatch, true),
            SyscallCapture::Unavailable
        );
        assert_eq!(
            observation(before, Some(b'R')).reconcile(mismatch, true),
            SyscallCapture::Running
        );
        assert_eq!(
            observation(before, Some(b'S')).reconcile(restarted, false),
            before
        );
        assert_eq!(
            observation(before, Some(b'S')).reconcile(SyscallCapture::Unavailable, true),
            before
        );
    }

    #[test]
    fn recognizes_uninterruptible_or_parked_snapshots() {
        // GIVEN
        let cases = [
            (Some(b'D'), true),
            (Some(b'P'), true),
            (Some(b'R'), false),
            (Some(b'S'), false),
            (None, false),
        ];

        // WHEN
        let results = cases.map(|(state, expected)| {
            (
                expected,
                observation(SyscallCapture::Unavailable, state).is_kernel_blocked(),
            )
        });

        // THEN
        for (expected, actual) in results {
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn distinguishes_uninterruptible_from_parked_snapshots() {
        // GIVEN
        let uninterruptible = observation(SyscallCapture::Unavailable, Some(b'D'));
        let parked = observation(SyscallCapture::Unavailable, Some(b'P'));

        // WHEN
        let d_state = uninterruptible.is_uninterruptible();
        let parked_state = parked.is_uninterruptible();

        // THEN
        assert!(d_state);
        assert!(!parked_state);
    }
}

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

/// Syscall and scheduler state observed immediately before a possible ptrace stop.
#[derive(Clone, Copy, Debug)]
pub struct PreStopObservation {
    syscall: SyscallCapture,
    pub(super) thread_id: NativeThreadId,
    linux_state: Option<u8>,
}

/// Process-scoped syscall observer.
pub struct SyscallObserver {
    pid: Pid,
}

impl SyscallObserver {
    /// Create an observer for a live process.
    #[must_use]
    pub fn new(pid: Pid) -> Option<Self> {
        (crate::state::process_word_size(pid) == Some(std::mem::size_of::<usize>()))
            .then_some(Self { pid })
    }

    /// Observe one thread before a possible ptrace stop.
    #[must_use]
    pub fn observe(&self, thread_id: NativeThreadId) -> PreStopObservation {
        PreStopObservation::capture(self.pid, thread_id)
    }

    /// Use a pre-stop observation when the thread was not stopped.
    #[must_use]
    pub fn without_ptrace(&self, observation: PreStopObservation) -> SyscallCapture {
        observation.without_ptrace()
    }

    /// Reconcile a pre-stop observation with registers from a stopped thread.
    #[must_use]
    pub fn reconcile(
        &self,
        observation: PreStopObservation,
        stopped: SyscallCapture,
        is_interrupt_stop: bool,
    ) -> SyscallCapture {
        observation.reconcile(stopped, is_interrupt_stop)
    }
}

impl PreStopObservation {
    /// Observe a thread before attempting to stop it.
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

    /// Scheduler state observed after the procfs syscall read.
    #[must_use]
    pub fn cpu_state(self) -> crate::state::CpuState {
        crate::state::cpu_state_from_linux_state(self.linux_state)
    }

    /// Whether the snapshot was taken while the thread was blocked in kernel space.
    #[must_use]
    pub fn is_kernel_blocked(self) -> bool {
        matches!(self.linux_state, Some(b'D' | b'P'))
    }

    /// Use the procfs snapshot without stopping the thread.
    #[must_use]
    pub fn without_ptrace(self) -> SyscallCapture {
        match self.cpu_state() {
            crate::state::CpuState::Running => SyscallCapture::Running,
            crate::state::CpuState::Idle => self.syscall,
            crate::state::CpuState::Unknown => SyscallCapture::Unavailable,
        }
    }

    /// Reconcile procfs with registers from a profiler-owned interrupt stop.
    #[must_use]
    pub fn reconcile(self, stopped: SyscallCapture, is_interrupt_stop: bool) -> SyscallCapture {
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

fn read_procfs(pid: Pid, thread_id: NativeThreadId) -> crate::Result<SyscallCapture> {
    let file = std::fs::File::open(format!(
        "/proc/{}/task/{}/syscall",
        pid.as_raw(),
        thread_id.as_u64()
    ))?;
    #[cfg(target_arch = "aarch64")]
    let snapshot = SyscallCapture::from_read_raw(file);
    #[cfg(not(target_arch = "aarch64"))]
    let snapshot = SyscallCapture::from_read(file);
    snapshot.map_err(|error| crate::Error::InvalidData(error.to_string()))
}

#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error("could not read the snapshot: {0}")]
    Read(#[source] std::io::Error),
    #[error("the snapshot ended before the {0}")]
    Incomplete(&'static str),
    #[error("invalid {field} value `{value}`: {source}")]
    Invalid {
        field: &'static str,
        value: String,
        #[source]
        source: std::num::ParseIntError,
    },
}

impl SyscallCapture {
    /// Return the captured syscall registers, if this state identifies a syscall.
    #[must_use]
    pub fn snapshot(self) -> Option<SyscallSnapshot> {
        match self {
            Self::Blocked(snapshot) | Self::Completed(snapshot) | Self::Restarted(snapshot) => {
                Some(snapshot)
            }
            Self::Unavailable | Self::Running | Self::OutsideSyscall => None,
        }
    }

    /// Whether this capture produces a syscall leaf in profile output.
    #[must_use]
    pub fn is_describable(self) -> bool {
        matches!(self, Self::Blocked(_) | Self::Completed(_))
    }

    pub(super) fn from_read(mut reader: impl Read) -> Result<Self, SnapshotError> {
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
    use super::{Snapshot, SnapshotError};
    use std::error::Error;

    #[test]
    fn parses_running_snapshot() {
        // GIVEN
        let contents = "running\n";

        // WHEN
        let snapshot = Snapshot::from_read(contents.as_bytes());

        // THEN
        assert_eq!(snapshot.unwrap(), Snapshot::Running);
    }

    #[test]
    fn parses_blocked_syscall_snapshot() {
        // GIVEN
        let contents = "0 0x3 0x7f00 0x20 0x0 0x10 0x1000 0x7fff 0x7f01\n";

        // WHEN
        let snapshot = Snapshot::from_read(contents.as_bytes());

        // THEN
        assert_eq!(
            snapshot.unwrap(),
            Snapshot::Blocked {
                syscall_number: 0,
                argument_registers: [3, 0x7f00, 0x20, 0, 0x10, 0x1000],
            }
        );
    }

    #[test]
    fn parses_kernel_outside_syscall_snapshot() {
        // GIVEN
        let contents = "-1 0x7fff 0x7f01\n";

        // WHEN
        let snapshot = Snapshot::from_read(contents.as_bytes());

        // THEN
        assert_eq!(snapshot.unwrap(), Snapshot::OutsideSyscall);
    }

    #[test]
    fn classifies_short_snapshot_as_incomplete() {
        // GIVEN
        let contents = "0 0x3 0x7f00\n";

        // WHEN
        let error = Snapshot::from_read(contents.as_bytes()).unwrap_err();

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
        let error = Snapshot::from_read(contents.as_bytes()).unwrap_err();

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
}

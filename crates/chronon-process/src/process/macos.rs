//! macOS-specific process memory reading implementation.

use crate::process::ProcessMemory;
use crate::RemoteAddress;
use crate::{Error, Result};
use mach2::kern_return::{
    KERN_CODESIGN_ERROR, KERN_FAILURE, KERN_INVALID_ADDRESS, KERN_INVALID_ARGUMENT,
    KERN_INVALID_TASK, KERN_NO_ACCESS, KERN_PROTECTION_FAILURE, KERN_SUCCESS, KERN_TERMINATED,
};
use mach2::mach_types::task_t;
use mach2::message::mach_msg_type_number_t;
use mach2::port::{mach_port_t, MACH_PORT_NULL};
use mach2::traps::mach_task_self;
use mach2::vm::mach_vm_read_overwrite;
use mach2::vm_region::{vm_region_basic_info_data_64_t, VM_REGION_BASIC_INFO_64};
use mach2::vm_types::{mach_vm_address_t, mach_vm_size_t, vm_offset_t};
use std::ffi::CStr;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::Arc;

// FFI declaration for mach_vm_write
extern "C" {
    fn mach_vm_write(
        target_task: task_t,
        address: mach_vm_address_t,
        data: vm_offset_t,
        data_cnt: mach_msg_type_number_t,
    ) -> i32;
}
use std::os::raw::c_int;

// FFI declarations for task_for_pid and proc_pidpath
extern "C" {
    fn task_for_pid(target_tport: mach_port_t, pid: c_int, task: *mut task_t) -> i32;
    fn proc_pidpath(pid: c_int, buffer: *mut std::ffi::c_void, buffersize: u32) -> c_int;
}

#[derive(PartialEq)]
enum PidAccess {
    Exists,
    NotFound,
}

#[inline]
fn classify_pid_access(pid: i32) -> PidAccess {
    if pid <= 0 {
        return PidAccess::NotFound;
    }

    // Darwin can leave an unreaped child visible to `kill(pid, 0)` while
    // `proc_pidinfo` already reports ESRCH. Prefer the process-information
    // result so a failed `task_for_pid` is classified at its source instead
    // of surfacing a spurious permission error for a stale child snapshot.
    // SAFETY: `proc_bsdinfo` is plain C data, all-zero is a valid initial byte
    // pattern, and `proc_pidinfo` writes at most `info_size` bytes to `info`.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let info_size = std::mem::size_of::<libc::proc_bsdinfo>();
    let result = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            std::ptr::from_mut(&mut info).cast::<libc::c_void>(),
            info_size as i32,
        )
    };
    if result as usize == info_size {
        return if info.pbi_status == libc::SZOMB {
            PidAccess::NotFound
        } else {
            PidAccess::Exists
        };
    }
    if result <= 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
        return PidAccess::NotFound;
    }

    // Permission and unexpected libproc failures do not prove absence. Fall
    // back to a signal-free existence probe so restricted live targets retain
    // the correct PermissionDenied diagnostic.
    // SAFETY: `kill(pid, 0)` probes process existence/permission and does not
    // actually send a signal.
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return PidAccess::Exists;
    }

    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::ESRCH) => PidAccess::NotFound,
        // EPERM means the process exists but we lack permission.
        Some(libc::EPERM) => PidAccess::Exists,
        _ => PidAccess::Exists,
    }
}

/// Return whether a process currently exists and has not become a zombie.
#[must_use]
pub(crate) fn process_is_alive(pid: i32) -> bool {
    classify_pid_access(pid) == PidAccess::Exists
}

/// Call `proc_pidpath` into `buf`, returning the number of bytes written
/// (including the NUL terminator) or a negative value on failure.
///
/// # Safety contract
/// `buf` must be a valid writable buffer; `proc_pidpath` writes at most
/// `buf.len()` bytes.
fn raw_proc_pidpath(pid: i32, buf: &mut [u8]) -> i32 {
    // SAFETY: `buf` is writable for the supplied size.
    unsafe {
        proc_pidpath(
            pid as c_int,
            buf.as_mut_ptr() as *mut std::ffi::c_void,
            buf.len() as u32,
        )
    }
}

fn mach_vm_error(operation: &str, kr: i32) -> std::io::Error {
    let errno = match kr {
        KERN_PROTECTION_FAILURE
        | KERN_NO_ACCESS
        | KERN_CODESIGN_ERROR
        | KERN_FAILURE
        | KERN_INVALID_TASK => Some(libc::EACCES),
        KERN_TERMINATED => Some(libc::ESRCH),
        KERN_INVALID_ADDRESS | KERN_INVALID_ARGUMENT => Some(libc::EFAULT),
        _ => None,
    };

    errno.map_or_else(
        || std::io::Error::other(format!("{operation} failed: kern_return {kr}")),
        std::io::Error::from_raw_os_error,
    )
}

/// Resolve the executable path for a process ID via `proc_pidpath`.
pub fn executable_path(pid: i32) -> Result<Option<PathBuf>> {
    if pid <= 0 {
        return Ok(None);
    }
    let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    if raw_proc_pidpath(pid, &mut buf) <= 0 {
        let error = std::io::Error::last_os_error();
        return if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(None)
        } else {
            Err(Error::Io(error)
                .with_context(format!("failed to read executable path for pid {pid}")))
        };
    }

    let cstr = CStr::from_bytes_until_nul(&buf).map_err(|error| {
        Error::InvalidData(format!("invalid executable path for pid {pid}: {error}"))
    })?;
    Ok(Some(PathBuf::from(std::ffi::OsStr::from_bytes(
        cstr.to_bytes(),
    ))))
}

fn procargs_argv_start(bytes: &[u8]) -> Option<(usize, usize)> {
    let argc_size = std::mem::size_of::<libc::c_int>();
    let argc = libc::c_int::from_ne_bytes(bytes.get(..argc_size)?.try_into().ok()?);
    let argc = usize::try_from(argc).ok()?;
    if argc == 0 {
        return None;
    }

    let mut cursor = argc_size;
    let exec_path_end = bytes.get(cursor..)?.iter().position(|&b| b == 0)?;
    cursor += exec_path_end + 1;
    while cursor < bytes.len() && bytes[cursor] == 0 {
        cursor += 1;
    }

    Some((argc, cursor))
}

fn format_procargs(bytes: &[u8]) -> Option<String> {
    let (argc, mut cursor) = procargs_argv_start(bytes)?;

    let mut command_line = String::new();
    for _ in 0..argc {
        let Some(tail) = bytes.get(cursor..) else {
            break;
        };
        if tail.is_empty() {
            break;
        }
        let arg_end = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
        if !command_line.is_empty() {
            command_line.push(' ');
        }
        command_line.push_str(&String::from_utf8_lossy(&tail[..arg_end]));
        cursor += arg_end.saturating_add(1);
    }

    (!command_line.is_empty()).then_some(command_line)
}

fn procargs_bytes(pid: i32) -> Result<Vec<u8>> {
    if pid <= 0 {
        return Err(Error::ProcessNotFound { pid });
    }

    // SAFETY: `sysconf(_SC_ARG_MAX)` has no pointer arguments and only queries
    // the process-local libc configuration.
    let arg_max = unsafe { libc::sysconf(libc::_SC_ARG_MAX) };
    if arg_max <= 0 {
        // POSIX lets sysconf report an indeterminate limit by returning -1
        // without touching errno, and 0 is a plain success, so the current
        // errno may belong to some earlier call. Report no code rather than a
        // borrowed one.
        return Err(Error::NativeOperationFailed {
            operation: "sysconf(_SC_ARG_MAX)",
            target: None,
            code: 0,
        });
    }

    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    let mut size = arg_max as libc::size_t;
    let mut bytes = vec![0; size];
    // SAFETY: `mib` is a valid KERN_PROCARGS2 query and `bytes` is a writable
    // buffer whose length is provided through `size`.
    let result = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            bytes.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        let err = std::io::Error::last_os_error();
        return Err(match err.raw_os_error() {
            Some(libc::ESRCH) => Error::ProcessNotFound { pid },
            Some(libc::EACCES) | Some(libc::EPERM) => {
                Error::permission_denied(format!("pid {pid}"))
            }
            _ => Error::Io(err),
        });
    }

    bytes.truncate(size);
    Ok(bytes)
}

/// Resolve the command line for a process ID via `KERN_PROCARGS2`.
#[must_use]
pub(super) fn command_line(pid: i32) -> Option<String> {
    let bytes = procargs_bytes(pid).ok()?;
    format_procargs(&bytes)
}

pub(super) fn environment_variables(
    pid: i32,
    names: &[&str],
) -> Result<Vec<Result<Option<String>>>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let bytes = procargs_bytes(pid)?;
    let (argc, mut cursor) = procargs_argv_start(&bytes).ok_or_else(|| {
        Error::InvalidData(format!("could not parse process arguments for pid {pid}"))
    })?;
    for _ in 0..argc {
        let tail = bytes.get(cursor..).ok_or_else(|| {
            Error::InvalidData(format!("truncated process arguments for pid {pid}"))
        })?;
        let end = tail.iter().position(|byte| *byte == 0).ok_or_else(|| {
            Error::InvalidData(format!("unterminated process argument for pid {pid}"))
        })?;
        cursor += end + 1;
    }
    Ok(super::environment_variables_from_nul_separated(
        &bytes[cursor..],
        names,
    ))
}

/// RAII wrapper for a Mach port send right.
///
/// Deallocates the port via `mach_port_deallocate` on drop.
#[derive(Debug)]
pub struct OwnedMachPort(mach_port_t);

impl Drop for OwnedMachPort {
    fn drop(&mut self) {
        if self.0 != MACH_PORT_NULL {
            // SAFETY: this wrapper owns one send-right reference to the port.
            unsafe {
                mach2::mach_port::mach_port_deallocate(mach_task_self(), self.0);
            }
        }
    }
}

impl OwnedMachPort {
    #[must_use]
    pub fn raw(&self) -> mach_port_t {
        self.0
    }
}

/// Obtain a Mach task port for a process ID.
///
/// Returns an [`OwnedMachPort`] that deallocates on drop.
///
/// # Errors
/// Returns:
/// - [`Error::ProcessNotFound`] if the PID does not exist
/// - [`Error::PermissionDenied`] if the process exists but `task_for_pid` fails
pub fn get_task_for_pid(pid: i32) -> Result<OwnedMachPort> {
    if classify_pid_access(pid) == PidAccess::NotFound {
        return Err(Error::ProcessNotFound { pid });
    }

    let mut task: task_t = MACH_PORT_NULL;
    // SAFETY: `task` is writable and receives one send right on success.
    let result = unsafe { task_for_pid(mach_task_self(), pid as c_int, &raw mut task) };
    if result != KERN_SUCCESS || task == MACH_PORT_NULL {
        return Err(match classify_pid_access(pid) {
            PidAccess::NotFound => Error::ProcessNotFound { pid },
            PidAccess::Exists => Error::permission_denied(format!("pid {pid}")),
        });
    }
    Ok(OwnedMachPort(task))
}

/// Information about a single memory-mapped region in a target process.
pub struct MappedRegion<'a> {
    /// Full path of the mapped file.
    pub path: &'a str,
    /// Base address of the region.
    pub address: u64,
    /// Size of the mapped region in bytes.
    pub size: u64,
    /// Region protection flags (from `vm_region_basic_info_data_64_t`).
    protection: i32,
}

impl MappedRegion<'_> {
    #[must_use]
    pub fn filename(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(self.path)
    }

    /// Whether this region has read permission.
    #[must_use]
    pub fn is_readable(&self) -> bool {
        (self.protection & mach2::vm_prot::VM_PROT_READ) != 0
    }

    /// Whether this region has write permission.
    #[must_use]
    pub fn is_writable(&self) -> bool {
        (self.protection & mach2::vm_prot::VM_PROT_WRITE) != 0
    }

    /// Whether this region has execute permission.
    #[must_use]
    pub fn is_executable(&self) -> bool {
        (self.protection & mach2::vm_prot::VM_PROT_EXECUTE) != 0
    }
}

/// Enumerate memory-mapped file regions of a process.
///
/// Uses `mach_vm_region` + `proc_regionfilename` to iterate regions.
/// Calls `f` for each region that has a mapped file.
///
/// # Errors
///
/// Returns [`Error::PermissionDenied`] when `mach_vm_region` fails with
/// anything other than `KERN_INVALID_ADDRESS` (the normal end-of-walk
/// sentinel). This is typical of restricted task ports on hardened-runtime
/// processes without the debugger entitlement.
pub fn for_each_mapped_region<T>(
    pid: i32,
    task: &OwnedMachPort,
    mut f: impl FnMut(&MappedRegion<'_>) -> std::ops::ControlFlow<T>,
) -> Result<std::ops::ControlFlow<T>> {
    use mach2::vm::mach_vm_region;
    use std::ops::ControlFlow;

    let mut address: u64 = 0;
    let mut path_buf = [0u8; libc::MAXPATHLEN as usize + 1];

    loop {
        let mut size: u64 = 0;
        let mut count = vm_region_basic_info_data_64_t::count();
        // SAFETY: vm_region_basic_info_data_64_t is repr(C) with primitive types.
        // Zero-initialization is valid; mach_vm_region will overwrite it.
        let mut region_info: vm_region_basic_info_data_64_t = unsafe { std::mem::zeroed() };
        let mut object_name: u32 = 0;

        // SAFETY: the task port is live and every output points to writable storage.
        let kr = unsafe {
            mach_vm_region(
                task.raw(),
                &raw mut address,
                &raw mut size,
                VM_REGION_BASIC_INFO_64,
                (&raw mut region_info).cast::<i32>(),
                &raw mut count,
                &raw mut object_name,
            )
        };

        if kr == KERN_INVALID_ADDRESS {
            // Walking past the last region is normal termination.
            break;
        }
        if kr != KERN_SUCCESS {
            return Err(Error::permission_denied(format!(
                "mach_vm_region failed for pid {pid} at 0x{address:x}: kern_return {kr}"
            )));
        }
        if size == 0 {
            break;
        }

        // SAFETY: `path_buf` is writable for the supplied maximum length.
        let path_len = unsafe {
            libc::proc_regionfilename(
                pid,
                address,
                path_buf.as_mut_ptr().cast::<libc::c_void>(),
                libc::MAXPATHLEN as u32,
            )
        };

        if path_len > 0 {
            let path_bytes = &path_buf[..path_len as usize];
            let path_str = std::str::from_utf8(path_bytes).unwrap_or("");
            if !path_str.is_empty() {
                let region = MappedRegion {
                    path: path_str,
                    address,
                    size,
                    protection: region_info.protection,
                };
                if let ControlFlow::Break(value) = f(&region) {
                    return Ok(ControlFlow::Break(value));
                }
            }
        }

        address += size;
    }

    Ok(ControlFlow::Continue(()))
}

/// A handle to a macOS process for memory reading.
/// A cloneable handle that shares one owned Mach task port.
#[derive(Debug, Clone)]
pub struct MacOSProcess {
    /// Target process ID.
    pid: i32,
    /// Mach task port for the target process.
    task: Arc<OwnedMachPort>,
}

impl MacOSProcess {
    /// Attach to a process by PID.
    ///
    /// This uses `task_for_pid()` to obtain a Mach task port for the
    /// target process. This requires appropriate permissions.
    ///
    /// # Errors
    /// Returns `PermissionDenied` if `task_for_pid` fails, or `ProcessNotFound`
    /// if the resulting task port is null.
    pub(super) fn new(pid: i32) -> Result<Self> {
        let task = get_task_for_pid(pid)?;
        Ok(Self {
            pid,
            task: Arc::new(task),
        })
    }

    /// Get a shared reference to the owned Mach task port.
    #[must_use]
    pub(super) fn task_port(&self) -> &Arc<OwnedMachPort> {
        &self.task
    }

    /// Write memory directly using `mach_vm_write`.
    fn write_direct(&self, addr: usize, data: &[u8]) -> Result<()> {
        // SAFETY: the task port is live and `data` is readable for the supplied count.
        let kr = unsafe {
            mach_vm_write(
                self.task.raw(),
                addr as mach_vm_address_t,
                data.as_ptr() as vm_offset_t,
                // Buffer length fits in mach_msg_type_number_t (u32)
                data.len() as mach_msg_type_number_t,
            )
        };

        if kr != KERN_SUCCESS {
            return Err(Error::memory_write(
                addr,
                data.len(),
                mach_vm_error("mach_vm_write", kr),
            ));
        }

        Ok(())
    }
}

impl ProcessMemory for MacOSProcess {
    fn read(&self, addr: RemoteAddress, buf: &mut [u8]) -> Result<()> {
        let addr_usize = addr.as_usize();
        let mut size: mach_vm_size_t = 0;

        // SAFETY: `buf` is writable for its length and `size` receives the byte count.
        let kr = unsafe {
            mach_vm_read_overwrite(
                self.task.raw(),
                addr_usize as mach_vm_address_t,
                buf.len() as mach_vm_size_t,
                buf.as_mut_ptr() as mach_vm_address_t,
                &raw mut size,
            )
        };

        if kr != KERN_SUCCESS {
            return Err(Error::memory_read(
                addr_usize,
                buf.len(),
                mach_vm_error("mach_vm_read_overwrite", kr),
            ));
        }

        // mach_vm_size_t (u64) to usize: lossless on 64-bit platform
        if size as usize != buf.len() {
            return Err(Error::memory_read(
                addr_usize,
                buf.len(),
                std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    format!("short read: {} of {} bytes", size, buf.len()),
                ),
            ));
        }

        Ok(())
    }

    fn write(&self, addr: RemoteAddress, data: &[u8]) -> Result<()> {
        self.write_direct(addr.as_usize(), data)
    }

    fn pid(&self) -> nix::unistd::Pid {
        nix::unistd::Pid::from_raw(self.pid)
    }

    fn task(&self) -> mach2::mach_types::task_t {
        self.task.raw()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Note: Most tests require running as root or with entitlements
    // on macOS, so we limit the tests we can run in CI.
    #[test]
    fn test_macos_process_self() {
        // On macOS, we may not have permission to attach to ourselves
        // without running as root or with entitlements
        // process::id() returns u32 but Unix PIDs are i32; safe for valid PIDs
        let pid = std::process::id() as i32;
        let result = MacOSProcess::new(pid);

        // Just verify we get a reasonable error if we don't have permission
        if let Err(err) = result {
            match err {
                Error::PermissionDenied { .. } => {}
                e => panic!("Unexpected error: {:?}", e),
            }
        }
    }

    #[test]
    fn test_macos_process_invalid_pid() {
        // Test with clearly invalid PID
        let result = MacOSProcess::new(-1);
        assert!(
            matches!(result, Err(Error::ProcessNotFound { .. })),
            "invalid pid should map to ProcessNotFound, got: {:?}",
            result
        );
    }

    #[test]
    fn test_task_port_for_unreaped_child_reports_process_not_found() {
        let executable = std::env::current_exe().expect("current test executable");
        let mut child = std::process::Command::new(executable)
            .arg("--help")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn short-lived test child");
        let pid = child.id() as i32;

        // Observe the child's exit without reaping it. Darwin reports this
        // state as ESRCH through libproc even though kill(pid, 0) still says
        // that the PID exists.
        // SAFETY: siginfo_t is plain C data, and waitid initializes it before
        // the test reads any field.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let wait_result = loop {
            // SAFETY: `info` is a valid writable siginfo_t, `pid` names our
            // child, and WNOWAIT deliberately leaves the exit status pending.
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &raw mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if result == 0
                || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
            {
                break result;
            }
        };
        let task_result = (wait_result == 0).then(|| get_task_for_pid(pid));
        let reap_result = child.wait();

        assert_eq!(wait_result, 0, "waitid(WNOWAIT) failed");
        assert!(reap_result.is_ok(), "failed to reap test child");
        match task_result.expect("task result after successful waitid") {
            Err(Error::ProcessNotFound { pid: error_pid }) => assert_eq!(error_pid, pid),
            Err(error) => panic!("unreaped child should be gone, got {error:?}"),
            Ok(_) => panic!("unreaped child unexpectedly yielded a task port"),
        }
    }

    #[test]
    fn test_format_procargs_skips_executable_path() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&(3 as libc::c_int).to_ne_bytes());
        bytes.extend_from_slice(b"/usr/bin/python3\0\0\0python3\0-c\0print(1)\0ignored\0");

        assert_eq!(
            format_procargs(&bytes),
            Some("python3 -c print(1)".to_string())
        );
        assert_eq!(format_procargs(&[]), None);
        assert_eq!(format_procargs(&(0 as libc::c_int).to_ne_bytes()), None);
    }

    #[test]
    fn test_procargs_environment_starts_after_argv() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&(2 as libc::c_int).to_ne_bytes());
        bytes.extend_from_slice(b"/usr/bin/python3\0\0python3\0script.py\0DEPLOYMENT=prod\0");
        let (argc, mut cursor) = procargs_argv_start(&bytes).unwrap();
        for _ in 0..argc {
            cursor += bytes[cursor..].iter().position(|byte| *byte == 0).unwrap() + 1;
        }
        assert_eq!(
            crate::process::environment_variables_from_nul_separated(
                &bytes[cursor..],
                &["DEPLOYMENT"],
            )
            .into_iter()
            .map(Result::unwrap)
            .collect::<Vec<_>>(),
            [Some("prod".to_string())]
        );
    }

    #[test]
    fn test_mach_vm_error_maps_kern_returns_to_errno() {
        for (kr, errno) in [
            (KERN_PROTECTION_FAILURE, libc::EACCES),
            (KERN_NO_ACCESS, libc::EACCES),
            (KERN_FAILURE, libc::EACCES),
            (KERN_INVALID_TASK, libc::EACCES),
            (KERN_CODESIGN_ERROR, libc::EACCES),
            (KERN_INVALID_ADDRESS, libc::EFAULT),
            (KERN_INVALID_ARGUMENT, libc::EFAULT),
            (KERN_TERMINATED, libc::ESRCH),
        ] {
            let err = mach_vm_error("mach_vm_read_overwrite", kr);
            assert_eq!(
                err.raw_os_error(),
                Some(errno),
                "kern_return {kr} should map to errno {errno}"
            );
        }
    }

    #[test]
    fn test_mach_vm_permission_errno_surfaces_through_process_error() {
        let err = Error::memory_read(
            0x1234,
            8,
            mach_vm_error("mach_vm_read_overwrite", KERN_INVALID_TASK),
        );

        assert!(err.is_permission_denied());
    }
}

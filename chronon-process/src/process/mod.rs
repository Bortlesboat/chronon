//! Process memory abstraction for reading from remote processes.

mod attach;
pub use attach::ProcessAttachOptions;

#[cfg(target_os = "linux")]
pub mod linux;

#[cfg(target_os = "linux")]
pub mod corefile;

#[cfg(target_os = "macos")]
pub mod macos;

use crate::types::address::RemoteAddress;
use crate::types::error::{Error, Result};
use bytemuck::Pod;
use nix::unistd::Pid;
use std::collections::HashMap;
use std::mem;

pub(crate) fn environment_variables_from_nul_separated(
    bytes: &[u8],
    names: &[&str],
) -> Vec<Result<Option<String>>> {
    let mut unresolved = HashMap::<&[u8], Vec<usize>>::new();
    for (index, name) in names.iter().enumerate() {
        unresolved.entry(name.as_bytes()).or_default().push(index);
    }
    let mut values = (0..names.len()).map(|_| Ok(None)).collect::<Vec<_>>();
    for entry in bytes.split(|byte| *byte == 0) {
        let Some(separator) = entry.iter().position(|byte| *byte == b'=') else {
            continue;
        };
        let Some(indices) = unresolved.remove(&entry[..separator]) else {
            continue;
        };
        match std::str::from_utf8(&entry[separator + 1..]) {
            Ok(value) => {
                for index in indices {
                    values[index] = Ok(Some(value.to_owned()));
                }
            }
            Err(_) => {
                for index in indices {
                    values[index] = Err(Error::InvalidData(format!(
                        "target environment variable `{}` is not valid UTF-8",
                        names[index]
                    )));
                }
            }
        }
        if unresolved.is_empty() {
            break;
        }
    }
    values
}

/// Read each non-empty range with one [`ProcessMemory::read`] call apiece.
fn read_each<P: ProcessMemory + ?Sized>(handle: &P, reads: &mut [RemoteRead<'_>]) -> Result<()> {
    for read in reads.iter_mut() {
        if !read.buf.is_empty() {
            handle.read(read.addr, read.buf)?;
        }
    }
    Ok(())
}

/// One remote-memory read request for [`ProcessMemory::read_vectored`].
pub struct RemoteRead<'a> {
    addr: RemoteAddress,
    buf: &'a mut [u8],
}

impl<'a> RemoteRead<'a> {
    #[must_use]
    pub fn new(addr: RemoteAddress, buf: &'a mut [u8]) -> Self {
        Self { addr, buf }
    }
}

/// Trait for reading memory from a remote process.
///
/// This trait abstracts the platform-specific details of reading memory
/// from another process. Implementations must be able to read arbitrary
/// byte ranges from the target process's address space.
pub trait ProcessMemory {
    /// Read bytes from the target process at the given address.
    ///
    /// # Errors
    /// Returns an error if the memory read fails (invalid address, permission denied, etc.).
    fn read(&self, addr: RemoteAddress, buf: &mut [u8]) -> Result<()>;

    /// Read several independent remote ranges.
    ///
    /// Backends may batch these into a single platform call. The default
    /// implementation preserves the semantics of calling [`Self::read`] for
    /// each request in order.
    ///
    /// # Errors
    /// Returns an error if any memory read fails.
    fn read_vectored(&self, reads: &mut [RemoteRead<'_>]) -> Result<()> {
        read_each(self, reads)
    }

    /// Read as much as is mapped at `addr`, returning how many bytes landed.
    ///
    /// Unlike [`Self::read`], a short read is success. Callers that walk a
    /// stack rely on this: they ask for the whole stack knowing the tail may
    /// be unmapped, and take whatever comes back. Backends that cannot report
    /// a partial length treat a successful read as the full buffer.
    ///
    /// # Errors
    /// Returns an error only if nothing could be read at all.
    fn read_partial(&self, addr: RemoteAddress, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.read(addr, buf).map(|()| buf.len())
    }

    /// Write bytes to the target process at the given address.
    ///
    /// # Errors
    /// Returns an error if the memory write fails (invalid address, permission denied, etc.).
    fn write(&self, addr: RemoteAddress, data: &[u8]) -> Result<()>;

    /// Get the process ID.
    fn pid(&self) -> Pid;

    /// Construction-time attach options for a live process, if applicable.
    fn attach_options(&self) -> Option<ProcessAttachOptions> {
        None
    }

    /// Read a value of type T from the target process.
    ///
    /// # Errors
    /// Returns an error if the underlying memory read fails.
    fn read_value<T: Copy + Pod>(&self, addr: RemoteAddress) -> Result<T> {
        let size = mem::size_of::<T>();
        // Use stack buffer for small reads to avoid heap allocation
        if size <= 64 {
            let mut buf = [0u8; 64];
            self.read(addr, &mut buf[..size])?;
            Ok(bytemuck::pod_read_unaligned(&buf[..size]))
        } else {
            let mut buf = vec![0u8; size];
            self.read(addr, &mut buf)?;
            Ok(bytemuck::pod_read_unaligned(&buf))
        }
    }

    /// Read a pointer-sized value, returning as `RemoteAddress`.
    ///
    /// # Errors
    /// Returns an error if the underlying memory read fails.
    fn read_ptr(&self, addr: RemoteAddress) -> Result<RemoteAddress> {
        Ok(RemoteAddress::new(self.read_value::<usize>(addr)?))
    }

    /// Read a u64 value from the target process.
    ///
    /// # Errors
    /// Returns an error if the underlying memory read fails.
    fn read_u64(&self, addr: RemoteAddress) -> Result<u64> {
        self.read_value::<u64>(addr)
    }

    /// Read memory and return as `Vec<u8>`.
    ///
    /// # Errors
    /// Returns an error if the underlying memory read fails.
    fn read_memory(&self, addr: RemoteAddress, len: usize) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; len];
        self.read(addr, &mut buf)?;
        Ok(buf)
    }

    /// Get the Mach task port for the process (macOS only).
    #[cfg(target_os = "macos")]
    fn task(&self) -> mach2::mach_types::task_t;
}

/// Platform-agnostic process handle.
#[derive(Clone)]
pub enum Process {
    #[cfg(target_os = "linux")]
    Linux(linux::LinuxProcess),
    #[cfg(target_os = "linux")]
    CoreFile(corefile::CoreFileProcess),
    #[cfg(target_os = "macos")]
    MacOS(macos::MacOSProcess),
}

impl ProcessMemory for Process {
    fn read(&self, addr: RemoteAddress, buf: &mut [u8]) -> Result<()> {
        match self {
            #[cfg(target_os = "linux")]
            Process::Linux(p) => p.read(addr, buf),
            #[cfg(target_os = "linux")]
            Process::CoreFile(p) => p.read(addr, buf),
            #[cfg(target_os = "macos")]
            Process::MacOS(p) => p.read(addr, buf),
        }
    }

    fn attach_options(&self) -> Option<ProcessAttachOptions> {
        match self {
            #[cfg(target_os = "linux")]
            Process::Linux(p) => p.attach_options(),
            #[cfg(target_os = "linux")]
            Process::CoreFile(p) => p.attach_options(),
            #[cfg(target_os = "macos")]
            Process::MacOS(p) => p.attach_options(),
        }
    }

    fn read_vectored(&self, reads: &mut [RemoteRead<'_>]) -> Result<()> {
        match self {
            #[cfg(target_os = "linux")]
            Process::Linux(p) => p.read_vectored(reads),
            #[cfg(target_os = "linux")]
            Process::CoreFile(p) => p.read_vectored(reads),
            #[cfg(target_os = "macos")]
            Process::MacOS(p) => p.read_vectored(reads),
        }
    }

    fn read_partial(&self, addr: RemoteAddress, buf: &mut [u8]) -> Result<usize> {
        match self {
            #[cfg(target_os = "linux")]
            Process::Linux(p) => p.read_partial(addr, buf),
            #[cfg(target_os = "linux")]
            Process::CoreFile(p) => p.read_partial(addr, buf),
            #[cfg(target_os = "macos")]
            Process::MacOS(p) => p.read_partial(addr, buf),
        }
    }

    fn write(&self, addr: RemoteAddress, data: &[u8]) -> Result<()> {
        match self {
            #[cfg(target_os = "linux")]
            Process::Linux(p) => p.write(addr, data),
            #[cfg(target_os = "linux")]
            Process::CoreFile(p) => p.write(addr, data),
            #[cfg(target_os = "macos")]
            Process::MacOS(p) => p.write(addr, data),
        }
    }

    fn pid(&self) -> Pid {
        match self {
            #[cfg(target_os = "linux")]
            Process::Linux(p) => p.pid(),
            #[cfg(target_os = "linux")]
            Process::CoreFile(p) => p.pid(),
            #[cfg(target_os = "macos")]
            Process::MacOS(p) => p.pid(),
        }
    }

    #[cfg(target_os = "macos")]
    fn task(&self) -> mach2::mach_types::task_t {
        match self {
            Process::MacOS(p) => ProcessMemory::task(p),
        }
    }
}

impl Process {
    /// Get a shared reference to the owned Mach task port (macOS only).
    ///
    #[cfg(target_os = "macos")]
    pub fn task_port(&self) -> &std::sync::Arc<macos::OwnedMachPort> {
        match self {
            Process::MacOS(p) => p.task_port(),
        }
    }
}

/// Create a process handle for the given PID.
///
/// # Errors
/// Returns an error if attaching to the process fails (permission denied, process not found, etc.).
#[cfg(target_os = "linux")]
pub fn attach(pid: Pid) -> Result<Process> {
    Ok(Process::Linux(linux::LinuxProcess::new(pid.as_raw())?))
}

/// Create a process handle for the given PID.
///
/// # Errors
/// Returns an error if attaching to the process fails (permission denied, process not found, etc.).
#[cfg(target_os = "macos")]
pub fn attach(pid: Pid) -> Result<Process> {
    Ok(Process::MacOS(macos::MacOSProcess::new(pid.as_raw())?))
}

#[cfg(target_os = "linux")]
/// Read selected environment variables from a live process in `names` order.
///
/// The outer error reports a failure to read the target environment. Each
/// inner error applies only to the corresponding selected value.
///
/// # Errors
/// Returns an outer error if the target environment cannot be read.
pub fn environment_variables(pid: i32, names: &[&str]) -> Result<Vec<Result<Option<String>>>> {
    linux::environment_variables(pid, names)
}

#[cfg(target_os = "macos")]
/// Read selected environment variables from a live process in `names` order.
///
/// The outer error reports a failure to read the target environment. Each
/// inner error applies only to the corresponding selected value.
///
/// # Errors
/// Returns an outer error if the target environment cannot be read.
pub fn environment_variables(pid: i32, names: &[&str]) -> Result<Vec<Result<Option<String>>>> {
    macos::environment_variables(pid, names)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn environment_variables(_pid: i32, names: &[&str]) -> Result<Vec<Result<Option<String>>>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    Err(Error::RuntimeError(
        "reading target environment variables is unsupported on this platform".to_string(),
    ))
}

/// Read the command line of a live process, or `None` if it is gone, has an
/// empty command line, or the platform is unsupported.
#[must_use]
pub fn command_line(pid: i32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        linux::command_line(pid).ok().flatten()
    }
    #[cfg(target_os = "macos")]
    {
        macos::command_line(pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// Resolve the executable path of a live process.
///
/// # Errors
/// Returns an error if the platform cannot read the executable path.
pub fn executable_path(pid: i32) -> Result<Option<std::path::PathBuf>> {
    #[cfg(target_os = "linux")]
    {
        linux::executable_path(pid)
    }
    #[cfg(target_os = "macos")]
    {
        macos::executable_path(pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        Ok(None)
    }
}

/// Resolve the user a live process runs as, as a name (falling back to the
/// numeric uid), or `None` if the owner can't be determined.
///
/// This is the owner of the *target*, not the profiler's own user, so a
/// cross-user attach records who was profiled rather than who ran the profiler.
/// Only implemented on Linux; returns `None` elsewhere.
#[must_use]
pub fn process_owner(pid: i32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let uid = linux::process_owner_uid(pid)?;
        let name = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
            .ok()
            .flatten()
            .map(|user| user.name)
            .filter(|name| !name.is_empty());
        Some(name.unwrap_or_else(|| uid.to_string()))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn process_owner_is_none_for_absent_pid() {
        assert_eq!(process_owner(i32::MAX), None);
    }
}

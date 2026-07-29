//! Process memory abstraction for reading from remote processes.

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
use std::cell::RefCell;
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
pub(crate) fn read_each<P: ProcessMemory + ?Sized>(
    handle: &P,
    reads: &mut [RemoteRead<'_>],
) -> Result<()> {
    for read in reads.iter_mut() {
        if !read.is_empty() {
            handle.read(read.addr, read.buf)?;
        }
    }
    Ok(())
}

/// One remote-memory read request for [`ProcessMemory::read_vectored`].
pub struct RemoteRead<'a> {
    pub(crate) addr: RemoteAddress,
    pub(crate) buf: &'a mut [u8],
}

impl<'a> RemoteRead<'a> {
    #[must_use]
    pub fn new(addr: RemoteAddress, buf: &'a mut [u8]) -> Self {
        Self { addr, buf }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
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

    /// Write bytes to the target process at the given address.
    ///
    /// # Errors
    /// Returns an error if the memory write fails (invalid address, permission denied, etc.).
    fn write(&self, addr: RemoteAddress, data: &[u8]) -> Result<()>;

    /// Get the process ID.
    fn pid(&self) -> Pid;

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

    /// Read a u32 value from the target process.
    ///
    /// # Errors
    /// Returns an error if the underlying memory read fails.
    fn read_u32(&self, addr: RemoteAddress) -> Result<u32> {
        self.read_value::<u32>(addr)
    }

    /// Read a u16 value from the target process.
    ///
    /// # Errors
    /// Returns an error if the underlying memory read fails.
    fn read_u16(&self, addr: RemoteAddress) -> Result<u16> {
        self.read_value::<u16>(addr)
    }

    /// Read a u8 value from the target process.
    ///
    /// # Errors
    /// Returns an error if the underlying memory read fails.
    fn read_u8(&self, addr: RemoteAddress) -> Result<u8> {
        self.read_value::<u8>(addr)
    }

    /// Read a `Py_ssize_t` (isize) value from the target process.
    ///
    /// # Errors
    /// Returns an error if the underlying memory read fails.
    fn read_isize(&self, addr: RemoteAddress) -> Result<isize> {
        self.read_value::<isize>(addr)
    }

    /// Write a value of type T to the target process.
    ///
    /// # Errors
    /// Returns an error if the underlying memory write fails.
    fn write_value<T: Copy + Pod>(&self, addr: RemoteAddress, value: T) -> Result<()> {
        self.write(addr, bytemuck::bytes_of(&value))
    }

    /// Write a pointer-sized value to the target process.
    ///
    /// # Errors
    /// Returns an error if the underlying memory write fails.
    fn write_ptr(&self, addr: RemoteAddress, value: RemoteAddress) -> Result<()> {
        self.write_value::<usize>(addr, value.as_usize())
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

    /// Read `len` bytes into `out`, growing/shrinking `out` to exactly `len`
    /// bytes before reading. Reuses the existing backing allocation when the
    /// capacity is already sufficient, avoiding a fresh heap allocation on the
    /// hot per-sample path.
    ///
    /// # Errors
    /// Returns an error if the underlying memory read fails.
    fn read_memory_into(&self, addr: RemoteAddress, len: usize, out: &mut Vec<u8>) -> Result<()> {
        out.resize(len, 0);
        self.read(addr, out)
    }

    /// Write memory to the target process.
    ///
    /// # Errors
    /// Returns an error if the underlying memory write fails.
    fn write_memory(&self, addr: RemoteAddress, data: &[u8]) -> Result<()> {
        self.write(addr, data)
    }

    /// Get the Mach task port for the process (macOS only).
    #[cfg(target_os = "macos")]
    fn task(&self) -> mach2::mach_types::task_t;
}

/// A mock process for testing.
#[derive(Default)]
pub struct MockProcess {
    /// Memory contents, keyed by address.
    memory: RefCell<HashMap<usize, Vec<u8>>>,
    /// Process ID to report.
    pid: i32,
}

impl Clone for MockProcess {
    fn clone(&self) -> Self {
        Self {
            memory: RefCell::new(self.memory.borrow().clone()),
            pid: self.pid,
        }
    }
}

impl MockProcess {
    /// Create a new mock process.
    #[must_use]
    pub fn new(pid: i32) -> Self {
        Self {
            memory: RefCell::new(HashMap::new()),
            pid,
        }
    }

    /// Write data to a specific address in the mock memory (for test setup).
    pub fn set_memory(&self, addr: usize, data: &[u8]) {
        self.memory.borrow_mut().insert(addr, data.to_vec());
    }

    /// Write a value to a specific address (for test setup).
    pub fn set_value<T: Copy + Pod>(&self, addr: usize, value: T) {
        self.set_memory(addr, bytemuck::bytes_of(&value));
    }

    /// Write a contiguous memory region (for test setup).
    pub fn set_region(&self, base_addr: usize, data: &[u8]) {
        self.set_memory(base_addr, data);
    }
}

impl ProcessMemory for MockProcess {
    fn read(&self, addr: RemoteAddress, buf: &mut [u8]) -> Result<()> {
        let addr = addr.as_usize();
        let memory = self.memory.borrow();

        if let Some(data) = memory.get(&addr) {
            if data.len() >= buf.len() {
                buf.copy_from_slice(&data[..buf.len()]);
                return Ok(());
            }
        }

        // Linear scan is acceptable for MockProcess (test-only code with few regions)
        for (&base, data) in memory.iter() {
            if addr >= base && addr < base + data.len() {
                let offset = addr - base;
                let available = data.len() - offset;
                if available >= buf.len() {
                    buf.copy_from_slice(&data[offset..offset + buf.len()]);
                    return Ok(());
                }
            }
        }

        Err(Error::MemoryRead {
            address: addr,
            size: buf.len(),
            source: std::io::Error::from_raw_os_error(libc::EFAULT),
        })
    }

    fn write(&self, addr: RemoteAddress, data: &[u8]) -> Result<()> {
        let addr = addr.as_usize();
        let mut memory = self.memory.borrow_mut();

        for (&base, existing) in memory.iter_mut() {
            if addr >= base && addr < base + existing.len() {
                let offset = addr - base;
                let available = existing.len() - offset;
                if available >= data.len() {
                    existing[offset..offset + data.len()].copy_from_slice(data);
                    return Ok(());
                }
            }
        }

        memory.insert(addr, data.to_vec());
        Ok(())
    }

    fn pid(&self) -> Pid {
        Pid::from_raw(self.pid)
    }

    #[cfg(target_os = "macos")]
    fn task(&self) -> mach2::mach_types::task_t {
        0 // Mock doesn't have a real task port
    }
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
    /// Mock process for testing.
    Mock(MockProcess),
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
            Process::Mock(p) => p.read(addr, buf),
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
            Process::Mock(p) => p.read_vectored(reads),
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
            Process::Mock(p) => p.write(addr, data),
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
            Process::Mock(p) => p.pid(),
        }
    }

    #[cfg(target_os = "macos")]
    fn task(&self) -> mach2::mach_types::task_t {
        match self {
            Process::MacOS(p) => p.task(),
            Process::Mock(_) => 0,
        }
    }
}

impl Process {
    /// Get a shared reference to the owned Mach task port (macOS only).
    ///
    /// Returns `None` for mock processes.
    #[cfg(target_os = "macos")]
    pub fn task_port(&self) -> Option<&std::sync::Arc<macos::OwnedMachPort>> {
        match self {
            Process::MacOS(p) => Some(p.task_port()),
            Process::Mock(_) => None,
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

/// Read one environment variable from a live target process.
///
/// # Errors
/// Returns an error if the target's environment cannot be read, the value is
/// not valid UTF-8, or the current platform is unsupported.
#[cfg(target_os = "linux")]
pub fn environment_variable(pid: i32, name: &str) -> Result<Option<String>> {
    linux::environment_variable(pid, name)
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

/// Read one environment variable from a live target process.
///
/// # Errors
/// Returns an error if the target's environment cannot be read, the value is
/// not valid UTF-8, or the current platform is unsupported.
#[cfg(target_os = "macos")]
pub fn environment_variable(pid: i32, name: &str) -> Result<Option<String>> {
    macos::environment_variable(pid, name)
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

/// Read one environment variable from a live target process.
///
/// # Errors
/// Returns an error if the target's environment cannot be read, the value is
/// not valid UTF-8, or the current platform is unsupported.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn environment_variable(_pid: i32, _name: &str) -> Result<Option<String>> {
    Err(Error::RuntimeError(
        "reading target environment variables is unsupported on this platform".to_string(),
    ))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn process_owner_is_none_for_absent_pid() {
        assert_eq!(process_owner(i32::MAX), None);
    }

    #[test]
    fn test_mock_process_basic() {
        let mock = MockProcess::new(1234);
        assert_eq!(mock.pid(), Pid::from_raw(1234));

        mock.set_memory(0x1000, &[1, 2, 3, 4]);

        let mut buf = [0u8; 4];
        mock.read(RemoteAddress::new(0x1000), &mut buf).unwrap();
        assert_eq!(buf, [1, 2, 3, 4]);
    }

    #[test]
    fn test_mock_process_value() {
        let mock = MockProcess::new(1234);
        mock.set_value::<u64>(0x2000, 0x1234_5678_9ABC_DEF0);
        let val: u64 = mock.read_value(RemoteAddress::new(0x2000)).unwrap();
        assert_eq!(val, 0x1234_5678_9ABC_DEF0);
    }

    #[test]
    fn test_mock_process_region() {
        let mock = MockProcess::new(1234);
        let data = vec![0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF];
        mock.set_region(0x3000, &data);

        let mut buf = [0u8; 2];
        mock.read(RemoteAddress::new(0x3002), &mut buf).unwrap();
        assert_eq!(buf, [0xCC, 0xDD]);
    }

    #[test]
    fn test_mock_process_invalid_read() {
        let mock = MockProcess::new(1234);
        let mut buf = [0u8; 4];
        let result = mock.read(RemoteAddress::new(0x9999), &mut buf);
        assert!(result.is_err());
    }

    #[test]
    fn test_process_memory_trait_methods() {
        let mock = MockProcess::new(1234);

        mock.set_value::<u64>(0x1000, 0x1234_5678_90AB_CDEF);
        mock.set_value::<u32>(0x1008, 0xDEAD_BEEF);
        mock.set_value::<u16>(0x100C, 0xCAFE);
        mock.set_value::<u8>(0x100E, 0x42);

        assert_eq!(
            mock.read_u64(RemoteAddress::new(0x1000)).unwrap(),
            0x1234_5678_90AB_CDEF
        );
        assert_eq!(
            mock.read_u32(RemoteAddress::new(0x1008)).unwrap(),
            0xDEAD_BEEF
        );
        assert_eq!(mock.read_u16(RemoteAddress::new(0x100C)).unwrap(), 0xCAFE);
        assert_eq!(mock.read_u8(RemoteAddress::new(0x100E)).unwrap(), 0x42);
        assert_eq!(
            mock.read_ptr(RemoteAddress::new(0x1000)).unwrap(),
            RemoteAddress::new(0x1234_5678_90AB_CDEF)
        );
    }
}

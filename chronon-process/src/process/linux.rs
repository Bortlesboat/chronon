//! Linux-specific process memory reading implementation.

use crate::process::{read_each, ProcessMemory, RemoteRead};
use crate::types::address::RemoteAddress;
use crate::types::error::{Error, Result};
use nix::sys::uio::{process_vm_readv, process_vm_writev, RemoteIoVec};
use smallvec::SmallVec;
use std::cell::{RefCell, RefMut};
use std::fs::{File, OpenOptions};
use std::io::{IoSlice, IoSliceMut, Read, Seek, SeekFrom, Write};

/// Map I/O errors from /proc file operations to appropriate Error types.
#[inline]
fn map_proc_file_error(pid: i32, e: std::io::Error) -> Error {
    if e.kind() == std::io::ErrorKind::NotFound {
        Error::ProcessNotFound { pid }
    } else if e.kind() == std::io::ErrorKind::PermissionDenied {
        Error::permission_denied(format!("pid {pid}"))
    } else {
        Error::Io(e)
    }
}

/// A handle to a Linux process for memory reading.
pub struct LinuxProcess {
    /// Target process ID.
    pid: i32,
    /// File handle for /proc/[pid]/mem (fallback method).
    mem_file: RefCell<Option<(File, bool)>>,
    /// Whether to use the fallback method.
    use_fallback: RefCell<bool>,
}

impl Clone for LinuxProcess {
    fn clone(&self) -> Self {
        Self {
            pid: self.pid,
            // Reset file handles on clone - they will be lazily re-opened if needed
            mem_file: RefCell::new(None),
            use_fallback: RefCell::new(*self.use_fallback.borrow()),
        }
    }
}

impl LinuxProcess {
    /// Attach to a process by PID.
    ///
    /// This does not actually attach via ptrace: it just sets up
    /// the structures needed to read memory. The actual read will
    /// fail if permissions are insufficient.
    ///
    /// # Errors
    /// Returns an error if the process does not exist.
    pub fn new(pid: i32) -> Result<Self> {
        let proc_path = format!("/proc/{pid}");
        if !std::path::Path::new(&proc_path).exists() {
            return Err(Error::ProcessNotFound { pid });
        }

        Ok(Self {
            pid,
            mem_file: RefCell::new(None),
            use_fallback: RefCell::new(false),
        })
    }

    fn mem_file(&self, need_write: bool) -> Result<RefMut<'_, (File, bool)>> {
        let mut mem_file = self.mem_file.borrow_mut();
        let should_open = match mem_file.as_ref() {
            Some((_, writable)) => need_write && !writable,
            None => true,
        };
        if should_open {
            let path = format!("/proc/{}/mem", self.pid);
            let file = OpenOptions::new()
                .read(true)
                .write(need_write)
                .open(&path)
                .map_err(|e| map_proc_file_error(self.pid, e))?;
            *mem_file = Some((file, need_write));
        }
        RefMut::filter_map(mem_file, Option::as_mut)
            .map_err(|_| Error::ProcessMemoryFileUnavailable)
    }

    fn with_enosys_fallback<T>(
        &self,
        primary: Result<T>,
        fallback: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        match primary {
            Err(Error::MemoryRead { ref source, .. } | Error::MemoryWrite { ref source, .. })
                if source.raw_os_error() == Some(libc::ENOSYS) =>
            {
                *self.use_fallback.borrow_mut() = true;
                fallback()
            }
            result => result,
        }
    }

    /// Read using `process_vm_readv` (primary method).
    fn read_via_process_vm_readv(&self, addr: usize, buf: &mut [u8]) -> Result<()> {
        let buf_len = buf.len();
        let nix_pid = nix::unistd::Pid::from_raw(self.pid);

        let mut total_read = 0usize;

        while total_read < buf_len {
            let remaining = buf_len - total_read;
            let current_addr = addr + total_read;

            let mut local_iov = [IoSliceMut::new(&mut buf[total_read..])];
            let remote_iov = [RemoteIoVec {
                base: current_addr,
                len: remaining,
            }];

            let bytes_read =
                process_vm_readv(nix_pid, &mut local_iov, &remote_iov).map_err(|e| {
                    Error::MemoryRead {
                        address: current_addr,
                        size: remaining,
                        source: std::io::Error::from(e),
                    }
                })?;

            if bytes_read == 0 {
                // Zero bytes read but no error means we hit an unmapped region
                return Err(Error::MemoryRead {
                    address: current_addr,
                    size: remaining,
                    source: std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "read returned 0 bytes (unmapped memory)",
                    ),
                });
            }

            total_read += bytes_read;
        }

        Ok(())
    }

    /// Read several independent ranges using one `process_vm_readv` call.
    fn read_vectored_via_process_vm_readv(&self, reads: &mut [RemoteRead<'_>]) -> Result<()> {
        let mut nonempty_count: usize = 0;
        let mut first_addr: usize = 0;
        let mut total_len: usize = 0;
        for read in reads.iter() {
            if read.is_empty() {
                continue;
            }
            if nonempty_count == 0 {
                first_addr = read.addr.as_usize();
            }
            nonempty_count += 1;
            total_len += read.len();
        }

        if nonempty_count == 0 {
            return Ok(());
        }

        // Kernel caps iovec count at UIO_MAXIOV; fall back to per-range reads
        // when callers pass more than the syscall can ingest in one batch.
        if nonempty_count > libc::UIO_MAXIOV as usize {
            return read_each(self, reads);
        }

        let nix_pid = nix::unistd::Pid::from_raw(self.pid);
        let bytes_read = {
            let mut local_iov: SmallVec<[IoSliceMut<'_>; 4]> = SmallVec::new();
            let mut remote_iov: SmallVec<[RemoteIoVec; 4]> = SmallVec::new();
            for read in reads.iter_mut().filter(|read| !read.is_empty()) {
                remote_iov.push(RemoteIoVec {
                    base: read.addr.as_usize(),
                    len: read.buf.len(),
                });
                local_iov.push(IoSliceMut::new(read.buf));
            }
            process_vm_readv(nix_pid, local_iov.as_mut_slice(), remote_iov.as_slice()).map_err(
                |e| Error::MemoryRead {
                    address: first_addr,
                    size: total_len,
                    source: std::io::Error::from(e),
                },
            )?
        };

        if bytes_read == total_len {
            return Ok(());
        }

        // process_vm_readv may short-read around an invalid iovec without
        // surfacing which one failed; re-read individually to expose the bad range.
        read_each(self, reads)
    }

    /// Read using /proc/[pid]/mem (fallback method).
    fn read_via_proc_mem(&self, addr: usize, buf: &mut [u8]) -> Result<()> {
        let mut mem_file = self.mem_file(false)?;
        let file = &mut mem_file.0;

        file.seek(SeekFrom::Start(addr as u64))
            .map_err(|e| Error::MemoryRead {
                address: addr,
                size: buf.len(),
                source: e,
            })?;

        file.read_exact(buf).map_err(|e| Error::MemoryRead {
            address: addr,
            size: buf.len(),
            source: e,
        })?;

        Ok(())
    }

    /// Write using `process_vm_writev` (primary method).
    fn write_via_process_vm_writev(&self, addr: usize, data: &[u8]) -> Result<()> {
        let data_len = data.len();
        let nix_pid = nix::unistd::Pid::from_raw(self.pid);

        let mut total_written = 0usize;

        while total_written < data_len {
            let remaining = data_len - total_written;
            let current_addr = addr + total_written;

            let local_iov = [IoSlice::new(&data[total_written..])];
            let remote_iov = [RemoteIoVec {
                base: current_addr,
                len: remaining,
            }];

            let bytes_written =
                process_vm_writev(nix_pid, &local_iov, &remote_iov).map_err(|e| {
                    Error::MemoryWrite {
                        address: current_addr,
                        size: remaining,
                        source: std::io::Error::from(e),
                    }
                })?;

            if bytes_written == 0 {
                // Zero bytes written but no error means we hit an unmapped region
                return Err(Error::MemoryWrite {
                    address: current_addr,
                    size: remaining,
                    source: std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "write returned 0 bytes (unmapped memory)",
                    ),
                });
            }

            total_written += bytes_written;
        }

        Ok(())
    }

    /// Write using /proc/[pid]/mem (fallback method).
    fn write_via_proc_mem(&self, addr: usize, data: &[u8]) -> Result<()> {
        let mut mem_file = self.mem_file(true)?;
        let file = &mut mem_file.0;

        file.seek(SeekFrom::Start(addr as u64))
            .map_err(|e| Error::MemoryWrite {
                address: addr,
                size: data.len(),
                source: e,
            })?;

        file.write_all(data).map_err(|e| Error::MemoryWrite {
            address: addr,
            size: data.len(),
            source: e,
        })?;

        Ok(())
    }
}

fn format_nul_separated_cmdline(bytes: &[u8]) -> Option<String> {
    let end = bytes.iter().rposition(|&b| b != 0)? + 1;
    let command_line = String::from_utf8_lossy(&bytes[..end]).replace('\0', " ");
    (!command_line.is_empty()).then_some(command_line)
}

pub fn command_line(pid: i32) -> Result<Option<String>> {
    let bytes = match std::fs::read(format!("/proc/{pid}/cmdline")) {
        Ok(bytes) => bytes,
        Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => {
            return Ok(None);
        }
        Err(error) => {
            return Err(
                Error::Io(error).with_context(format!("failed to read command line for pid {pid}"))
            );
        }
    };
    Ok(format_nul_separated_cmdline(&bytes))
}

/// Resolve the owning uid of a live process from `/proc/<pid>`, or `None` if it
/// is gone or `/proc` is unreadable.
#[must_use]
pub fn process_owner_uid(pid: i32) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(format!("/proc/{pid}"))
        .ok()
        .map(|meta| meta.uid())
}

/// Resolve the executable path for a process ID.
///
/// # Errors
/// Returns an error when `/proc/<pid>/exe` cannot be read for a reason other
/// than the process exiting.
pub fn executable_path(pid: i32) -> Result<Option<std::path::PathBuf>> {
    match std::fs::read_link(format!("/proc/{pid}/exe")) {
        Ok(path) => Ok(Some(path)),
        Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => Ok(None),
        Err(error) => {
            Err(Error::from(error).with_context(format!("failed to read executable for pid {pid}")))
        }
    }
}

/// Read one environment variable from a live target process.
///
/// # Errors
/// Returns an error when `/proc/<pid>/environ` cannot be read or the selected
/// value is not valid UTF-8.
pub fn environment_variable(pid: i32, name: &str) -> Result<Option<String>> {
    environment_variables(pid, &[name])?
        .into_iter()
        .next()
        .unwrap_or(Ok(None))
}

pub fn environment_variables(pid: i32, names: &[&str]) -> Result<Vec<Result<Option<String>>>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let bytes = std::fs::read(format!("/proc/{pid}/environ"))
        .map_err(|err| map_proc_file_error(pid, err))?;
    Ok(super::environment_variables_from_nul_separated(
        &bytes, names,
    ))
}

impl ProcessMemory for LinuxProcess {
    fn read(&self, addr: RemoteAddress, buf: &mut [u8]) -> Result<()> {
        let addr = addr.as_usize();
        if *self.use_fallback.borrow() {
            return self.read_via_proc_mem(addr, buf);
        }

        let result = self.read_via_process_vm_readv(addr, buf);
        self.with_enosys_fallback(result, || self.read_via_proc_mem(addr, buf))
    }

    fn read_vectored(&self, reads: &mut [RemoteRead<'_>]) -> Result<()> {
        if *self.use_fallback.borrow() {
            return read_each(self, reads);
        }

        let result = self.read_vectored_via_process_vm_readv(reads);
        self.with_enosys_fallback(result, || read_each(self, reads))
    }

    fn write(&self, addr: RemoteAddress, data: &[u8]) -> Result<()> {
        let addr = addr.as_usize();
        if *self.use_fallback.borrow() {
            return self.write_via_proc_mem(addr, data);
        }

        let result = self.write_via_process_vm_writev(addr, data);
        self.with_enosys_fallback(result, || self.write_via_proc_mem(addr, data))
    }

    fn pid(&self) -> nix::unistd::Pid {
        nix::unistd::Pid::from_raw(self.pid)
    }
}

impl Drop for LinuxProcess {
    fn drop(&mut self) {
        self.mem_file.borrow_mut().take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_linux_process_nonexistent() {
        let result = LinuxProcess::new(999_999_999);
        assert!(matches!(result, Err(Error::ProcessNotFound { .. })));
    }

    #[test]
    fn test_linux_process_self() {
        let pid = i32::try_from(std::process::id()).expect("pid must fit in i32");
        let process = LinuxProcess::new(pid).unwrap();
        assert_eq!(process.pid(), nix::unistd::Pid::from_raw(pid));
    }

    #[test]
    fn test_linux_process_read_self() {
        let pid = i32::try_from(std::process::id()).expect("pid must fit in i32");
        let process = LinuxProcess::new(pid).unwrap();

        // Read some known data from our own memory
        let test_data: u64 = 0x1234_5678_9ABC_DEF0;
        let addr = RemoteAddress::new((&raw const test_data) as usize);

        let value: u64 = process.read_value(addr).unwrap();
        assert_eq!(value, test_data);
    }

    #[test]
    fn test_linux_process_read_vectored_self() {
        let pid = i32::try_from(std::process::id()).expect("pid must fit in i32");
        let process = LinuxProcess::new(pid).unwrap();

        let first: u64 = 0x0123_4567_89AB_CDEF;
        let second: u32 = 0xDEAD_BEEF;
        let mut first_buf = [0u8; std::mem::size_of::<u64>()];
        let mut empty_buf = [];
        let mut second_buf = [0u8; std::mem::size_of::<u32>()];

        let mut reads = [
            RemoteRead::new(
                RemoteAddress::new((&raw const first) as usize),
                &mut first_buf,
            ),
            RemoteRead::new(RemoteAddress::new(0x1234), &mut empty_buf),
            RemoteRead::new(
                RemoteAddress::new((&raw const second) as usize),
                &mut second_buf,
            ),
        ];

        process.read_vectored(&mut reads).unwrap();

        assert_eq!(u64::from_ne_bytes(first_buf), first);
        assert_eq!(u32::from_ne_bytes(second_buf), second);
    }

    #[test]
    fn test_linux_process_read_vectored_invalid_later_range_errors() {
        let pid = i32::try_from(std::process::id()).expect("pid must fit in i32");
        let process = LinuxProcess::new(pid).unwrap();

        let value: u8 = 0x5A;
        let mut valid_buf = [0u8; 1];
        let mut invalid_buf = [0u8; 1];
        let mut reads = [
            RemoteRead::new(
                RemoteAddress::new((&raw const value) as usize),
                &mut valid_buf,
            ),
            RemoteRead::new(RemoteAddress::new(usize::MAX), &mut invalid_buf),
        ];

        let result = process.read_vectored(&mut reads);

        assert!(matches!(result, Err(Error::MemoryRead { .. })));
    }

    #[test]
    fn proc_mem_handle_reopens_for_writes() {
        let pid = i32::try_from(std::process::id()).expect("pid must fit in i32");
        let process = LinuxProcess::new(pid).unwrap();
        let mut value = Box::new(0x1234_5678_9abc_def0_u64.to_ne_bytes());
        let addr = value.as_mut_ptr() as usize;
        let mut readback = [0u8; 8];

        process.read_via_proc_mem(addr, &mut readback).unwrap();
        assert_eq!(readback, *value);
        assert!(!process.mem_file.borrow().as_ref().unwrap().1);

        let replacement = 0xfedc_ba98_7654_3210_u64.to_ne_bytes();
        process.write_via_proc_mem(addr, &replacement).unwrap();
        assert!(process.mem_file.borrow().as_ref().unwrap().1);

        process.read_via_proc_mem(addr, &mut readback).unwrap();
        assert_eq!(readback, replacement);
    }

    #[test]
    fn read_and_write_enosys_errors_use_fallback() {
        let pid = i32::try_from(std::process::id()).expect("pid must fit in i32");
        let process = LinuxProcess::new(pid).unwrap();
        let errors = [
            Error::MemoryRead {
                address: 0x1234,
                size: 8,
                source: std::io::Error::from_raw_os_error(libc::ENOSYS),
            },
            Error::MemoryWrite {
                address: 0x5678,
                size: 4,
                source: std::io::Error::from_raw_os_error(libc::ENOSYS),
            },
        ];

        for error in errors {
            *process.use_fallback.borrow_mut() = false;
            let result = process.with_enosys_fallback::<u8>(Err(error), || Ok(42));
            assert_eq!(result.unwrap(), 42);
            assert!(*process.use_fallback.borrow());
        }
    }

    #[test]
    fn non_enosys_memory_error_is_preserved() {
        let pid = i32::try_from(std::process::id()).expect("pid must fit in i32");
        let process = LinuxProcess::new(pid).unwrap();
        let result = process.with_enosys_fallback::<()>(
            Err(Error::MemoryWrite {
                address: 0x5678,
                size: 4,
                source: std::io::Error::from_raw_os_error(libc::EFAULT),
            }),
            || panic!("fallback must not run"),
        );

        match result {
            Err(Error::MemoryWrite {
                address,
                size,
                source,
            }) => {
                assert_eq!(address, 0x5678);
                assert_eq!(size, 4);
                assert_eq!(source.raw_os_error(), Some(libc::EFAULT));
            }
            _ => panic!("memory write error was not preserved"),
        }
        assert!(!*process.use_fallback.borrow());
    }

    #[test]
    fn test_format_nul_separated_cmdline_joins_args() {
        assert_eq!(
            format_nul_separated_cmdline(b"python\0-c\0print(1)\0"),
            Some("python -c print(1)".to_string())
        );
        assert_eq!(format_nul_separated_cmdline(b""), None);
        assert_eq!(format_nul_separated_cmdline(b"\0\0"), None);
    }

    #[test]
    fn parses_selected_environment_variable() {
        let bytes = b"FIRST=one\0EMPTY=\0WITH_EQUALS=a=b\0";
        assert_eq!(
            crate::process::environment_variables_from_nul_separated(
                bytes,
                &["FIRST", "EMPTY", "WITH_EQUALS", "MISSING"],
            )
            .into_iter()
            .map(Result::unwrap)
            .collect::<Vec<_>>(),
            [
                Some("one".to_string()),
                Some(String::new()),
                Some("a=b".to_string()),
                None,
            ]
        );
    }

    #[test]
    fn invalid_environment_value_does_not_hide_other_values() {
        let values = crate::process::environment_variables_from_nul_separated(
            b"BAD=\xff\0GOOD=value\0",
            &["BAD", "GOOD"],
        );
        assert!(matches!(values[0], Err(Error::InvalidData(_))));
        assert_eq!(values[1].as_ref().unwrap().as_deref(), Some("value"));
    }
}

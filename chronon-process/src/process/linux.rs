//! Linux-specific process memory reading implementation.

use crate::process::ProcessMemory;
use crate::types::address::RemoteAddress;
use crate::types::error::{Error, Result};
use nix::sys::uio::{process_vm_readv, process_vm_writev, RemoteIoVec};
use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::io::{IoSlice, IoSliceMut, Read, Seek, SeekFrom, Write};

/// Map I/O errors from /proc file operations to appropriate Error types.
#[inline]
fn map_proc_file_error(pid: i32, e: std::io::Error) -> Error {
    if e.kind() == std::io::ErrorKind::NotFound {
        Error::ProcessNotFound(format!("pid {pid}"))
    } else if e.kind() == std::io::ErrorKind::PermissionDenied {
        Error::PermissionDenied(format!("pid {pid}"))
    } else {
        Error::Io(e)
    }
}

/// A handle to a Linux process for memory reading.
pub struct LinuxProcess {
    /// Target process ID.
    pid: i32,
    /// File handle for /proc/[pid]/mem (fallback method).
    mem_file: RefCell<Option<File>>,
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
            return Err(Error::ProcessNotFound(format!("pid {pid}")));
        }

        Ok(Self {
            pid,
            mem_file: RefCell::new(None),
            use_fallback: RefCell::new(false),
        })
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
                        source: std::io::Error::from_raw_os_error(e as i32),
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

    /// Read using /proc/[pid]/mem (fallback method).
    fn read_via_proc_mem(&self, addr: usize, buf: &mut [u8]) -> Result<()> {
        let mut mem_file = self.mem_file.borrow_mut();
        if mem_file.is_none() {
            let path = format!("/proc/{}/mem", self.pid);
            let file = File::open(&path).map_err(|e| map_proc_file_error(self.pid, e))?;
            *mem_file = Some(file);
        }

        let file = mem_file.as_mut().unwrap();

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
                        source: std::io::Error::from_raw_os_error(e as i32),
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
        let mut mem_file = self.mem_file.borrow_mut();
        if mem_file.is_none() {
            let path = format!("/proc/{}/mem", self.pid);
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .map_err(|e| map_proc_file_error(self.pid, e))?;
            *mem_file = Some(file);
        }

        let file = mem_file.as_mut().unwrap();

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

impl ProcessMemory for LinuxProcess {
    fn read(&self, addr: RemoteAddress, buf: &mut [u8]) -> Result<()> {
        let _span = tracing::trace_span!(
            "Read remote memory",
            addr = %format_args!("0x{:x}", addr.as_usize()),
            size = buf.len(),
        )
        .entered();
        let addr = addr.as_usize();
        if *self.use_fallback.borrow() {
            return self.read_via_proc_mem(addr, buf);
        }

        match self.read_via_process_vm_readv(addr, buf) {
            Ok(()) => Ok(()),
            Err(Error::MemoryRead { source, .. })
                if source.raw_os_error() == Some(libc::ENOSYS) =>
            {
                // process_vm_readv not available, switch to fallback
                *self.use_fallback.borrow_mut() = true;
                self.read_via_proc_mem(addr, buf)
            }
            Err(e) => Err(e),
        }
    }

    fn write(&self, addr: RemoteAddress, data: &[u8]) -> Result<()> {
        let _span = tracing::trace_span!(
            "Write remote memory",
            addr = %format_args!("0x{:x}", addr.as_usize()),
            size = data.len(),
        )
        .entered();
        let addr = addr.as_usize();
        if *self.use_fallback.borrow() {
            return self.write_via_proc_mem(addr, data);
        }

        match self.write_via_process_vm_writev(addr, data) {
            Ok(()) => Ok(()),
            Err(Error::MemoryWrite { source, .. })
                if source.raw_os_error() == Some(libc::ENOSYS) =>
            {
                // process_vm_writev not available, switch to fallback
                *self.use_fallback.borrow_mut() = true;
                self.write_via_proc_mem(addr, data)
            }
            Err(e) => Err(e),
        }
    }

    fn pid(&self) -> i32 {
        self.pid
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
        assert!(matches!(result, Err(Error::ProcessNotFound(_))));
    }

    #[test]
    fn test_linux_process_self() {
        let pid = i32::try_from(std::process::id()).expect("pid must fit in i32");
        let process = LinuxProcess::new(pid).unwrap();
        assert_eq!(process.pid(), pid);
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
}

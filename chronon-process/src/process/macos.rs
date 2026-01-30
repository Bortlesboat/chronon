//! macOS-specific process memory reading implementation.

use crate::process::ProcessMemory;
use crate::types::address::RemoteAddress;
use crate::types::error::{Error, Result};
use mach2::kern_return::{KERN_INVALID_ARGUMENT, KERN_PROTECTION_FAILURE, KERN_SUCCESS};
use mach2::mach_types::task_t;
use mach2::message::mach_msg_type_number_t;
use mach2::port::{mach_port_t, MACH_PORT_NULL};
use mach2::traps::mach_task_self;
use mach2::vm::mach_vm_read_overwrite;
use mach2::vm_types::{mach_vm_address_t, mach_vm_size_t, vm_offset_t};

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

// FFI declarations for task_for_pid
extern "C" {
    fn task_for_pid(target_tport: mach_port_t, pid: c_int, task: *mut task_t) -> i32;
}

/// A handle to a macOS process for memory reading.
#[derive(Debug, Clone, Copy)]
pub struct MacOSProcess {
    /// Target process ID.
    pid: i32,
    /// Mach task port for the target process.
    task: task_t,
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
    pub fn new(pid: i32) -> Result<Self> {
        let mut task: task_t = MACH_PORT_NULL;

        let result = unsafe { task_for_pid(mach_task_self(), pid as c_int, &raw mut task) };

        if result != KERN_SUCCESS {
            return Err(Error::PermissionDenied(format!("pid {pid}")));
        }

        if task == MACH_PORT_NULL {
            return Err(Error::ProcessNotFound(format!("pid {pid}")));
        }

        Ok(Self { pid, task })
    }

    /// Get the Mach task port.
    #[must_use]
    pub fn task(&self) -> task_t {
        self.task
    }

    /// Write memory directly using `mach_vm_write`.
    fn write_direct(&self, addr: usize, data: &[u8]) -> Result<()> {
        let kr = unsafe {
            mach_vm_write(
                self.task,
                addr as mach_vm_address_t,
                data.as_ptr() as vm_offset_t,
                // Buffer length fits in mach_msg_type_number_t (u32)
                data.len() as mach_msg_type_number_t,
            )
        };

        if kr != KERN_SUCCESS {
            let source = match kr {
                KERN_PROTECTION_FAILURE => std::io::Error::from_raw_os_error(libc::EACCES),
                KERN_INVALID_ARGUMENT => std::io::Error::from_raw_os_error(libc::EFAULT),
                _ => std::io::Error::other(format!("mach_vm_write failed: kern_return {kr}")),
            };

            return Err(Error::MemoryWrite {
                address: addr,
                size: data.len(),
                source,
            });
        }

        Ok(())
    }
}

impl ProcessMemory for MacOSProcess {
    fn read(&self, addr: RemoteAddress, buf: &mut [u8]) -> Result<()> {
        let _span = tracing::trace_span!(
            "Read remote memory",
            addr = %format_args!("0x{:x}", addr.as_usize()),
            size = buf.len(),
        )
        .entered();
        let addr_usize = addr.as_usize();
        let mut size: mach_vm_size_t = 0;

        let kr = unsafe {
            mach_vm_read_overwrite(
                self.task,
                addr_usize as mach_vm_address_t,
                buf.len() as mach_vm_size_t,
                buf.as_mut_ptr() as mach_vm_address_t,
                &raw mut size,
            )
        };

        if kr != KERN_SUCCESS {
            let source = match kr {
                KERN_PROTECTION_FAILURE => std::io::Error::from_raw_os_error(libc::EACCES),
                KERN_INVALID_ARGUMENT => std::io::Error::from_raw_os_error(libc::EFAULT),
                _ => std::io::Error::other(format!(
                    "mach_vm_read_overwrite failed: kern_return {kr}"
                )),
            };

            return Err(Error::MemoryRead {
                address: addr_usize,
                size: buf.len(),
                source,
            });
        }

        // mach_vm_size_t (u64) to usize: lossless on 64-bit platform
        if size as usize != buf.len() {
            return Err(Error::MemoryRead {
                address: addr_usize,
                size: buf.len(),
                source: std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    format!("short read: {} of {} bytes", size, buf.len()),
                ),
            });
        }

        Ok(())
    }

    fn write(&self, addr: RemoteAddress, data: &[u8]) -> Result<()> {
        let _span = tracing::trace_span!(
            "Write remote memory",
            addr = %format_args!("0x{:x}", addr.as_usize()),
            size = data.len(),
        )
        .entered();
        self.write_direct(addr.as_usize(), data)
    }

    fn pid(&self) -> i32 {
        self.pid
    }

    fn task(&self) -> mach2::mach_types::task_t {
        self.task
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
        if result.is_err() {
            match result.unwrap_err() {
                Error::PermissionDenied { .. } => {}
                e => panic!("Unexpected error: {:?}", e),
            }
        }
    }

    #[test]
    fn test_macos_process_invalid_pid() {
        // Test with clearly invalid PID
        let result = MacOSProcess::new(-1);
        assert!(result.is_err(), "Should fail for invalid PID");
    }
}

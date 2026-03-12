//! Thread capture adapters for native unwinding.

use chronon_process::capture::{CapturedState, StackAccess, ThreadCapture};
use chronon_process::{CapturedRegs, NativeThreadId};

/// Captured thread state for native unwinding.
#[derive(Debug, Clone)]
pub struct CapturedThreadState {
    /// Captured CPU registers (IP, SP, BP/FP, etc.)
    pub regs: CapturedRegs,
    /// Stack memory bytes starting from SP
    pub stack_data: Vec<u8>,
    /// Stack pointer value at capture time (base address for `stack_data`)
    pub stack_base: u64,
    /// Thread ID that was captured
    pub tid: i32,
}

impl CapturedThreadState {
    /// Read a u64 from the captured stack at the given address.
    #[must_use]
    pub fn read_stack_u64(&self, addr: u64) -> Option<u64> {
        let offset = addr.checked_sub(self.stack_base)? as usize;
        if offset + 8 > self.stack_data.len() {
            return None;
        }
        let bytes: [u8; 8] = self.stack_data[offset..offset + 8].try_into().ok()?;
        Some(u64::from_ne_bytes(bytes))
    }

    /// Create a `read_stack` closure for use with framehop.
    pub fn read_stack_fn(&self) -> impl Fn(u64) -> std::result::Result<u64, ()> + '_ {
        move |addr: u64| self.read_stack_u64(addr).ok_or(())
    }
}

#[cfg(target_os = "linux")]
pub use linux_live::LinuxLiveCapture;

#[cfg(target_os = "linux")]
mod linux_live {
    use super::{CapturedState, CapturedThreadState, NativeThreadId, StackAccess, ThreadCapture};
    use chronon_process::CapturedRegs;
    use nix::sys::ptrace;
    use nix::unistd::Pid;
    use std::io::IoSliceMut;

    /// Live Linux process capture via ptrace.
    pub struct LinuxLiveCapture {
        pid: i32,
        stack_size: usize,
    }

    impl LinuxLiveCapture {
        /// Create capture for the given process.
        #[must_use]
        pub fn new(pid: i32, stack_size: usize) -> Self {
            Self {
                pid,
                stack_size: if stack_size == 0 {
                    chronon_python_engine::constants::DEFAULT_NATIVE_STACK_SIZE
                } else {
                    stack_size
                },
            }
        }

        /// Get the process ID.
        #[must_use]
        pub fn pid(&self) -> i32 {
            self.pid
        }

        fn capture_stopped_thread(&self, tid: i32) -> Option<CapturedThreadState> {
            let nix_tid = Pid::from_raw(tid);
            let regs = ptrace::getregs(nix_tid)
                .ok()
                .map(|r| CapturedRegs::from_ptrace_regs(&r))?;
            let sp = regs.sp();
            let stack_data = self.read_stack_memory(tid, sp)?;

            Some(CapturedThreadState {
                regs,
                stack_data,
                stack_base: sp,
                tid,
            })
        }
        fn read_stack_memory(&self, tid: i32, sp: u64) -> Option<Vec<u8>> {
            let mut buffer = vec![0u8; self.stack_size];
            let mut local_iov = [IoSliceMut::new(&mut buffer)];
            let remote_iov = [nix::sys::uio::RemoteIoVec {
                base: sp as usize,
                len: self.stack_size,
            }];

            let nix_pid = Pid::from_raw(tid);
            match nix::sys::uio::process_vm_readv(nix_pid, &mut local_iov, &remote_iov) {
                Ok(bytes_read) => {
                    buffer.truncate(bytes_read);
                    Some(buffer)
                }
                Err(_) => self.read_stack_memory_fallback(tid, sp),
            }
        }
        fn read_stack_memory_fallback(&self, tid: i32, sp: u64) -> Option<Vec<u8>> {
            let page_size = 4096usize;
            let mut buffer = Vec::with_capacity(self.stack_size);
            let nix_pid = Pid::from_raw(tid);

            let mut offset = 0usize;
            while offset < self.stack_size {
                let chunk_size = std::cmp::min(page_size, self.stack_size - offset);
                let mut chunk = vec![0u8; chunk_size];

                let mut local_iov = [IoSliceMut::new(&mut chunk)];
                let remote_iov = [nix::sys::uio::RemoteIoVec {
                    base: (sp as usize) + offset,
                    len: chunk_size,
                }];

                match nix::sys::uio::process_vm_readv(nix_pid, &mut local_iov, &remote_iov) {
                    Ok(bytes_read) if bytes_read > 0 => {
                        buffer.extend_from_slice(&chunk[..bytes_read]);
                        offset += bytes_read;
                    }
                    _ => break,
                }
            }

            if buffer.is_empty() {
                None
            } else {
                Some(buffer)
            }
        }
    }

    impl ThreadCapture for LinuxLiveCapture {
        #[tracing::instrument(name = "Capture thread state (Linux)", level = "trace", skip(self))]
        fn capture_inner(&self, tid: NativeThreadId) -> Option<CapturedState> {
            let tid_i32 = tid.as_u64() as i32;

            let captured = self.capture_stopped_thread(tid_i32)?;

            Some(CapturedState {
                tid: captured.tid,
                regs: captured.regs,
                stack: StackAccess::Buffer {
                    data: captured.stack_data,
                    base: captured.stack_base,
                },
            })
        }
    }
}

#[cfg(target_os = "macos")]
pub use macos_live::MacOSLiveCapture;

#[cfg(target_os = "macos")]
mod macos_live {
    use super::{CapturedState, NativeThreadId, StackAccess, ThreadCapture};
    use crate::macos::{mach::find_thread_act, ForeignMemory, MachCapture};
    use mach2::port::mach_port_t;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    pub struct MacOSLiveCapture {
        mach_capture: MachCapture,
        foreign_memory_by_tid: Mutex<HashMap<u64, Arc<Mutex<ForeignMemory>>>>,
    }

    impl MacOSLiveCapture {
        #[must_use]
        pub fn new(task: mach_port_t, stack_size: usize) -> Self {
            let stack_size = if stack_size == 0 {
                chronon_python_engine::constants::DEFAULT_NATIVE_STACK_SIZE
            } else {
                stack_size
            };
            Self {
                mach_capture: MachCapture::new(task).with_stack_size(stack_size),
                foreign_memory_by_tid: Mutex::new(HashMap::new()),
            }
        }

        #[must_use]
        pub fn task(&self) -> mach_port_t {
            self.mach_capture.task()
        }

        fn foreign_memory_for_tid(&self, tid: u64) -> Option<Arc<Mutex<ForeignMemory>>> {
            let mut cache = self.foreign_memory_by_tid.lock().ok()?;
            Some(
                cache
                    .entry(tid)
                    .or_insert_with(|| Arc::new(Mutex::new(ForeignMemory::new(self.task()))))
                    .clone(),
            )
        }
    }

    impl ThreadCapture for MacOSLiveCapture {
        fn capture_inner(&self, tid: NativeThreadId) -> Option<CapturedState> {
            let threads = self.mach_capture.get_thread_list().ok()?;
            let thread_act = find_thread_act(&threads, tid.as_u64())?;

            let foreign_memory = self.foreign_memory_for_tid(tid.as_u64())?;
            let captured = {
                let mut memory = foreign_memory.lock().ok()?;
                self.mach_capture
                    .capture_stopped_thread_with_memory(thread_act, &mut memory)
                    .ok()?
            };

            Some(CapturedState {
                tid: captured.tid,
                regs: captured.regs,
                stack: StackAccess::BufferedReader {
                    data: captured.stack_data,
                    base: captured.stack_base,
                    reader: Box::new({
                        let foreign_memory = Arc::clone(&foreign_memory);
                        move |addr| {
                            if addr % 8 != 0 {
                                return None;
                            }
                            let mut memory = foreign_memory.lock().ok()?;
                            memory.read_u64_at_address(addr).ok()
                        }
                    }),
                },
            })
        }
    }
}

#[cfg(target_os = "linux")]
pub use core_file::CoreFileCapture;

#[cfg(target_os = "linux")]
mod core_file {
    use super::{CapturedState, NativeThreadId, StackAccess, ThreadCapture};
    use chronon_process::process::corefile::CoreThreadState;
    use chronon_process::{ProcessMemory, RemoteAddress};

    /// Core file capture from `NT_PRSTATUS` notes.
    pub struct CoreFileCapture<P: ProcessMemory + Clone + Send> {
        /// Thread states extracted from `NT_PRSTATUS` notes.
        pub thread_states: Vec<CoreThreadState>,
        /// Handle for reading memory from the core file.
        pub handle: P,
    }

    impl<P: ProcessMemory + Clone + Send + 'static> CoreFileCapture<P> {
        /// Create a new core file capture.
        pub fn new(thread_states: Vec<CoreThreadState>, handle: P) -> Self {
            Self {
                thread_states,
                handle,
            }
        }
    }

    impl<P: ProcessMemory + Clone + Send + 'static> ThreadCapture for CoreFileCapture<P> {
        fn capture_inner(&self, tid: NativeThreadId) -> Option<CapturedState> {
            let ts = self
                .thread_states
                .iter()
                .find(|s| s.tid as u64 == tid.as_u64())?;

            let regs = ts.regs;
            let tid_val = ts.tid;
            let handle = self.handle.clone();

            let reader = Box::new(move |addr: u64| -> Option<u64> {
                let mut buf = [0u8; 8];
                let remote_addr = RemoteAddress::new(addr as usize);
                handle
                    .read(remote_addr, &mut buf)
                    .map(|()| u64::from_ne_bytes(buf))
                    .ok()
            });

            Some(CapturedState {
                tid: tid_val,
                regs,
                stack: StackAccess::Reader(reader),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stack_access_buffer() {
        let data = vec![0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
        let mut access = StackAccess::Buffer { data, base: 0x1000 };

        let val = access.read_u64(0x1000).unwrap();
        assert_eq!(val, 0x0807_0605_0403_0201);

        assert!(access.read_u64(0x0FFF).is_none());
        assert!(access.read_u64(0x1001).is_none());
    }
}

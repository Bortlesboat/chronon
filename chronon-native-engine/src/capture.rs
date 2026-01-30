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
    use super::{CapturedState, CapturedThreadState, NativeThreadId, StackAccess, ThreadCapture};
    #[cfg(target_arch = "aarch64")]
    use chronon_process::Aarch64Regs;
    use chronon_process::CapturedRegs;
    #[cfg(target_arch = "x86_64")]
    use chronon_process::X86_64Regs;
    use mach2::kern_return::KERN_SUCCESS;
    use mach2::mach_types::thread_act_t;
    use mach2::message::mach_msg_type_number_t;
    use mach2::port::mach_port_t;
    use mach2::task::task_threads;
    use mach2::thread_act::thread_get_state;
    use mach2::thread_status::thread_state_t;
    use mach2::traps::mach_task_self;
    use mach2::vm::{mach_vm_deallocate, mach_vm_read_overwrite};
    use mach2::vm_types::{mach_vm_address_t, mach_vm_size_t};
    use std::mem;

    #[cfg(target_arch = "x86_64")]
    use mach2::{structs::x86_thread_state64_t, thread_status::x86_THREAD_STATE64};

    #[cfg(target_arch = "aarch64")]
    use mach2::{structs::arm_thread_state64_t, thread_status::ARM_THREAD_STATE64};

    #[cfg(target_arch = "aarch64")]
    use std::sync::OnceLock;

    type ThreadActPortArrayT = *mut thread_act_t;

    pub struct MacOSLiveCapture {
        task: mach_port_t,
        stack_size: usize,
    }

    impl MacOSLiveCapture {
        #[must_use]
        pub fn new(task: mach_port_t, stack_size: usize) -> Self {
            Self {
                task,
                stack_size: if stack_size == 0 {
                    chronon_python_engine::constants::DEFAULT_NATIVE_STACK_SIZE
                } else {
                    stack_size
                },
            }
        }

        #[must_use]
        pub fn task(&self) -> mach_port_t {
            self.task
        }

        fn get_thread_list(&self) -> Option<Vec<thread_act_t>> {
            let mut thread_list: ThreadActPortArrayT = std::ptr::null_mut();
            let mut thread_count: mach_msg_type_number_t = 0;

            let kr =
                unsafe { task_threads(self.task, &raw mut thread_list, &raw mut thread_count) };
            if kr != KERN_SUCCESS {
                return None;
            }

            let thread_acts =
                unsafe { std::slice::from_raw_parts(thread_list, thread_count as usize) }
                    .to_owned();

            unsafe {
                mach_vm_deallocate(
                    mach_task_self(),
                    thread_list as usize as mach_vm_address_t,
                    (thread_count as usize * mem::size_of::<thread_act_t>()) as mach_vm_size_t,
                );
            }

            Some(thread_acts)
        }

        fn capture_stopped_thread_inner(
            &self,
            thread_act: thread_act_t,
        ) -> Option<CapturedThreadState> {
            let regs = Self::get_registers(thread_act)?;
            let sp = regs.sp();
            let stack_data = self.read_stack_memory(sp)?;

            Some(CapturedThreadState {
                regs,
                stack_data,
                stack_base: sp,
                tid: thread_act as i32,
            })
        }

        #[cfg(target_arch = "x86_64")]
        fn get_registers(thread_act: thread_act_t) -> Option<CapturedRegs> {
            let mut state: x86_thread_state64_t = unsafe { mem::zeroed() };
            let mut count = x86_thread_state64_t::count();

            let kr = unsafe {
                thread_get_state(
                    thread_act,
                    x86_THREAD_STATE64,
                    &mut state as *mut _ as thread_state_t,
                    &mut count,
                )
            };
            if kr != KERN_SUCCESS {
                return None;
            }

            Some(CapturedRegs::X86_64(X86_64Regs::new(
                state.__rip,
                state.__rsp,
                state.__rbp,
            )))
        }

        #[cfg(target_arch = "aarch64")]
        fn get_registers(thread_act: thread_act_t) -> Option<CapturedRegs> {
            let mut state: arm_thread_state64_t = unsafe { mem::zeroed() };
            let mut count = arm_thread_state64_t::count();

            let kr = unsafe {
                thread_get_state(
                    thread_act,
                    ARM_THREAD_STATE64,
                    &raw mut state as thread_state_t,
                    &raw mut count,
                )
            };
            if kr != KERN_SUCCESS {
                return None;
            }

            let mask = get_ptr_auth_mask();

            Some(CapturedRegs::Aarch64(Aarch64Regs::new(
                state.__pc & mask,
                state.__sp,
                state.__fp,
                state.__lr & mask,
            )))
        }

        fn read_stack_memory(&self, sp: u64) -> Option<Vec<u8>> {
            let mut buffer = vec![0u8; self.stack_size];
            let mut bytes_read: mach_vm_size_t = 0;

            let kr = unsafe {
                mach_vm_read_overwrite(
                    self.task,
                    sp as mach_vm_address_t,
                    self.stack_size as mach_vm_size_t,
                    buffer.as_mut_ptr() as mach_vm_address_t,
                    &raw mut bytes_read,
                )
            };

            if kr != KERN_SUCCESS {
                return self.read_stack_memory_fallback(sp);
            }
            buffer.truncate(bytes_read as usize);
            Some(buffer)
        }
        fn read_stack_memory_fallback(&self, sp: u64) -> Option<Vec<u8>> {
            let page_size = 4096usize;
            let mut buffer = Vec::with_capacity(self.stack_size);

            let mut offset = 0usize;
            while offset < self.stack_size {
                let chunk_size = std::cmp::min(page_size, self.stack_size - offset);
                let mut chunk = vec![0u8; chunk_size];
                let mut bytes_read: mach_vm_size_t = 0;

                let kr = unsafe {
                    mach_vm_read_overwrite(
                        self.task,
                        (sp as usize + offset) as mach_vm_address_t,
                        chunk_size as mach_vm_size_t,
                        chunk.as_mut_ptr() as mach_vm_address_t,
                        &raw mut bytes_read,
                    )
                };

                if kr == KERN_SUCCESS && bytes_read > 0 {
                    buffer.extend_from_slice(&chunk[..bytes_read as usize]);
                    offset += bytes_read as usize;
                } else {
                    break;
                }
            }

            if buffer.is_empty() {
                None
            } else {
                Some(buffer)
            }
        }
    }

    impl ThreadCapture for MacOSLiveCapture {
        fn capture_inner(&self, tid: NativeThreadId) -> Option<CapturedState> {
            let threads = self.get_thread_list()?;
            let thread_act = threads
                .iter()
                .find(|&&t| get_thread_id(t) == Some(tid.as_u64()))?;

            let captured = self.capture_stopped_thread_inner(*thread_act)?;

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

    fn get_thread_id(thread_act: thread_act_t) -> Option<u64> {
        #[repr(C)]
        #[derive(Default)]
        struct ThreadIdentifierInfo {
            thread_id: u64,
            thread_handle: u64,
            dispatch_qaddr: u64,
        }

        const THREAD_IDENTIFIER_INFO: u32 = 4;
        const THREAD_IDENTIFIER_INFO_COUNT: u32 =
            (std::mem::size_of::<ThreadIdentifierInfo>() / std::mem::size_of::<i32>()) as u32;

        let mut info = ThreadIdentifierInfo::default();
        let mut count = THREAD_IDENTIFIER_INFO_COUNT;

        extern "C" {
            fn thread_info(
                target_act: thread_act_t,
                flavor: u32,
                thread_info_out: *mut i32,
                thread_info_outCnt: *mut u32,
            ) -> i32;
        }

        let kr = unsafe {
            thread_info(
                thread_act,
                THREAD_IDENTIFIER_INFO,
                (&raw mut info).cast::<i32>(),
                &raw mut count,
            )
        };
        if kr != KERN_SUCCESS {
            return None;
        }

        Some(info.thread_id)
    }

    #[cfg(target_arch = "aarch64")]
    fn get_ptr_auth_mask() -> u64 {
        static PTR_AUTH_MASK: OnceLock<u64> = OnceLock::new();

        *PTR_AUTH_MASK.get_or_init(|| {
            let addr_bits = get_virtual_address_size().unwrap_or(47);
            u64::MAX >> (64 - addr_bits)
        })
    }

    #[cfg(target_arch = "aarch64")]
    fn get_virtual_address_size() -> Option<u32> {
        let name = c"machdep.virtual_address_size";
        let mut value: i32 = 0;
        let mut size = std::mem::size_of::<i32>();

        let result = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                (&raw mut value).cast::<libc::c_void>(),
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        };

        if result == 0 && value > 0 && value <= 64 {
            let value = value as u32;
            Some(value)
        } else {
            None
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

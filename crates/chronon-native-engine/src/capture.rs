//! Thread capture adapters for native unwinding.

use crate::capture_contract::{CapturedState, CapturedThreadIdentity, StackAccess, ThreadCapture};
use chronon_process::NativeThreadId;
use std::num::NonZeroUsize;

#[cfg(target_os = "linux")]
pub use linux_live::LinuxLiveCapture;

#[cfg(target_os = "linux")]
mod linux_live {
    use super::{
        CapturedState, CapturedThreadIdentity, NativeThreadId, NonZeroUsize, StackAccess,
        ThreadCapture,
    };
    use chronon_process::{CapturedRegs, LinuxProcess, RemoteAddress};
    use nix::sys::ptrace;
    use nix::unistd::Pid;
    #[cfg(target_arch = "aarch64")]
    use std::cell::OnceCell;
    use std::cell::RefCell;

    #[cfg(target_arch = "aarch64")]
    const NT_ARM_PAC_MASK: usize = 0x406;

    #[cfg(target_arch = "aarch64")]
    #[repr(C)]
    #[derive(Default)]
    struct UserPacMask {
        _data_mask: u64,
        instruction_mask: u64,
    }

    /// Live Linux process capture via ptrace.
    /// Captures one stopped Linux thread into reusable owned storage.
    ///
    /// Capture calls are sequential. The stack allocation can be returned
    /// through [`ThreadCapture::recycle`] for the next sample.
    pub struct LinuxLiveCapture {
        stack_size: usize,
        capture_syscalls: bool,
        stack_buffer: RefCell<Vec<u8>>,
        #[cfg(target_arch = "aarch64")]
        code_pointer_mask: OnceCell<u64>,
        process: LinuxProcess,
    }

    impl LinuxLiveCapture {
        #[must_use]
        pub fn new(pid: i32, stack_size: NonZeroUsize) -> Self {
            Self::with_process(LinuxProcess::without_liveness_check(pid), stack_size)
        }

        #[must_use]
        pub fn with_process(process: LinuxProcess, stack_size: NonZeroUsize) -> Self {
            Self {
                stack_size: stack_size.get(),
                capture_syscalls: false,
                stack_buffer: RefCell::new(Vec::new()),
                #[cfg(target_arch = "aarch64")]
                code_pointer_mask: OnceCell::new(),
                process,
            }
        }

        /// Enable syscall metadata capture alongside the stopped thread state.
        #[must_use]
        pub fn with_syscall_capture(mut self, enabled: bool) -> Self {
            self.capture_syscalls = enabled;
            self
        }

        fn take_stack_buffer(&self) -> Vec<u8> {
            let mut buffer = std::mem::take(&mut *self.stack_buffer.borrow_mut());
            if buffer.capacity() < self.stack_size {
                buffer = Vec::with_capacity(self.stack_size);
            }
            buffer.resize(self.stack_size, 0);
            buffer
        }

        fn capture_stopped_thread(
            &self,
            tid: NativeThreadId,
        ) -> chronon_process::Result<CapturedState> {
            // Read every part of the snapshot during the same stop. Registers
            // from one stop cannot describe stack bytes from another stop.
            let raw_tid = i32::try_from(tid.as_u64()).map_err(|_| {
                chronon_process::Error::InvalidNativeThreadId {
                    tid: i128::from(tid.as_u64()),
                }
            })?;
            let nix_tid = Pid::from_raw(raw_tid);
            let raw_regs = ptrace::getregs(nix_tid).map_err(|error| {
                chronon_process::Error::NativeOperationFailed {
                    operation: "read thread registers",
                    target: Some(tid.as_u64()),
                    code: error as i32,
                }
            })?;
            let syscall = if self.capture_syscalls {
                chronon_process::syscall::SyscallSnapshot::from_ptrace_regs(raw_tid, &raw_regs)
                    .unwrap_or_default()
            } else {
                chronon_process::syscall::SyscallCapture::Unavailable
            };
            let regs = CapturedRegs::from_ptrace_regs(&raw_regs);
            #[cfg(target_arch = "aarch64")]
            let regs = match regs {
                CapturedRegs::Aarch64(aarch64_regs) => {
                    // Linux reports the bits used for pointer authentication.
                    // Framehop needs a mask of the address bits to keep.
                    let code_pointer_mask = *self
                        .code_pointer_mask
                        .get_or_init(|| read_code_pointer_mask(nix_tid).unwrap_or(u64::MAX));
                    CapturedRegs::Aarch64(aarch64_regs.with_code_pointer_mask(code_pointer_mask))
                }
                regs => regs,
            };
            let sp = regs.sp();
            let (stack_data, stack_len) = self.read_stack_memory(raw_tid, sp)?;

            Ok(CapturedState {
                regs,
                syscall,
                stack: StackAccess::BoundedBuffer {
                    data: stack_data,
                    base: sp,
                    valid_len: stack_len,
                },
            })
        }

        fn read_stack_memory(
            &self,
            tid: i32,
            sp: u64,
        ) -> chronon_process::Result<(Vec<u8>, usize)> {
            let mut buffer = self.take_stack_buffer();
            match self.process.read_partial_with_live_tid(
                tid,
                RemoteAddress::new(sp as usize),
                &mut buffer,
            ) {
                Ok(bytes) if bytes > 0 => Ok((buffer, bytes.min(self.stack_size))),
                Ok(_) => Err(chronon_process::Error::memory_read(
                    sp as usize,
                    self.stack_size,
                    std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "no stack bytes were captured",
                    ),
                )),
                Err(source) => Err(source.with_context(format!(
                    "failed to read the stack of thread {tid} at 0x{sp:x}"
                ))),
            }
        }
    }

    #[cfg(target_arch = "aarch64")]
    fn read_code_pointer_mask(tid: Pid) -> Option<u64> {
        let mut pac_mask = UserPacMask::default();
        let mut iov = nix::libc::iovec {
            iov_base: (&raw mut pac_mask).cast(),
            iov_len: std::mem::size_of::<UserPacMask>(),
        };

        // SAFETY: the traced thread is stopped, `iov` points to writable
        // `UserPacMask` storage, and the kernel only writes up to `iov_len`.
        let result = unsafe {
            nix::libc::ptrace(
                nix::libc::PTRACE_GETREGSET,
                nix::libc::pid_t::from(tid),
                NT_ARM_PAC_MASK as *mut nix::libc::c_void,
                &raw mut iov,
            )
        };
        if result == -1 {
            tracing::trace!(
                name: "ARM pointer authentication mask unavailable",
                tid = tid.as_raw(),
                error = %std::io::Error::last_os_error()
            );
            return None;
        }
        if iov.iov_len < std::mem::size_of::<UserPacMask>() {
            tracing::debug!(
                name: "ARM pointer authentication mask truncated",
                tid = tid.as_raw(),
                returned_bytes = iov.iov_len
            );
            return None;
        }

        Some(!pac_mask.instruction_mask)
    }

    impl ThreadCapture for LinuxLiveCapture {
        fn capture_inner(
            &self,
            identity: CapturedThreadIdentity,
        ) -> chronon_process::Result<CapturedState> {
            let CapturedThreadIdentity::Native(tid) = identity;
            self.capture_stopped_thread(tid)
        }

        fn recycle(&self, captured: CapturedState) {
            let data = match captured.stack {
                StackAccess::BoundedBuffer { data, .. } => data,
                _ => return,
            };
            if data.capacity() >= self.stack_size {
                *self.stack_buffer.borrow_mut() = data;
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub use macos_live::MacOSLiveCapture;

#[cfg(target_os = "macos")]
mod macos_live {
    use super::{
        CapturedState, CapturedThreadIdentity, NativeThreadId, NonZeroUsize, StackAccess,
        ThreadCapture,
    };
    use crate::macos::{capture_stopped_thread, ForeignMemory};
    use mach2::port::mach_port_t;
    use std::cell::RefCell;
    use std::collections::{HashMap, HashSet};
    use std::sync::{Arc, Mutex};

    type ThreadMemoryKey = (mach_port_t, NativeThreadId);
    type SharedForeignMemory = Arc<Mutex<ForeignMemory>>;
    type ForeignMemoryCache = HashMap<ThreadMemoryKey, SharedForeignMemory>;

    /// Live macOS process capture via Mach thread state APIs.
    /// Captures stopped macOS threads and retains their mapped-memory caches.
    ///
    /// A cache key includes the Mach port and native thread ID because a Mach
    /// port can be reused after its thread exits.
    pub struct MacOSLiveCapture {
        task: mach_port_t,
        stack_size: usize,
        stack_buffer: RefCell<Vec<u8>>,
        foreign_memory_by_thread: RefCell<ForeignMemoryCache>,
        active_threads_scratch: RefCell<HashSet<ThreadMemoryKey>>,
    }

    impl MacOSLiveCapture {
        #[must_use]
        pub fn new(task: mach_port_t, stack_size: NonZeroUsize) -> Self {
            Self {
                task,
                stack_size: stack_size.get(),
                stack_buffer: RefCell::new(Vec::new()),
                foreign_memory_by_thread: RefCell::new(HashMap::new()),
                active_threads_scratch: RefCell::new(HashSet::new()),
            }
        }

        /// Bind capture to the replacement Mach task after an exec.
        /// Thread ports and mapped-memory caches belong to the old task.
        pub fn reset_after_exec(&mut self, task: mach_port_t) {
            self.task = task;
            self.foreign_memory_by_thread.get_mut().clear();
            self.active_threads_scratch.get_mut().clear();
        }

        fn take_stack_buffer(&self) -> Vec<u8> {
            let mut buffer = std::mem::take(&mut *self.stack_buffer.borrow_mut());
            if buffer.capacity() < self.stack_size {
                buffer.reserve(self.stack_size - buffer.capacity());
            }
            buffer
        }

        fn foreign_memory_for_thread(
            &self,
            thread_act: mach_port_t,
            tid: NativeThreadId,
        ) -> SharedForeignMemory {
            let mut cache = self.foreign_memory_by_thread.borrow_mut();
            Arc::clone(
                cache
                    .entry((thread_act, tid))
                    .or_insert_with(|| Arc::new(Mutex::new(ForeignMemory::new(self.task)))),
            )
        }
    }

    impl ThreadCapture for MacOSLiveCapture {
        fn capture_inner(
            &self,
            identity: CapturedThreadIdentity,
        ) -> chronon_process::Result<CapturedState> {
            let (thread_act, tid) = match identity {
                CapturedThreadIdentity::MachThread { port, thread_id } => (port, thread_id),
                CapturedThreadIdentity::Native(_) => {
                    return Err(chronon_process::Error::InvalidData(
                        "macOS capture requires a Mach thread identity".to_string(),
                    ));
                }
            };

            let foreign_memory = self.foreign_memory_for_thread(thread_act, tid);
            let stack_buffer = self.take_stack_buffer();
            let (regs, stack_data) = {
                let mut memory = foreign_memory
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                memory.begin_capture();
                capture_stopped_thread(self.stack_size, thread_act, &mut memory, stack_buffer)
                    .map_err(|source| chronon_process::Error::NativeUnwind {
                        source: Box::new(source),
                    })?
            };
            Ok(CapturedState {
                regs,
                stack: StackAccess::BufferedReader {
                    data: stack_data,
                    base: regs.sp(),
                    reader: Box::new({
                        let foreign_memory = Arc::clone(&foreign_memory);
                        move |addr| {
                            if addr % 8 != 0 {
                                return None;
                            }
                            // Reads outside the buffered prefix fall back to task memory, so
                            // the macOS caller must finish raw unwinding before resuming.
                            let mut memory = match foreign_memory.lock() {
                                Ok(memory) => memory,
                                Err(poisoned) => poisoned.into_inner(),
                            };
                            memory.read_u64_at_address(addr).ok()
                        }
                    }),
                },
            })
        }

        fn recycle(&self, captured: CapturedState) {
            let StackAccess::BufferedReader { data, .. } = captured.stack else {
                return;
            };
            if data.capacity() >= self.stack_size {
                *self.stack_buffer.borrow_mut() = data;
            }
        }

        fn retain_threads(&self, active: &mut dyn Iterator<Item = ThreadMemoryKey>) {
            let mut active_threads = self.active_threads_scratch.borrow_mut();
            active_threads.clear();
            active_threads.extend(active);
            self.foreign_memory_by_thread
                .borrow_mut()
                .retain(|identity, _| active_threads.contains(identity));
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[cfg(target_arch = "x86_64")]
        fn test_regs() -> chronon_process::CapturedRegs {
            chronon_process::CapturedRegs::X86_64(chronon_process::X86_64Regs {
                rip: 1,
                rax: 0,
                rbx: 0,
                rcx: 0,
                rdx: 0,
                rsi: 0,
                rdi: 0,
                rsp: 2,
                rbp: 3,
                r8: 0,
                r9: 0,
                r10: 0,
                r11: 0,
                r12: 0,
                r13: 0,
                r14: 0,
                r15: 0,
            })
        }

        #[cfg(target_arch = "aarch64")]
        fn test_regs() -> chronon_process::CapturedRegs {
            chronon_process::CapturedRegs::Aarch64(chronon_process::Aarch64Regs::new(1, 2, 3, 4))
        }

        #[test]
        fn native_identity_is_rejected_before_capture() {
            let capture = MacOSLiveCapture::new(0, NonZeroUsize::MIN);
            let tid = NativeThreadId::try_from(1_u64).unwrap();
            let error = match capture.capture_inner(CapturedThreadIdentity::Native(tid)) {
                Ok(_) => panic!("macOS capture requires a Mach thread port"),
                Err(error) => error,
            };
            assert!(matches!(error, chronon_process::Error::InvalidData(_)));
        }

        #[test]
        fn cache_identity_includes_port_and_native_thread_id() {
            let capture = MacOSLiveCapture::new(0, NonZeroUsize::MIN);
            let first_tid = NativeThreadId::try_from(11_u64).unwrap();
            let second_tid = NativeThreadId::try_from(12_u64).unwrap();

            let first = capture.foreign_memory_for_thread(7, first_tid);
            let same = capture.foreign_memory_for_thread(7, first_tid);
            let reused_port = capture.foreign_memory_for_thread(7, second_tid);

            assert!(Arc::ptr_eq(&first, &same));
            assert!(!Arc::ptr_eq(&first, &reused_port));
            assert_eq!(capture.foreign_memory_by_thread.borrow().len(), 2);
        }

        #[test]
        fn retain_threads_prunes_inactive_cache_identities() {
            let capture = MacOSLiveCapture::new(0, NonZeroUsize::MIN);
            let retained_tid = NativeThreadId::try_from(21_u64).unwrap();
            let removed_tid = NativeThreadId::try_from(22_u64).unwrap();
            capture.foreign_memory_for_thread(8, retained_tid);
            capture.foreign_memory_for_thread(9, removed_tid);

            capture.retain_threads(&mut std::iter::once((8, retained_tid)));

            let cache = capture.foreign_memory_by_thread.borrow();
            assert_eq!(cache.len(), 1);
            assert!(cache.contains_key(&(8, retained_tid)));
        }

        #[test]
        fn recycle_reuses_a_sufficient_stack_buffer() {
            let capture = MacOSLiveCapture::new(0, NonZeroUsize::new(16).unwrap());
            let data = Vec::with_capacity(32);
            let capacity = data.capacity();
            capture.recycle(CapturedState {
                regs: test_regs(),
                stack: StackAccess::BufferedReader {
                    data,
                    base: 0,
                    reader: Box::new(|_| None),
                },
            });

            assert_eq!(capture.take_stack_buffer().capacity(), capacity);
        }
    }
}

#[cfg(target_os = "linux")]
pub use core_file::CoreFileCapture;

#[cfg(target_os = "linux")]
mod core_file {
    use super::{
        CapturedState, CapturedThreadIdentity, NativeThreadId, StackAccess, ThreadCapture,
    };
    use chronon_process::process::corefile::CoreThreadState;
    use chronon_process::{ProcessMemory, RemoteAddress};

    /// Core file capture from `NT_PRSTATUS` notes.
    /// Captures saved thread registers and reads stack words from a core image.
    pub struct CoreFileCapture<P: ProcessMemory + Clone + Send> {
        /// Thread states extracted from `NT_PRSTATUS` notes.
        thread_states: Vec<CoreThreadState>,
        /// Handle for reading memory from the core file.
        handle: P,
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
        fn capture_inner(
            &self,
            identity: CapturedThreadIdentity,
        ) -> chronon_process::Result<CapturedState> {
            let CapturedThreadIdentity::Native(tid) = identity;
            let ts = self
                .thread_states
                .iter()
                .find(|s| s.tid == tid)
                .ok_or(chronon_process::Error::ThreadNotFound { tid })?;

            let regs = ts.regs;
            let handle = self.handle.clone();

            let reader = Box::new(move |addr: u64| -> Option<u64> {
                let mut buf = [0u8; 8];
                let remote_addr = RemoteAddress::new(addr as usize);
                handle
                    .read(remote_addr, &mut buf)
                    .map(|()| u64::from_ne_bytes(buf))
                    .ok()
            });

            Ok(CapturedState {
                regs,
                syscall: chronon_process::syscall::SyscallCapture::Unavailable,
                stack: StackAccess::Reader(reader),
            })
        }

        fn thread_ids(&self) -> Vec<NativeThreadId> {
            self.thread_states.iter().map(|state| state.tid).collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stack_access_buffer() {
        let data = vec![0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
        let mut access = StackAccess::BoundedBuffer {
            valid_len: data.len(),
            data,
            base: 0x1000,
        };

        let val = access.read_u64(0x1000).unwrap();
        assert_eq!(val, 0x0807_0605_0403_0201);

        assert!(access.read_u64(0x0FFF).is_none());
        assert!(access.read_u64(0x1001).is_none());
    }

    #[test]
    fn test_stack_access_bounded_buffer_hides_stale_tail() {
        let data = vec![
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa,
            0xaa, 0xaa,
        ];
        let mut access = StackAccess::BoundedBuffer {
            data,
            base: 0x1000,
            valid_len: 8,
        };

        let val = access.read_u64(0x1000).unwrap();
        assert_eq!(val, 0x0807_0605_0403_0201);
        assert!(access.read_u64(0x1008).is_none());
    }
}

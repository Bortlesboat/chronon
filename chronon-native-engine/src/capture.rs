//! Thread capture adapters for native unwinding.

use chronon_process::capture::{CapturedState, CapturedThreadIdentity, StackAccess, ThreadCapture};
use chronon_process::{CapturedRegs, NativeThreadId};
use std::marker::PhantomData;
use std::num::NonZeroUsize;

/// Marker type for native captures created while the target thread is stopped.
pub enum CapturedWhileStopped {}

/// Marker type for native captures that are safe to pass to live native unwind.
pub enum ReadyToUnwind {}

/// Typed wrapper around live native capture state.
///
/// The marker prevents calling live native unwind until the capture has been
/// explicitly transitioned to the post-resume state using a resume token.
pub struct LiveNativeCapture<State> {
    captured: CapturedState,
    stop_token_tid: chronon_suspend::ThreadId,
    stop_generation: u64,
    _marker: PhantomData<State>,
}

impl LiveNativeCapture<CapturedWhileStopped> {
    /// Capture a stopped thread into the typed live-native wrapper.
    #[cfg(not(target_os = "macos"))]
    pub fn capture<T: ThreadCapture + ?Sized>(
        capture: &T,
        stopped: chronon_suspend::ThreadStopped,
    ) -> chronon_process::Result<Self> {
        let tid = stopped.tid();
        let captured = capture.capture_inner(tid)?;
        if captured.thread_identity != CapturedThreadIdentity::Native(tid) {
            return Err(chronon_process::Error::StaleThreadStopToken {
                tid: stopped.tid().into(),
            });
        }
        Ok(Self::from_stopped(captured, stopped))
    }

    /// Capture a stopped thread using an explicit native thread id.
    ///
    /// On macOS, stop tokens carry the Mach thread port, while the capture
    /// backend still needs the native tid to resolve that port back to the
    /// corresponding thread.
    #[cfg(target_os = "macos")]
    pub fn capture_for_tid<T: ThreadCapture + ?Sized>(
        capture: &T,
        native_tid: NativeThreadId,
        stopped: chronon_suspend::ThreadStopped,
    ) -> chronon_process::Result<Self> {
        let captured = capture.capture_inner(native_tid)?;
        if captured.thread_identity != CapturedThreadIdentity::MachPort(stopped.tid()) {
            return Err(chronon_process::Error::StaleThreadStopToken {
                tid: stopped.tid().into(),
            });
        }
        Ok(Self::from_stopped(captured, stopped))
    }

    /// Wrap captured state taken while the target thread is stopped.
    pub(crate) fn from_stopped(
        captured: CapturedState,
        stopped: chronon_suspend::ThreadStopped,
    ) -> Self {
        Self {
            captured,
            stop_token_tid: stopped.tid(),
            stop_generation: stopped.generation(),
            _marker: PhantomData,
        }
    }

    /// Transition to the ready-to-unwind state after the thread has been resumed.
    ///
    /// Consumes the `ThreadResumed` token to prove the thread is no longer stopped.
    pub fn after_resume(
        self,
        resume: chronon_suspend::ThreadResumed,
    ) -> chronon_process::Result<LiveNativeCapture<ReadyToUnwind>> {
        if resume.tid() != self.stop_token_tid || resume.generation() != self.stop_generation {
            return Err(chronon_process::Error::StaleThreadStopToken {
                tid: resume.tid().into(),
            });
        }

        Ok(LiveNativeCapture {
            captured: self.captured,
            stop_token_tid: self.stop_token_tid,
            stop_generation: self.stop_generation,
            _marker: PhantomData,
        })
    }
}

impl<State> LiveNativeCapture<State> {
    /// Mutable access to the underlying captured state.
    pub(crate) fn captured_mut(&mut self) -> &mut CapturedState {
        &mut self.captured
    }
}

impl LiveNativeCapture<ReadyToUnwind> {
    /// Consume the wrapper and return the captured state.
    pub fn into_captured(self) -> CapturedState {
        self.captured
    }
}

/// Captured thread state for native unwinding.
#[derive(Debug, Clone)]
pub(crate) struct CapturedThreadState {
    /// Captured CPU registers (IP, SP, BP/FP, etc.)
    pub regs: CapturedRegs,
    /// Stack memory bytes starting from SP
    pub stack_data: Vec<u8>,
    /// Number of valid bytes in `stack_data`. Only the Linux capture path
    /// recycles oversized buffers, so only it reads this outside of tests.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub stack_len: usize,
    /// Stack pointer value at capture time (base address for `stack_data`)
    pub stack_base: u64,
    /// Identity of the thread that was captured.
    pub thread_identity: CapturedThreadIdentity,
}

#[cfg(test)]
impl CapturedThreadState {
    /// Read a u64 from the captured stack at the given address.
    #[must_use]
    pub fn read_stack_u64(&self, addr: u64) -> Option<u64> {
        let offset = addr.checked_sub(self.stack_base)? as usize;
        let end = offset.checked_add(8)?;
        if end > self.stack_len.min(self.stack_data.len()) {
            return None;
        }
        let bytes: [u8; 8] = self.stack_data[offset..end].try_into().ok()?;
        Some(u64::from_ne_bytes(bytes))
    }
}

#[cfg(target_os = "linux")]
pub use linux_live::LinuxLiveCapture;

#[cfg(target_os = "linux")]
mod linux_live {
    use super::{
        CapturedState, CapturedThreadState, NativeThreadId, NonZeroUsize, StackAccess,
        ThreadCapture,
    };
    use chronon_process::CapturedRegs;
    use nix::sys::ptrace;
    use nix::unistd::Pid;
    use std::cell::RefCell;
    use std::io::IoSliceMut;

    /// Live Linux process capture via ptrace.
    pub struct LinuxLiveCapture {
        stack_size: usize,
        stack_buffer: RefCell<Vec<u8>>,
    }

    impl LinuxLiveCapture {
        #[must_use]
        pub fn new(_pid: i32, stack_size: NonZeroUsize) -> Self {
            Self {
                stack_size: stack_size.get(),
                stack_buffer: RefCell::new(Vec::new()),
            }
        }

        pub fn set_stack_size(&mut self, stack_size: NonZeroUsize) {
            self.stack_size = stack_size.get();
            let cached = self.stack_buffer.get_mut();
            if cached.capacity() > self.stack_size {
                *cached = Vec::new();
            }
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
        ) -> chronon_process::Result<CapturedThreadState> {
            let raw_tid = i32::try_from(tid.as_u64()).map_err(|_| {
                chronon_process::Error::InvalidNativeThreadId {
                    tid: i128::from(tid.as_u64()),
                }
            })?;
            let nix_tid = Pid::from_raw(raw_tid);
            let regs = ptrace::getregs(nix_tid)
                .map(|r| CapturedRegs::from_ptrace_regs(&r))
                .map_err(|error| chronon_process::Error::NativeOperationFailed {
                    operation: "read thread registers",
                    target: Some(tid.as_u64()),
                    code: error as i32,
                })?;
            let sp = regs.sp();
            let (stack_data, stack_len) = self.read_stack_memory(nix_tid, sp)?;

            Ok(CapturedThreadState {
                regs,
                stack_data,
                stack_len,
                stack_base: sp,
                thread_identity: tid.into(),
            })
        }

        fn read_stack_memory(
            &self,
            tid: Pid,
            sp: u64,
        ) -> chronon_process::Result<(Vec<u8>, usize)> {
            let mut buffer = self.take_stack_buffer();
            let mut local_iov = [IoSliceMut::new(&mut buffer)];
            let remote_iov = [nix::sys::uio::RemoteIoVec {
                base: sp as usize,
                len: self.stack_size,
            }];

            match nix::sys::uio::process_vm_readv(tid, &mut local_iov, &remote_iov) {
                Ok(bytes_read) if bytes_read > 0 => {
                    let valid_len = bytes_read.min(buffer.len());
                    Ok((buffer, valid_len))
                }
                Err(_) => self.read_stack_memory_fallback(tid, sp, buffer),
                _ => Err(chronon_process::Error::memory_read(
                    sp as usize,
                    self.stack_size,
                    std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        format!("no stack bytes were read for thread {tid}"),
                    ),
                )),
            }
        }

        fn read_stack_memory_fallback(
            &self,
            tid: Pid,
            sp: u64,
            mut buffer: Vec<u8>,
        ) -> chronon_process::Result<(Vec<u8>, usize)> {
            let page_size = 4096usize;
            let mut valid_len = 0usize;
            while valid_len < self.stack_size {
                let chunk_size = std::cmp::min(page_size, self.stack_size - valid_len);
                let start = valid_len;

                let mut local_iov = [IoSliceMut::new(&mut buffer[start..start + chunk_size])];
                let remote_iov = [nix::sys::uio::RemoteIoVec {
                    base: (sp as usize) + valid_len,
                    len: chunk_size,
                }];

                match nix::sys::uio::process_vm_readv(tid, &mut local_iov, &remote_iov) {
                    Ok(bytes_read) if bytes_read > 0 => {
                        valid_len += bytes_read.min(chunk_size);
                    }
                    _ => break,
                }
            }

            if valid_len > 0 {
                Ok((buffer, valid_len))
            } else {
                Err(chronon_process::Error::memory_read(
                    sp as usize,
                    self.stack_size,
                    std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        format!("no stack bytes were read for thread {tid}"),
                    ),
                ))
            }
        }
    }

    impl ThreadCapture for LinuxLiveCapture {
        fn capture_inner(&self, tid: NativeThreadId) -> chronon_process::Result<CapturedState> {
            let captured = self.capture_stopped_thread(tid)?;

            Ok(CapturedState {
                thread_identity: captured.thread_identity,
                regs: captured.regs,
                stack: StackAccess::BoundedBuffer {
                    data: captured.stack_data,
                    base: captured.stack_base,
                    valid_len: captured.stack_len,
                },
            })
        }

        fn recycle(&self, captured: CapturedState) {
            let data = match captured.stack {
                StackAccess::Buffer { data, .. } | StackAccess::BoundedBuffer { data, .. } => data,
                _ => return,
            };
            if data.capacity() >= self.stack_size {
                *self.stack_buffer.borrow_mut() = data;
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn stack_size_is_explicit() {
            let mut capture = LinuxLiveCapture::new(0, NonZeroUsize::MIN);
            assert_eq!(capture.stack_size, 1);

            capture.set_stack_size(NonZeroUsize::new(4096).unwrap_or(NonZeroUsize::MIN));
            assert_eq!(capture.stack_size, 4096);
        }
    }
}

#[cfg(target_os = "macos")]
pub use macos_live::MacOSLiveCapture;

#[cfg(target_os = "macos")]
mod macos_live {
    use super::{CapturedState, NativeThreadId, NonZeroUsize, StackAccess, ThreadCapture};
    use crate::macos::{mach::find_thread_act, ForeignMemory, MachCapture};
    use mach2::port::mach_port_t;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    /// Live macOS process capture via Mach thread state APIs.
    pub struct MacOSLiveCapture {
        mach_capture: MachCapture,
        foreign_memory_by_tid: Mutex<HashMap<NativeThreadId, Arc<Mutex<ForeignMemory>>>>,
    }

    impl MacOSLiveCapture {
        #[must_use]
        pub fn new(task: mach_port_t, stack_size: NonZeroUsize) -> Self {
            Self {
                mach_capture: MachCapture::new(task, stack_size),
                foreign_memory_by_tid: Mutex::new(HashMap::new()),
            }
        }

        pub fn set_stack_size(&mut self, stack_size: NonZeroUsize) {
            self.mach_capture.set_stack_size(stack_size);
        }

        /// Get the Mach task port.
        #[must_use]
        pub fn task(&self) -> mach_port_t {
            self.mach_capture.task()
        }

        fn foreign_memory_for_tid(&self, tid: NativeThreadId) -> Option<Arc<Mutex<ForeignMemory>>> {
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
        fn capture_inner(&self, tid: NativeThreadId) -> chronon_process::Result<CapturedState> {
            let threads = self.mach_capture.get_thread_list().map_err(|source| {
                chronon_process::Error::NativeUnwind {
                    source: Box::new(source),
                }
            })?;
            let thread_act = find_thread_act(&threads, tid)
                .ok_or(chronon_process::Error::ThreadNotFound { tid })?;

            let foreign_memory = self.foreign_memory_for_tid(tid).ok_or(
                chronon_process::Error::NativeOperationFailed {
                    operation: "lock foreign memory cache",
                    target: Some(tid.into()),
                    code: libc::EOWNERDEAD,
                },
            )?;
            let captured = {
                let mut memory = foreign_memory.lock().map_err(|_| {
                    chronon_process::Error::NativeOperationFailed {
                        operation: "lock foreign memory",
                        target: Some(tid.into()),
                        code: libc::EOWNERDEAD,
                    }
                })?;
                self.mach_capture
                    .capture_stopped_thread_with_memory(thread_act, &mut memory)
                    .map_err(|source| chronon_process::Error::NativeUnwind {
                        source: Box::new(source),
                    })?
            };

            Ok(CapturedState {
                thread_identity: captured.thread_identity,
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
                            // Reads outside the buffered prefix fall back to live task memory.
                            // On resumed threads this can observe racing stack updates, which
                            // is acceptable for the current macOS design.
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
        fn capture_inner(&self, tid: NativeThreadId) -> chronon_process::Result<CapturedState> {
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
                thread_identity: tid.into(),
                regs,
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
    use chronon_process::Aarch64Regs;

    fn native_tid(raw: u64) -> NativeThreadId {
        let Ok(tid) = NativeThreadId::try_from(raw) else {
            panic!("test native thread id must be nonzero");
        };
        tid
    }

    #[test]
    fn test_stack_access_buffer() {
        let data = vec![0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
        let mut access = StackAccess::Buffer { data, base: 0x1000 };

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

    #[test]
    fn test_captured_thread_state_read_stack_u64() {
        let state = CapturedThreadState {
            regs: CapturedRegs::Aarch64(Aarch64Regs::new(0x2000, 0x1000, 0x1010, 0x3000)),
            stack_data: vec![
                0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16,
                0x17, 0x18,
            ],
            stack_len: 16,
            stack_base: 0x1000,
            thread_identity: CapturedThreadIdentity::Native(native_tid(42)),
        };

        assert_eq!(
            state.read_stack_u64(0x1000),
            Some(u64::from_ne_bytes([
                0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08
            ]))
        );
        assert_eq!(
            state.read_stack_u64(0x1008),
            Some(u64::from_ne_bytes([
                0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18
            ]))
        );
        assert_eq!(state.read_stack_u64(0x1010), None);
    }
}

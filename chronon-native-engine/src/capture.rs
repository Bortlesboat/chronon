//! Thread capture adapters for native unwinding.

use chronon_process::capture::{CapturedState, StackAccess, ThreadCapture};
use chronon_process::{CapturedRegs, NativeThreadId};
use std::marker::PhantomData;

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
    ) -> Option<Self> {
        let tid = NativeThreadId::new(stopped.tid() as u64);
        let captured = capture.capture_inner(tid)?;
        if captured.tid as u64 != tid.as_u64() {
            return None;
        }
        Some(Self::from_stopped(captured, stopped))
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
    ) -> Option<Self> {
        let captured = capture.capture_inner(native_tid)?;
        // captured.tid is i32 (from thread_act as i32); compare as u32
        // to avoid sign-extension when the port value has bit 31 set.
        if captured.tid as u32 != stopped.tid() {
            return None;
        }
        Some(Self::from_stopped(captured, stopped))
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
    ) -> std::result::Result<LiveNativeCapture<ReadyToUnwind>, &'static str> {
        if resume.tid() != self.stop_token_tid || resume.generation() != self.stop_generation {
            return Err("resume token does not match stopped native capture");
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
    /// Thread ID that was captured
    pub tid: i32,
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
    use super::{CapturedState, CapturedThreadState, NativeThreadId, StackAccess, ThreadCapture};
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
        /// Create capture for the given process.
        #[must_use]
        pub fn new(_pid: i32, stack_size: usize) -> Self {
            Self {
                stack_size: if stack_size == 0 {
                    chronon_python_engine::constants::DEFAULT_NATIVE_STACK_SIZE
                } else {
                    stack_size
                },
                stack_buffer: RefCell::new(Vec::new()),
            }
        }

        pub fn set_stack_size(&mut self, stack_size: usize) {
            self.stack_size = if stack_size == 0 {
                chronon_python_engine::constants::DEFAULT_NATIVE_STACK_SIZE
            } else {
                stack_size
            };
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

        fn capture_stopped_thread(&self, tid: i32) -> Option<CapturedThreadState> {
            let nix_tid = Pid::from_raw(tid);
            let regs = ptrace::getregs(nix_tid)
                .ok()
                .map(|r| CapturedRegs::from_ptrace_regs(&r))?;
            let sp = regs.sp();
            let (stack_data, stack_len) = self.read_stack_memory(tid, sp)?;

            Some(CapturedThreadState {
                regs,
                stack_data,
                stack_len,
                stack_base: sp,
                tid,
            })
        }

        fn read_stack_memory(&self, tid: i32, sp: u64) -> Option<(Vec<u8>, usize)> {
            let mut buffer = self.take_stack_buffer();
            let mut local_iov = [IoSliceMut::new(&mut buffer)];
            let remote_iov = [nix::sys::uio::RemoteIoVec {
                base: sp as usize,
                len: self.stack_size,
            }];

            let nix_pid = Pid::from_raw(tid);
            match nix::sys::uio::process_vm_readv(nix_pid, &mut local_iov, &remote_iov) {
                Ok(bytes_read) if bytes_read > 0 => {
                    let valid_len = bytes_read.min(buffer.len());
                    Some((buffer, valid_len))
                }
                Err(_) => self.read_stack_memory_fallback(tid, sp, buffer),
                _ => None,
            }
        }

        fn read_stack_memory_fallback(
            &self,
            tid: i32,
            sp: u64,
            mut buffer: Vec<u8>,
        ) -> Option<(Vec<u8>, usize)> {
            let page_size = 4096usize;
            let nix_pid = Pid::from_raw(tid);

            let mut valid_len = 0usize;
            while valid_len < self.stack_size {
                let chunk_size = std::cmp::min(page_size, self.stack_size - valid_len);
                let start = valid_len;

                let mut local_iov = [IoSliceMut::new(&mut buffer[start..start + chunk_size])];
                let remote_iov = [nix::sys::uio::RemoteIoVec {
                    base: (sp as usize) + valid_len,
                    len: chunk_size,
                }];

                match nix::sys::uio::process_vm_readv(nix_pid, &mut local_iov, &remote_iov) {
                    Ok(bytes_read) if bytes_read > 0 => {
                        valid_len += bytes_read.min(chunk_size);
                    }
                    _ => break,
                }
            }

            (valid_len > 0).then_some((buffer, valid_len))
        }
    }

    impl ThreadCapture for LinuxLiveCapture {
        fn capture_inner(&self, tid: NativeThreadId) -> Option<CapturedState> {
            let tid_i32 = tid.as_u64() as i32;

            let captured = self.capture_stopped_thread(tid_i32)?;

            Some(CapturedState {
                tid: captured.tid,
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

    /// Live macOS process capture via Mach thread state APIs.
    pub struct MacOSLiveCapture {
        mach_capture: MachCapture,
        foreign_memory_by_tid: Mutex<HashMap<u64, Arc<Mutex<ForeignMemory>>>>,
    }

    impl MacOSLiveCapture {
        /// Create capture for the given Mach task.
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

        pub fn set_stack_size(&mut self, stack_size: usize) {
            self.mach_capture.set_stack_size(stack_size);
        }

        /// Get the Mach task port.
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
                            // Reads outside the buffered prefix fall back to live task memory.
                            // On resumed threads this can observe racing stack updates, which
                            // is acceptable for the current macOS design.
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

        fn thread_ids(&self) -> Vec<NativeThreadId> {
            self.thread_states
                .iter()
                .map(|state| NativeThreadId::new(state.tid as u64))
                .collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronon_process::Aarch64Regs;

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
            tid: 42,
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

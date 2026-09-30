use super::*;
use crate::unwinder::{NoNativeCapture, RemoteUnwinder};
use chronon_python_engine::offsets::{PY_DATA_STACK_CHUNK_SIZE, STACK_CHUNK_SIZE_OFFSET};
use chronon_test_support::MockProcess;
use std::cell::RefCell;

const TSTATE: usize = 0x1000;
const INTERP: usize = 0x2000;
const CHUNK: usize = 0x3000;
const NEXT: usize = 0x5000;

struct FailingStackRead {
    memory: MockProcess,
    failure: RefCell<Option<chronon_process::Error>>,
}

impl ProcessMemory for FailingStackRead {
    fn read(&self, addr: RemoteAddress, buf: &mut [u8]) -> chronon_process::Result<()> {
        if addr.as_usize() == CHUNK {
            if let Some(error) = self.failure.borrow_mut().take() {
                return Err(error);
            }
        }
        self.memory.read(addr, buf)
    }

    fn write(&self, addr: RemoteAddress, data: &[u8]) -> chronon_process::Result<()> {
        self.memory.write(addr, data)
    }

    fn pid(&self) -> chronon_process::Pid {
        self.memory.pid()
    }

    #[cfg(target_os = "macos")]
    fn task(&self) -> mach2::mach_types::task_t {
        0
    }
}

fn unwinder() -> RemoteUnwinder<FailingStackRead, NoNativeCapture> {
    let memory = MockProcess::new(1);
    let offsets = chronon_python_engine::offsets::test_support::thread_debug_offsets();
    memory.set_value(TSTATE, [0_usize, NEXT, 42, CHUNK, INTERP]);
    let mut chunk = vec![0; PY_DATA_STACK_CHUNK_SIZE];
    chunk[STACK_CHUNK_SIZE_OFFSET..STACK_CHUNK_SIZE_OFFSET + size_of::<usize>()]
        .copy_from_slice(&PY_DATA_STACK_CHUNK_SIZE.to_ne_bytes());
    memory.set_memory(CHUNK, &chunk);
    let mut unwinder = RemoteUnwinder::new_for_test(
        FailingStackRead {
            memory,
            failure: RefCell::new(None),
        },
        offsets,
    )
    .unwrap();
    unwinder
        .state
        .profiling_config
        .set_mode(crate::ProfilingMode::Wall);
    unwinder
}

fn sample(state: &mut RemoteUnwinderState<FailingStackRead>) -> Result<ThreadUnwindResult> {
    unwind_stack_for_thread(
        state,
        &ThreadSampleContext {
            filter_thread: true,
            track_entry_frames: false,
            tstate_addr: ThreadStateAddr::new(TSTATE),
            gil_holder_tstate: ThreadStateAddr::NULL,
            gc_frame: FrameAddr::NULL,
            gc_collecting: false,
            interp_addr: InterpreterStateAddr::new(INTERP),
        },
        None,
        None,
        false,
        false,
    )
}

#[test]
fn frame_read_permission_failure_reaches_caller() {
    let mut unwinder = unwinder();
    for errno in [libc::EACCES, libc::EPERM] {
        for _ in 0..3 {
            unwinder
                .state
                .handle
                .failure
                .replace(Some(read_error(errno)));
            let Err(error) = sample(&mut unwinder.state) else {
                panic!("permission failure was hidden as a successful thread skip");
            };
            assert!(error.is_permission_denied());
        }
    }
}

#[test]
fn invalid_stack_chunk_size_reaches_caller() {
    let mut unwinder = unwinder();
    unwinder
        .state
        .handle
        .memory
        .set_memory(CHUNK, &vec![0; PY_DATA_STACK_CHUNK_SIZE]);
    for _ in 0..3 {
        let Err(error) = sample(&mut unwinder.state) else {
            panic!("invalid stack chunk was hidden as a successful thread skip");
        };
        assert!(chronon_process::error_chain(&error)
            .any(|source| source.to_string().contains("has invalid size 0")));
    }
}

fn read_error(errno: i32) -> chronon_process::Error {
    chronon_process::Error::MemoryRead {
        address: CHUNK,
        size: PY_DATA_STACK_CHUNK_SIZE,
        source: std::io::Error::from_raw_os_error(errno),
    }
}

#[test]
fn other_frame_read_errors_reach_caller() {
    let mut unwinder = unwinder();
    for errno in [libc::ESRCH, libc::ENOMEM, libc::EINVAL] {
        unwinder
            .state
            .handle
            .failure
            .replace(Some(read_error(errno)));
        let Err(error) = sample(&mut unwinder.state) else {
            panic!("frame read error {errno} was hidden");
        };
        assert_eq!(error.os_error_code(), Some(errno));
    }
}

#[test]
fn unmapped_stack_is_skipped_and_next_sample_can_succeed() {
    let mut unwinder = unwinder();
    let errors = [
        read_error(libc::EFAULT),
        #[cfg(target_os = "linux")]
        read_error(libc::EIO),
        chronon_process::Error::MemoryUnmapped {
            operation: chronon_process::MemoryOperation::Read,
            address: CHUNK,
            size: PY_DATA_STACK_CHUNK_SIZE,
            transferred: 0,
        },
    ];
    for error in errors {
        unwinder.state.handle.failure.replace(Some(error));
        let skipped = sample(&mut unwinder.state).unwrap();
        assert!(skipped.thread_info.is_none());
        assert_eq!(skipped.next_tstate, ThreadStateAddr::new(NEXT));
        assert_eq!(skipped.traversed_thread_id.unwrap().as_u64(), 42);
        assert!(sample(&mut unwinder.state).unwrap().thread_info.is_some());
    }

    unwinder.state.profiling_config.blocking = true;
    unwinder
        .state
        .handle
        .failure
        .replace(Some(read_error(libc::EFAULT)));
    assert!(sample(&mut unwinder.state).is_err());
}

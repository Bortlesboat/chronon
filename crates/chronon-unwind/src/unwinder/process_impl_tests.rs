use super::*;
use crate::native::is_fatal_native_truncation;
use crate::IncompleteFrameWalkReason;

#[cfg(target_os = "linux")]
/// Child process kept blocked on stdin and killed and reaped on drop.
struct ChildGuard {
    child: std::process::Child,
}

#[cfg(target_os = "linux")]
impl ChildGuard {
    /// Spawn the blocked child used to exercise ptrace stop cleanup.
    fn spawn_blocked() -> Self {
        let child = std::process::Command::new("/bin/cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn blocked child fixture");
        Self { child }
    }

    fn pid(&self) -> i32 {
        i32::try_from(self.child.id()).expect("child pid should fit in i32")
    }
}

#[cfg(target_os = "linux")]
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
#[cfg(target_os = "linux")]
fn successful_sampling_releases_unselected_stops() {
    // GIVEN
    let child = ChildGuard::spawn_blocked();
    let pid = child.pid();
    let tid = NativeThreadId::try_from(pid).expect("child pid should be a valid thread id");
    let mut controller = chronon_suspend::ProcessController::new(pid);
    if let Err(error) = controller.seize_all_threads() {
        if error.is_permission_denied() {
            eprintln!("Skipping test: ptrace not available");
            return;
        }
        panic!("seize child: {error}");
    }
    controller.stop_thread(tid).expect("stop child");
    assert!(controller.has_outstanding_stop(tid));

    let offsets = chronon_python_engine::offsets::test_support::debug_offsets();
    // The empty runtime lives in this process; the controller owns the fixture's stop.
    let process =
        Process::Linux(chronon_process::LinuxProcess::new(std::process::id() as i32).unwrap());
    let runtime = vec![0u8; offsets.runtime_state.interpreters_head.as_usize() + 8];
    let mut unwinder = RemoteUnwinder::new_for_test(process, offsets)
        .unwrap()
        .into_initialized();
    unwinder.state.runtime_start_address =
        chronon_process::RemoteAddress::new(runtime.as_ptr() as usize);
    unwinder.state.interpreter_addr = InterpreterStateAddr::NULL;
    unwinder.state.process_controller = Some(controller);

    // WHEN
    unwinder
        .capture_threads(CaptureOptions::default(), &mut |_| Ok(()))
        .expect("sample empty interpreter list");

    // THEN
    assert!(!unwinder
        .state
        .process_controller
        .as_ref()
        .expect("controller should remain attached")
        .has_outstanding_stop(tid));
}

#[test]
#[cfg(target_os = "linux")]
fn main_interpreter_capture_uses_the_cached_address() {
    let offsets = chronon_python_engine::offsets::test_support::interpreter_thread_debug_offsets();
    let process =
        Process::Linux(chronon_process::LinuxProcess::new(std::process::id() as i32).unwrap());
    let mut unwinder = RemoteUnwinder::new_for_test(process, offsets)
        .unwrap()
        .into_initialized();
    let read_size = RemoteInterpreterStateReadSpec::new(&offsets, unwinder.state.runtime, false)
        .unwrap()
        .byte_len();
    let mut interpreter = vec![0u8; read_size];
    interpreter[..8].copy_from_slice(&1u64.to_ne_bytes());
    unwinder.state.interpreter_addr = InterpreterStateAddr::new(interpreter.as_ptr() as usize);
    unwinder.state.runtime_start_address = chronon_process::RemoteAddress::NULL;

    // Neither the runtime list nor its next interpreter is readable. An empty
    // main interpreter must also ignore a main-thread address left by finalization.
    for tstate in [ThreadStateAddr::NULL, ThreadStateAddr::new(1)] {
        unwinder.state.tstate_addr = tstate;
        assert!(unwinder.get_stack_trace().unwrap().is_empty());
    }

    interpreter[8..16].copy_from_slice(&17i64.to_ne_bytes());
    let error = unwinder.get_stack_trace().unwrap_err();
    assert!(error
        .to_string()
        .contains("main interpreter changed identity"));
}

#[test]
#[cfg(target_os = "linux")]
fn interpreter_prediction_failure_preserves_fallback_and_scratch() {
    let offsets = chronon_python_engine::offsets::test_support::debug_offsets();
    let process =
        Process::Linux(chronon_process::LinuxProcess::new(std::process::id() as i32).unwrap());
    let mut unwinder = RemoteUnwinder::new_for_test(process, offsets)
        .unwrap()
        .into_initialized();
    unwinder.state.caches =
        crate::cache::PythonCaches::new(unwinder.state.runtime, Some(Default::default()));
    let read_size = RemoteInterpreterStateReadSpec::new(
        &offsets,
        unwinder.state.runtime,
        unwinder.state.python_config.gc,
    )
    .unwrap()
    .byte_len();
    let interpreter = vec![0u8; read_size];
    let addr = InterpreterStateAddr::new(interpreter.as_ptr() as usize);
    unwinder.remember_tstate_for_interpreter(addr, ThreadStateAddr::new(1));
    unwinder.state.interpreter_scratch = Vec::with_capacity(read_size);
    let scratch_ptr = unwinder.state.interpreter_scratch.as_ptr();
    let scratch_capacity = unwinder.state.interpreter_scratch.capacity();

    let read = unwinder.read_interpreter_for_sample(addr).unwrap();
    assert_eq!(read.state.interpreter_id, 0);
    assert!(read.thread_snapshot.is_none());
    assert!(read.state.code_object_generation.is_none());
    assert_eq!(unwinder.state.interpreter_scratch.as_ptr(), scratch_ptr);
    assert_eq!(
        unwinder.state.interpreter_scratch.capacity(),
        scratch_capacity
    );

    let error = unwinder
        .read_interpreter_for_sample(InterpreterStateAddr::NULL)
        .err()
        .expect("invalid interpreter address must fail");
    assert!(error
        .to_string()
        .contains("failed to read interpreter state at 0x0"));
    assert_eq!(unwinder.state.interpreter_scratch.as_ptr(), scratch_ptr);
    assert_eq!(
        unwinder.state.interpreter_scratch.capacity(),
        scratch_capacity
    );
}

fn thread_id() -> NativeThreadId {
    let Ok(thread_id) = NativeThreadId::try_from(42) else {
        panic!("valid native thread id was rejected");
    };
    thread_id
}

fn owned_sample(
    interpreter_id: Option<i64>,
    incomplete_reason: Option<&IncompleteFrameWalkReason>,
) -> OwnedThreadSample {
    OwnedThreadSample {
        interpreter_id,
        observed_uninterruptible: None,
        stop_state: crate::ThreadStopState::None,
        raw_native: None,
        thread_info: ThreadInfo {
            thread_id: thread_id(),
            status: threads::ThreadStatus::HAS_GIL,
            stack: FrameList::owned(vec![crate::FrameInfo::synthetic("<test>")]),
            incomplete_reason: incomplete_reason.copied(),
            python_frame_locals: None,
            trace_context: None,
            #[cfg(target_os = "linux")]
            syscall: None,
        },
    }
}

#[test]
fn borrowed_callback_preserves_interpreter_and_incomplete_reason() {
    let reason = IncompleteFrameWalkReason {
        expected_base: 0x100,
        actual: 0x80,
    };
    let sample = owned_sample(Some(17), Some(&reason));
    let mut called = false;

    emit_nonempty_thread_sample(&sample, &mut |sample| {
        called = true;
        assert_eq!(sample.interpreter_id, Some(17));
        assert_eq!(sample.thread_id, thread_id());
        assert_eq!(sample.status, threads::ThreadStatus::HAS_GIL);
        assert_eq!(sample.frames.len(), 1);
        assert_eq!(sample.incomplete_reason, Some(&reason));
        Ok(())
    })
    .unwrap();

    assert!(called);
}

#[test]
fn borrowed_native_only_callback_has_no_interpreter() {
    let sample = owned_sample(None, None);

    emit_nonempty_thread_sample(&sample, &mut |sample| {
        assert_eq!(sample.interpreter_id, None);
        assert_eq!(sample.incomplete_reason, None);
        Ok(())
    })
    .unwrap();
}

#[test]
#[cfg(target_os = "linux")]
fn empty_stack_callback_depends_on_stop_state() {
    for (stop_state, expected) in [
        (crate::ThreadStopState::None, false),
        (crate::ThreadStopState::Pending(7), true),
    ] {
        let mut sample = owned_sample(None, None);
        sample.thread_info.stack = FrameList::default();
        sample.stop_state = stop_state;
        sample.thread_info.syscall = Some(chronon_process::syscall::SampledSyscall {
            capture: chronon_process::syscall::SyscallCapture::Blocked(
                chronon_process::syscall::SyscallSnapshot {
                    number: libc::SYS_read,
                    argument_registers: [0; 6],
                    #[cfg(target_arch = "aarch64")]
                    instruction_pointer: 0,
                },
            ),
            description: None,
        });
        let mut called = false;
        emit_nonempty_thread_sample(&sample, &mut |_| {
            called = true;
            Ok(())
        })
        .unwrap();
        assert_eq!(called, expected);
    }
}

#[test]
fn test_sample_error_for_framehop_mapping() {
    assert_eq!(
        sample_error_for_framehop(NativeFramehopErrorKind::CouldNotReadStack),
        SampleErrorKind::NativeStackTruncated
    );
    assert_eq!(
        sample_error_for_framehop(NativeFramehopErrorKind::DidNotAdvance),
        SampleErrorKind::NativeFramehopDidNotAdvance
    );
    assert_eq!(
        sample_error_for_framehop(NativeFramehopErrorKind::ReturnAddressIsNull),
        SampleErrorKind::NativeFramehopReturnAddressNull
    );
    assert_eq!(
        sample_error_for_framehop(NativeFramehopErrorKind::FramepointerUnwindingMovedBackwards),
        SampleErrorKind::NativeFramehopMovedBackwards
    );
    assert_eq!(
        sample_error_for_framehop(NativeFramehopErrorKind::IntegerOverflow),
        SampleErrorKind::NativeFramehopIntegerOverflow
    );
}

#[test]
fn test_is_fatal_native_truncation() {
    assert!(is_fatal_native_truncation(Some(
        NativeFramehopErrorKind::CouldNotReadStack
    )));
    assert!(!is_fatal_native_truncation(Some(
        NativeFramehopErrorKind::DidNotAdvance
    )));
    assert!(!is_fatal_native_truncation(None));
}

#[test]
#[cfg(target_os = "linux")]
fn scheduler_observation_requires_matching_thread_identity() {
    let tid = thread_id();
    let mut state = StoppedThreadState::default();
    assert_eq!(state.observed_uninterruptible(tid), None);

    state.stop_observation = Some(ThreadStopObservation {
        thread_id: tid,
        uninterruptible: true,
    });
    assert_eq!(state.observed_uninterruptible(tid), Some(true));
    assert_eq!(
        state.observed_uninterruptible(NativeThreadId::try_from(999).unwrap()),
        None
    );
}

#[test]
fn dump_omissions_require_both_pending_stop_and_matching_observation() {
    use crate::{DumpThreadStopIssue, ThreadStopState};

    for (stop_state, observed_uninterruptible, expected) in [
        (ThreadStopState::Pending(7), None, None),
        (
            ThreadStopState::Pending(7),
            Some(false),
            Some(DumpThreadStopIssue::Pending),
        ),
        (
            ThreadStopState::Pending(7),
            Some(true),
            Some(DumpThreadStopIssue::UninterruptibleSleep),
        ),
        (ThreadStopState::Completed(7), Some(true), None),
        (ThreadStopState::None, Some(true), None),
    ] {
        let mut sample = owned_sample(Some(17), None);
        sample.stop_state = stop_state;
        sample.observed_uninterruptible = observed_uninterruptible;
        let result = DumpThreadResult::from(sample);
        assert_eq!(result.stop_issue, expected);
        assert_eq!(result.thread_info.thread_id, thread_id());
        assert_eq!(result.thread_info.stack.len(), 1);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn namespace_thread_ids_use_outermost_and_innermost_ids() {
    use super::super::remote::namespace_thread_ids;
    let pair = |status| {
        namespace_thread_ids(status).map(|(host, target)| (host.as_u64(), target.as_u64()))
    };
    assert_eq!(
        pair(b"Name: python\nNSpid:\t8123\t42\t7\n"),
        Some((8123, 7))
    );
    assert_eq!(
        pair(b"Name: truncated\xc3\nNSpid:\t8123\t42\n"),
        Some((8123, 42))
    );
    assert_eq!(pair(b"NSpid:\t42\t42\n"), Some((42, 42)));
    assert_eq!(pair(b"NSpid:\t42\n"), None);
}

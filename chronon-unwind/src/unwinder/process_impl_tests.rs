use super::*;
use crate::native::is_fatal_native_truncation;
use crate::IncompleteFrameWalkReason;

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
        entry_frame_addrs: Default::default(),
        stop_state: crate::ThreadStopState::None,
        raw_native: None,
        thread_info: ThreadInfo {
            thread_id: thread_id(),
            status: threads::ThreadStatus::HAS_GIL,
            stack: FrameList::owned(vec![crate::FrameInfo::synthetic("<test>")]),
            incomplete_reason: incomplete_reason.copied(),
            python_frame_locals: None,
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

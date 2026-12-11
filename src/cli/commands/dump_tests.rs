use super::{
    attach_syscalls, display_filters, dump_thread_sort_key, format_non_python_dump_diagnostic,
    DumpDisplayOptions, DumpOptions, RenderedDump, RenderedInterpreter, RenderedThread,
};
use crate::cli::args::{BaseProfileArgs, NativeTuningArgs, PythonAwareArgs};
use crate::cli::output::unsupported_python_runtime_message;
use crate::cli::CaptureOptions;
use chronon::{FrameList, NativeThreadId, ThreadInfo, ThreadStatus};
use chronon_process::Pid;
use chronon_python_engine::runtime::DetectedPythonVersion;
use chronon_test_support::strip_ansi;
use std::collections::HashMap;

fn native_tid(raw: u64) -> NativeThreadId {
    let Ok(tid) = NativeThreadId::try_from(raw) else {
        panic!("test native thread id must be nonzero");
    };
    tid
}

fn dump_opts_from_flags(python: PythonAwareArgs) -> DumpOptions {
    // Route the args through CaptureOptions::for_dump so the
    // mapping from `show_importlib` to `track_imports` and
    // `hide_importlib` is exercised end-to-end, not bypassed by
    // setting fields directly.
    DumpOptions {
        display: DumpDisplayOptions::default(),
        capture: CaptureOptions::for_dump(
            BaseProfileArgs::default(),
            python,
            NativeTuningArgs::default(),
            false,
            None,
            false,
        ),
        subprocesses: false,
    }
}

#[test]
fn runtime_filter_applies_in_native_mode() {
    let mut capture = CaptureOptions::default();
    capture.enable_native();
    let opts = DumpOptions {
        display: DumpDisplayOptions::default(),
        capture,
        subprocesses: false,
    };

    assert!(display_filters(&opts).runtime);
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn dump_header_includes_cmdline_when_available() {
    let mut out = Vec::new();
    let pid = std::process::id() as i32;
    let header = super::DumpHeader::for_live_pid(pid, None);

    super::print_dump_header(&mut out, &header).unwrap();

    let rendered = String::from_utf8(out).unwrap();
    assert!(rendered.contains("Stack dump for"));
    assert!(rendered.contains(&header.source_desc));
    assert!(rendered.contains("Command line:"));
}

#[test]
fn descendant_dumps_follow_preorder() {
    let process_tree = HashMap::from([
        (
            Pid::from_raw(10),
            vec![Pid::from_raw(20), Pid::from_raw(30)],
        ),
        (Pid::from_raw(20), vec![Pid::from_raw(40)]),
        (Pid::from_raw(40), vec![Pid::from_raw(50)]),
    ]);

    let dumps = super::plan_descendant_dumps_with(10, |parent| {
        process_tree
            .get(&parent)
            .map(Vec::as_slice)
            .unwrap_or_default()
    });

    assert_eq!(
        dumps,
        [
            super::DescendantDump {
                pid: 20,
                lineage: "(child 1/2 of 10)".to_owned(),
            },
            super::DescendantDump {
                pid: 40,
                lineage: "(child 1/1 of 20; 1/2 of 10)".to_owned(),
            },
            super::DescendantDump {
                pid: 50,
                lineage: "(child 1/1 of 40; 1/1 of 20; 1/2 of 10)".to_owned(),
            },
            super::DescendantDump {
                pid: 30,
                lineage: "(child 2/2 of 10)".to_owned(),
            },
        ]
    );
}

#[test]
fn dump_header_includes_lineage() {
    let header = super::DumpHeader {
        source_desc: "PID 50".to_owned(),
        command_line: None,
        lineage: Some("(child 1/1 of 40; 1/1 of 20; 1/2 of 10)"),
    };
    let mut out = Vec::new();
    super::print_dump_header(&mut out, &header).unwrap();
    let rendered = String::from_utf8(out).unwrap();

    assert_eq!(
        strip_ansi(&rendered),
        "\n● Stack dump for PID 50 (child 1/1 of 40; 1/1 of 20; 1/2 of 10)\n"
    );
}

#[test]
fn process_lineage_elides_after_four_relationships() {
    let relation = |parent_pid| super::SiblingRelation {
        index: 1,
        count: 1,
        parent_pid,
    };
    let lineage = [
        relation(10),
        relation(20),
        relation(30),
        relation(40),
        relation(50),
    ];

    assert_eq!(
        super::format_lineage(&lineage[..super::MAX_LINEAGE_RELATIONSHIPS]),
        "(child 1/1 of 40; 1/1 of 30; 1/1 of 20; 1/1 of 10)"
    );
    assert_eq!(
        super::format_lineage(&lineage),
        "(child 1/1 of 50; 1/1 of 40; …; 1/1 of 10)"
    );
}

#[test]
fn descendant_dump_planning_handles_deep_trees() {
    let depth = 4_096;
    let process_tree: HashMap<_, _> = (0..depth)
        .map(|parent| (Pid::from_raw(parent), vec![Pid::from_raw(parent + 1)]))
        .collect();

    let dumps = super::plan_descendant_dumps_with(0, |parent| {
        process_tree
            .get(&parent)
            .map(Vec::as_slice)
            .unwrap_or_default()
    });

    assert_eq!(dumps.len(), depth as usize);
    assert_eq!(
        dumps.last(),
        Some(&super::DescendantDump {
            pid: depth,
            lineage: "(child 1/1 of 4095; 1/1 of 4094; …; 1/1 of 0)".to_owned(),
        })
    );
}

#[test]
fn runtime_filter_does_not_apply_in_native_only_mode() {
    let mut capture = CaptureOptions::default();
    capture.enable_native_only();
    let opts = DumpOptions {
        display: DumpDisplayOptions::default(),
        capture,
        subprocesses: false,
    };

    assert!(!display_filters(&opts).runtime);
}

#[test]
fn runtime_filter_is_disabled_when_runtime_frames_are_requested() {
    let mut capture = CaptureOptions::default();
    capture.enable_native();
    capture.unwinder_mut().native.engine.hide_python_runtime = false;
    let opts = DumpOptions {
        display: DumpDisplayOptions::default(),
        capture,
        subprocesses: false,
    };

    assert!(!display_filters(&opts).runtime);
}

#[test]
fn display_filters_default_hides_importlib() {
    // Default behavior: tracking and hiding both on, so the bootstrap
    // tower is filtered out and `<import foo.bar>` synthetics take its place.
    let default = dump_opts_from_flags(PythonAwareArgs::default());

    assert!(display_filters(&default).importlib);
    assert!(default.capture.hide_importlib());
}

#[test]
fn display_filters_show_importlib_disables_both_tracking_and_hiding() {
    // --show-importlib is a single opt-out that turns off both
    // synthetic frames and the importlib hiding, giving the raw
    // `_find_and_load_unlocked` tower.

    let raw = dump_opts_from_flags(PythonAwareArgs {
        show_importlib: true,
        ..Default::default()
    });

    assert!(!display_filters(&raw).importlib);
    assert!(!raw.capture.hide_importlib());
}

#[test]
fn dump_thread_sort_prefers_primary_thread_with_equal_activity() {
    let mut threads = [
        (native_tid(54235), ThreadStatus::empty()),
        (native_tid(49898), ThreadStatus::empty()),
        (native_tid(34304), ThreadStatus::empty()),
        (native_tid(32468), ThreadStatus::empty()),
    ];

    threads.sort_by_key(|(thread_id, status)| {
        dump_thread_sort_key(*status, *thread_id, Some(native_tid(32468)))
    });

    assert_eq!(threads[0].0, native_tid(32468));
}

#[test]
fn dump_thread_sort_keeps_activity_above_idle_primary_thread() {
    let mut threads = [
        (native_tid(32468), ThreadStatus::empty()),
        (native_tid(34304), ThreadStatus::ON_CPU),
    ];

    threads.sort_by_key(|(thread_id, status)| {
        dump_thread_sort_key(*status, *thread_id, Some(native_tid(32468)))
    });

    assert_eq!(threads[0].0, native_tid(34304));
}

#[test]
fn syscall_is_attached_to_duplicate_native_thread_ids() {
    // GIVEN
    let thread_id = native_tid(32468);
    let thread = || RenderedThread {
        thread_id,
        status: ThreadStatus::empty(),
        syscall: None,
        frames: Vec::new(),
        incomplete_reason: None,
        native_stack_omission: None,
    };
    let mut rendered = RenderedDump {
        interpreters: vec![
            RenderedInterpreter {
                interpreter_id: Some(1),
                threads: vec![thread()],
            },
            RenderedInterpreter {
                interpreter_id: Some(2),
                threads: vec![thread()],
            },
        ],
    };
    let syscalls = [(thread_id, "read(/tmp/input)".to_string())]
        .into_iter()
        .collect();

    // WHEN
    attach_syscalls(&mut rendered, &syscalls);

    // THEN
    let attached = rendered
        .interpreters
        .iter()
        .map(|interpreter| interpreter.threads[0].syscall.as_deref())
        .collect::<Vec<_>>();
    assert_eq!(
        attached,
        [Some("read(/tmp/input)"), Some("read(/tmp/input)")]
    );
}

#[test]
fn d_state_omission_explains_the_python_only_fallback() {
    // GIVEN
    let dump = RenderedDump {
        interpreters: vec![RenderedInterpreter {
            interpreter_id: Some(0),
            threads: vec![RenderedThread {
                thread_id: native_tid(42),
                status: ThreadStatus::empty(),
                syscall: None,
                frames: vec!["      Frame 0  work".to_string()],
                incomplete_reason: None,
                native_stack_omission: Some(
                    chronon_unwind::DumpThreadStopIssue::UninterruptibleSleep,
                ),
            }],
        }],
    };
    let header = super::DumpHeader {
        source_desc: "PID 1".to_string(),
        command_line: None,
        lineage: None,
    };
    let mut output = Vec::new();

    // WHEN
    super::render::print_results(&mut output, &dump, &header, None).unwrap();
    let output = strip_ansi(&String::from_utf8(output).unwrap());

    // THEN
    assert!(output.contains(
        "Native frames unavailable: the thread was in uninterruptible kernel sleep (D state); showing Python frames only."
    ));
}

#[test]
fn python_only_render_hides_native_omissions() {
    // GIVEN
    let results = vec![chronon_unwind::DumpInterpreterResult {
        interpreter_id: 0,
        threads: vec![chronon_unwind::DumpThreadResult {
            thread_info: ThreadInfo {
                thread_id: native_tid(42),
                status: ThreadStatus::empty(),
                stack: FrameList::default(),
                incomplete_reason: None,
                python_frame_locals: None,
                trace_context: None,
                #[cfg(target_os = "linux")]
                syscall: None,
            },
            stop_issue: Some(chronon_unwind::DumpThreadStopIssue::Pending),
        }],
    }];

    // WHEN
    let rendered = super::render::render_python_results(
        &results,
        &dump_opts_from_flags(PythonAwareArgs::default()),
        None,
        &crate::cli::source::SourceSnapshot::default(),
        crate::cli::value_render::FormatOptions {
            width: 120,
            color: false,
        },
        true,
    );

    // THEN
    assert_eq!(
        rendered.interpreters[0].threads[0].native_stack_omission,
        None
    );
}

#[test]
fn non_python_dump_diagnostic_prefers_unsupported_runtime_message() {
    let unsupported = unsupported_python_runtime_message(&DetectedPythonVersion {
        major: 3,
        minor: 11,
        patch: Some(9),
        release_flags: None,
        build_suffix: None,
    });

    let rendered = format_non_python_dump_diagnostic(1234, Some(unsupported)).render();

    assert!(rendered.contains("Chronon can't profile Python stacks from CPython 3.11.9"));
    assert!(rendered.contains("CPython 3.11 and older"));
    assert!(!rendered.contains("only exposes native stacks"));
}

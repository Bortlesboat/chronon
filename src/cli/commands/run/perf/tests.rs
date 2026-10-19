use std::io;
use std::time::Duration;

use crate::cli::OutputFormat;

use super::{
    exit_code_from_perf_status, high_perf_loss_diagnostic, options_from_config,
    perf_error_diagnostic, perf_progress_callback, perf_stats_json_value,
    unwind_fallback_description, unwind_fallback_key, validate_spawn_command,
    zero_perf_samples_diagnostic, RunConfig,
};

fn quiet_config() -> RunConfig {
    RunConfig {
        output: "profile.gecko.json".to_string(),
        formats: vec![OutputFormat::Gecko],
        duration: None,
        rate: super::super::SampleRate::PerSecond(std::num::NonZeroU64::new(1_000).unwrap()),
        control: None,
        control_mode: None,
        stats_format: Some(crate::cli::StatsFormat::Text),
        quiet: true,
        subprocesses: false,
        poll_interval: Duration::from_millis(50),
        opts: Default::default(),
        startup_timeout: Duration::from_secs(5),
        bundle: None,
    }
}

#[test]
fn quiet_disables_perf_progress_callbacks() {
    let config = quiet_config();

    assert!(perf_progress_callback(&config).is_none());
}

#[test]
fn perf_options_do_not_inherit_children_by_default() {
    let config = quiet_config();

    assert!(!options_from_config(&config).inherit_child_processes);
}

#[test]
fn perf_options_inherit_children_when_subprocesses_requested() {
    let mut config = quiet_config();
    config.subprocesses = true;

    assert!(options_from_config(&config).inherit_child_processes);
}

#[test]
fn command_permission_error_is_not_classified_as_perf_permission_error() {
    let err = chronon_perf::PerfCommandError::new(
        "target",
        Box::new(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Permission denied",
        )),
    );

    assert_eq!(err.to_string(), "couldn't start `target`");
    assert!(std::error::Error::source(&err).is_some_and(|source| source.is::<io::Error>()));
    let rendered = perf_error_diagnostic(Box::new(err), true).render();

    assert!(rendered.contains("Chronon couldn't start `target`."));
    assert!(rendered.contains("Permission denied"));
    assert!(!rendered.contains("permission to use Linux perf"));
}

#[test]
fn perf_spawn_preflight_reports_bad_target_as_command_error() {
    let command = vec!["/definitely/not/a/chronon-target".to_string()];
    let rendered = validate_spawn_command(&command, true).unwrap_err().render();

    assert!(rendered.contains("Chronon couldn't start `/definitely/not/a/chronon-target`."));
    assert!(rendered.contains("command path"));
    assert!(!rendered.contains("permission to use Linux perf"));
}

#[test]
fn perf_spawn_exit_preserves_success_code() {
    assert_eq!(
        exit_code_from_perf_status(Some(chronon_perf::PerfExitStatus {
            code: Some(0),
            signal: None,
        })),
        std::process::ExitCode::SUCCESS
    );
}

#[test]
fn perf_spawn_exit_preserves_nonzero_code() {
    assert_eq!(
        exit_code_from_perf_status(Some(chronon_perf::PerfExitStatus {
            code: Some(42),
            signal: None,
        })),
        std::process::ExitCode::from(42)
    );
}

#[test]
fn perf_spawn_exit_preserves_signal_code() {
    assert_eq!(
        exit_code_from_perf_status(Some(chronon_perf::PerfExitStatus {
            code: None,
            signal: Some(15),
        })),
        std::process::ExitCode::from(143)
    );
}

#[test]
fn perf_permission_errors_include_kernel_and_mlock_guidance() {
    for code in [libc::EPERM, libc::EACCES] {
        let rendered =
            perf_error_diagnostic(Box::new(io::Error::from_raw_os_error(code)), true).render();

        assert!(rendered.contains("Chronon does not have permission to use Linux perf."));
        assert!(rendered.contains("kernel.perf_event_paranoid"));
        assert!(rendered.contains("kernel.perf_event_mlock_kb"));
        assert!(rendered.contains("CAP_PERFMON"));
        assert!(rendered.contains("--kernel false"));
        assert!(rendered.contains("--native-stack-size"));
        assert!(!rendered.contains("couldn't start"));
    }
}

#[test]
fn perf_permission_error_without_kernel_request_does_not_suggest_kernel_retry() {
    let rendered =
        perf_error_diagnostic(Box::new(io::Error::from_raw_os_error(libc::EPERM)), false).render();

    assert!(rendered.contains("Chronon does not have permission to use Linux perf."));
    assert!(rendered.contains("kernel.perf_event_mlock_kb"));
    assert!(!rendered.contains("--kernel false"));
}

#[test]
fn perf_output_permission_error_uses_output_diagnostic() {
    let err = chronon_perf::PerfOutputError::new(
        "profile.svg",
        Box::new(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Permission denied",
        )),
    );

    assert_eq!(err.to_string(), "couldn't write `profile.svg`");
    assert!(std::error::Error::source(&err).is_some_and(|source| source.is::<io::Error>()));
    let rendered = perf_error_diagnostic(Box::new(err), true).render();

    assert!(rendered.contains("couldn't write `profile.svg`"));
    assert!(rendered.contains("writable directory"));
    assert!(!rendered.contains("permission to use Linux perf"));
    assert!(!rendered.contains("kernel.perf_event_paranoid"));
}

#[test]
fn perf_process_gone_error_has_attach_race_diagnostic() {
    let rendered =
        perf_error_diagnostic(Box::new(io::Error::from_raw_os_error(libc::ESRCH)), true).render();

    assert!(rendered.contains("exited before Chronon could attach"));
    assert!(rendered.contains("still running"));
    assert!(!rendered.contains("lower rate"));
}

#[test]
fn perf_plain_missing_file_error_is_not_attach_race() {
    let rendered =
        perf_error_diagnostic(Box::new(io::Error::from_raw_os_error(libc::ENOENT)), true).render();

    assert!(rendered.contains("perf mode stopped"));
    assert!(!rendered.contains("exited before Chronon could attach"));
}

#[test]
fn perf_resource_error_has_resource_guidance() {
    let rendered =
        perf_error_diagnostic(Box::new(io::Error::from_raw_os_error(libc::ENOMEM)), true).render();

    assert!(rendered.contains("perf recording resources"));
    assert!(rendered.contains("--native-stack-size"));
    assert!(rendered.contains("file descriptor"));
    assert!(!rendered.contains("lower rate"));
}

fn perf_outcome(
    sample_events: u64,
    decoded_samples: u64,
    output_samples: u64,
    filtered_stack_samples: u64,
) -> chronon_perf::PerfRunOutcome {
    let mut summary = chronon_perf::PerfSummary::default();
    summary.sample_events = sample_events;
    summary.samples = decoded_samples;
    chronon_perf::PerfRunOutcome {
        summary,
        elapsed_secs: 0.1,
        exit_status: None,
        replay: chronon_perf::PerfReplaySummary {
            output_samples,
            local_output_samples: output_samples,
            filtered_stack_samples,
        },
        effective_rate: 100,
    }
}

#[test]
fn perf_stats_json_reports_recording_and_replay_counts() {
    let mut outcome = perf_outcome(12, 10, 8, 2);
    outcome.summary.excluded_kernel_samples = 1;
    let value = perf_stats_json_value(&outcome);
    let stats = &value["perf_stats"];

    assert_eq!(stats["perf_events"], 12);
    assert_eq!(stats["decoded_samples"], 10);
    assert_eq!(stats["output_samples"], 8);
    assert_eq!(stats["recording_failures"], 2);
    assert_eq!(stats["recording_drops"]["excluded_kernel_samples"], 1);
    assert_eq!(stats["unwind_quality"]["filtered_stack_samples"], 2);
    let success_rate = stats["success_rate"]
        .as_f64()
        .expect("success rate should be numeric");
    assert!((success_rate - 1000.0 / 12.0).abs() < 1e-12);
}

#[test]
fn perf_unwind_fallbacks_have_stable_keys_and_labels() {
    let keys: Vec<_> = chronon_perf::UnwindFallbackKind::ALL
        .iter()
        .copied()
        .map(unwind_fallback_key)
        .collect();
    assert_eq!(
        keys,
        [
            "no_module",
            "no_module_unwind_data",
            "eh_frame_hdr_lookup",
            "dwarf_cfi_index_lookup",
            "dwarf_fde_read",
            "dwarf_unwind_info",
            "dwarf_stack_pointer_moved_backwards",
            "dwarf_did_not_advance",
            "dwarf_could_not_recover_cfa",
            "dwarf_could_not_recover_return_address",
            "dwarf_could_not_recover_frame_pointer",
            "other_unwind_format",
        ]
    );
    assert!(chronon_perf::UnwindFallbackKind::ALL
        .iter()
        .copied()
        .all(|kind| unwind_fallback_description(kind).ends_with(':')));
}

#[test]
fn zero_perf_samples_warning_explains_idle_when_no_events_recorded() {
    let rendered = zero_perf_samples_diagnostic(&perf_outcome(0, 0, 0, 0)).render();

    assert!(rendered.contains("idle, sleeping, or blocked"));
    assert!(rendered.contains("wall-clock sampling"));
    assert!(!rendered.contains("filtered"));
}

#[test]
fn zero_perf_samples_warning_explains_filtered_samples() {
    let rendered = zero_perf_samples_diagnostic(&perf_outcome(12, 10, 0, 4)).render();

    assert!(rendered.contains("recorded 12 event"));
    assert!(rendered.contains("decoded 10 sample"));
    assert!(rendered.contains("filtered 4 stack sample"));
    assert!(rendered.contains("Python perf support"));
    assert!(rendered.contains("--show-stats"));
    assert!(!rendered.contains("idle, sleeping, or blocked"));
}

#[test]
fn high_perf_loss_warning_uses_recorded_and_lost_events() {
    let mut outcome = perf_outcome(100, 100, 100, 0);
    outcome.summary.lost_events = 25;

    let rendered = high_perf_loss_diagnostic(&outcome).unwrap().render();

    assert!(rendered.contains("dropped 25 of 125"));
    assert!(rendered.contains("20.0%"));
    assert!(rendered.contains("Lower `--rate`"));
}

#[test]
fn low_perf_loss_does_not_emit_warning() {
    let mut outcome = perf_outcome(10_000, 10_000, 10_000, 0);
    outcome.summary.lost_events = 1;

    assert!(high_perf_loss_diagnostic(&outcome).is_none());
}

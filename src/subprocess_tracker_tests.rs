use super::*;
use std::path::Path;

use crate::cli::child_command::build_profiler_command;
#[cfg(target_os = "linux")]
use crate::cli::child_command::pass_target_memory;
#[cfg(target_os = "linux")]
use crate::cli::child_env::TARGET_MEMORY_ON_STDIN_ENV;
use crate::cli::child_env::{
    MERGE_BUNDLE_DIR_ENV, PYROSCOPE_BASIC_AUTH_ENV, PYROSCOPE_BEARER_TOKEN_ENV,
    PYROSCOPE_HEADERS_ENV,
};
use crate::cli::commands::run::RunOptions;
use crate::cli::OutputFormat;
use crate::profiler::subprocess::PYTHON_GRACE_WINDOW_FLOOR;
use crate::pyroscope::PyroscopeAuth;

#[test]
fn subprocess_poll_recovers_after_transient_error() {
    let mut recovery = SubprocessPollRecovery::default();
    let failed = recovery.recover(
        123,
        Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "transient").into()),
    );
    assert!(recovery.failing);
    let repeated = recovery.recover(
        123,
        Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "transient").into()),
    );
    let recovered = recovery.recover(123, Ok(vec![Pid::from_raw(456)]));

    assert!(failed.is_empty());
    assert!(repeated.is_empty());
    assert_eq!(recovered, vec![Pid::from_raw(456)]);
    assert!(!recovery.failing);
}

fn subprocess_config(format: OutputFormat) -> SubprocessConfig {
    let Ok(rate) = crate::cli::commands::run::parse_rate_arg("150") else {
        panic!("valid test rate was rejected");
    };
    SubprocessConfig {
        output: format.default_filename().to_string(),
        formats: vec![format],
        rate,
        opts: RunOptions {
            binary_compression: Some(false),
            ..RunOptions::default()
        },
        quiet: false,
        poll_interval: Duration::from_millis(100),
        startup_timeout: Duration::from_millis(500),
        bundle_dir: None,
        control_dir: None,
    }
}

#[test]
fn spawn_tracker_rejects_zero_poll_interval() {
    let mut config = subprocess_config(OutputFormat::Binary);
    config.poll_interval = Duration::ZERO;
    let (_shutdown_tx, shutdown_rx) = std::sync::mpsc::channel();

    let error = spawn_tracker(1, Arc::new(AtomicBool::new(true)), shutdown_rx, config)
        .expect_err("zero poll interval should be rejected");

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn pending_python_subprocess_becomes_ready_once() {
    let now = Instant::now();
    let mut pending = PendingPythonSubprocesses::default();
    pending.observe(42, now);

    let ready = pending.take_ready(
        now + Duration::from_millis(500),
        Duration::from_millis(1_500),
        |_pid| Ok(chronon_process::state::ProcessLiveness::Alive),
        |pid| {
            if pid == 42 {
                Ok(true)
            } else {
                Ok(false)
            }
        },
    );
    assert_eq!(ready.ready, vec![42]);
    assert!(ready.disappeared.is_empty());
    assert!(ready.timed_out.is_empty());

    let second = pending.take_ready(
        now + Duration::from_millis(600),
        Duration::from_millis(1_500),
        |_pid| Ok(chronon_process::state::ProcessLiveness::Alive),
        |_pid| Ok(true),
    );
    assert!(
        second.ready.is_empty(),
        "ready subprocess should not be returned twice"
    );
}

#[test]
fn pending_python_subprocess_drops_when_process_exits() {
    let now = Instant::now();
    let mut pending = PendingPythonSubprocesses::default();
    pending.observe(7, now);

    let ready = pending.take_ready(
        now + Duration::from_millis(250),
        Duration::from_millis(1_500),
        |_pid| Ok(chronon_process::state::ProcessLiveness::Gone),
        |_pid| Ok(false),
    );

    assert!(ready.ready.is_empty());
    assert_eq!(ready.disappeared, vec![7]);
    assert_eq!(pending.len(), 0);
}

#[test]
fn pending_python_subprocess_times_out_after_grace_window() {
    let now = Instant::now();
    let mut pending = PendingPythonSubprocesses::default();
    pending.observe(9, now);

    let ready = pending.take_ready(
        now + Duration::from_millis(1_500),
        Duration::from_millis(1_500),
        |_pid| Ok(chronon_process::state::ProcessLiveness::Alive),
        |_pid| Ok(false),
    );

    assert!(ready.ready.is_empty());
    assert_eq!(ready.timed_out, vec![9]);
    assert_eq!(pending.len(), 0);
}

#[test]
fn pending_python_subprocess_survives_probe_failure() {
    let now = Instant::now();
    let mut pending = PendingPythonSubprocesses::default();
    pending.observe(13, now);

    let outcome = pending.take_ready(
        now + Duration::from_millis(500),
        Duration::from_millis(1_500),
        |_pid| Ok(chronon_process::state::ProcessLiveness::Alive),
        |_pid| Err(chronon_process::Error::permission_denied("EACCES").into()),
    );

    assert!(outcome.ready.is_empty());
    assert!(outcome.disappeared.is_empty());
    assert!(outcome.timed_out.is_empty());
    assert_eq!(
        pending.len(),
        1,
        "probe failure inside grace window must keep the pid pending for re-poll",
    );
}

#[test]
fn python_readiness_grace_window_respects_floor() {
    assert_eq!(
        python_readiness_grace_window(Duration::from_millis(500)),
        PYTHON_GRACE_WINDOW_FLOOR
    );
    assert_eq!(
        python_readiness_grace_window(Duration::from_millis(1_000)),
        Duration::from_millis(3_000)
    );
    assert_eq!(
        python_readiness_grace_window(Duration::from_millis(2_500)),
        Duration::from_millis(7_500)
    );
}

#[test]
fn tracking_enabled_message_describes_default_python_attach() {
    let config = subprocess_config(OutputFormat::Flamegraph);

    assert_eq!(
            subprocess_tracking_enabled_message(&config),
            "Subprocess tracking enabled (python attach; --mode wall; Python children only; grace 1.5s)"
        );
}

#[test]
fn tracking_enabled_message_describes_native_only_mode() {
    let mut config = subprocess_config(OutputFormat::Binary);
    let Ok(rate) = crate::cli::commands::run::parse_rate_arg("1000") else {
        panic!("valid test rate was rejected");
    };
    config.rate = rate;
    config.opts.capture.enable_native_only();
    config.opts.binary_compression = Some(true);

    assert_eq!(
            subprocess_tracking_enabled_message(&config),
            "Subprocess tracking enabled (--native-only; --mode wall; all children; no Python readiness wait)"
        );
}

#[test]
fn subprocess_summary_omits_zero_optional_categories() {
    let summary = SubprocessSummary {
        discovered: 24,
        exited_before_attach: 3,
        never_became_python: 0,
        failed_to_attach: 0,
    };

    assert_eq!(
        format_subprocess_summary(&summary),
        "Subprocess summary: 24 discovered, 21 attached, 3 exited before attach"
    );
}

#[test]
fn profiler_command_inherits_quiet_mode() {
    let mut config = subprocess_config(OutputFormat::Flamegraph);
    config.quiet = true;

    let cmd = build_profiler_command(Path::new("/tmp/chronon"), 4242, "profile.4242.svg", &config);

    assert!(cmd.get_args().any(|arg| arg == "--quiet"));
}

#[test]
#[cfg(target_os = "linux")]
fn profiler_command_inherits_syscall_leaf_frames() {
    // GIVEN
    let mut config = subprocess_config(OutputFormat::Gecko);
    config.opts.capture.enable_syscalls();

    // WHEN
    let cmd = build_profiler_command(
        Path::new("/tmp/chronon"),
        4242,
        "profile.4242.gecko.json",
        &config,
    );

    // THEN
    assert!(cmd.get_args().any(|arg| arg == "--syscalls"));
}

#[test]
#[cfg(target_os = "linux")]
fn profiler_command_passes_target_memory_unless_it_needs_more() {
    // GIVEN
    let own_pid = i32::try_from(std::process::id()).unwrap();
    let python = subprocess_config(OutputFormat::Binary);
    let mut native = subprocess_config(OutputFormat::Binary);
    native.opts.capture.enable_native_only();
    let mut syscalls = subprocess_config(OutputFormat::Binary);
    syscalls.opts.capture.enable_syscalls();

    // WHEN
    let passes_memory = [python, native, syscalls].map(|config| {
        let mut cmd =
            build_profiler_command(Path::new("/tmp/chronon"), own_pid, "profile.bin", &config);
        pass_target_memory(&mut cmd, own_pid, config.opts.capture);
        cmd.get_envs()
            .any(|(key, value)| key == TARGET_MEMORY_ON_STDIN_ENV && value.is_some())
    });

    // THEN
    assert_eq!(passes_memory, [true, false, false]);
}

#[test]
fn profiler_command_forwards_per_child_control_socket() {
    let mut config = subprocess_config(OutputFormat::Flamegraph);
    config.control_dir = Some("/tmp/chronon-ctl-99".into());

    let cmd = build_profiler_command(Path::new("/tmp/chronon"), 4242, "profile.4242.svg", &config);

    let args: Vec<_> = cmd.get_args().collect();

    assert!(args
        .windows(2)
        .any(|arg| arg[0] == "--control" && arg[1] == "unix:/tmp/chronon-ctl-99/4242.sock"));
}

#[test]
fn profiler_command_inherits_binary_compression_selection() {
    for (compression, expected) in [(None, "true"), (Some(false), "false"), (Some(true), "true")] {
        let mut config = subprocess_config(OutputFormat::Binary);
        config.opts.binary_compression = compression;

        let cmd =
            build_profiler_command(Path::new("/tmp/chronon"), 4242, "profile.4242.bin", &config);
        let args: Vec<_> = cmd.get_args().collect();
        let compression_args: Vec<_> = args
            .windows(2)
            .filter(|pair| pair[0] == "--binary-compression")
            .map(|pair| pair[1])
            .collect();

        assert_eq!(compression_args, [expected]);
    }
}

#[test]
fn profiler_command_omits_control_without_control_dir() {
    let config = subprocess_config(OutputFormat::Flamegraph);

    let cmd = build_profiler_command(Path::new("/tmp/chronon"), 4242, "profile.4242.svg", &config);

    assert!(!cmd.get_args().any(|arg| arg == "--control"));
}

#[test]
fn profiler_command_clears_stale_merge_bundle_env_without_bundle() {
    let config = subprocess_config(OutputFormat::Flamegraph);

    let cmd = build_profiler_command(Path::new("/tmp/chronon"), 4242, "profile.4242.svg", &config);

    assert!(cmd
        .get_envs()
        .any(|(key, value)| { key == MERGE_BUNDLE_DIR_ENV && value.is_none() }));
}

#[test]
fn profiler_command_keeps_pyroscope_headers_out_of_argv() {
    let mut config = subprocess_config(OutputFormat::Pyroscope);
    config.opts.pyroscope.service_name = Some("shared-service".to_string());
    config.opts.pyroscope.headers =
        vec![
            crate::pyroscope::PyroscopeHeader::new("Authorization", "Bearer secret-token").unwrap(),
        ];

    let cmd = build_profiler_command(
        Path::new("/tmp/chronon"),
        4242,
        "ignored.pyroscope",
        &config,
    );
    assert!(!cmd
        .get_args()
        .any(|arg| arg.to_string_lossy().contains("secret-token")));
    let args = cmd
        .get_args()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>();
    assert!(args
        .windows(2)
        .any(|pair| { pair[0] == "--pyroscope-service-name" && pair[1] == "shared-service" }));
    let value = cmd
        .get_envs()
        .find_map(|(key, value)| {
            if key == PYROSCOPE_HEADERS_ENV {
                value
            } else {
                None
            }
        })
        .unwrap();
    let headers: Vec<(String, String)> = serde_json::from_str(value.to_str().unwrap()).unwrap();

    assert_eq!(
        headers,
        vec![(
            "authorization".to_string(),
            "Bearer secret-token".to_string()
        )]
    );
    assert!(cmd
        .get_envs()
        .any(|(key, value)| { key == PYROSCOPE_BASIC_AUTH_ENV && value.is_none() }));
    assert!(cmd
        .get_envs()
        .any(|(key, value)| { key == PYROSCOPE_BEARER_TOKEN_ENV && value.is_none() }));
}

#[test]
fn profiler_command_forwards_all_output_formats() {
    let mut config = subprocess_config(OutputFormat::Flamegraph);
    config.formats.push(OutputFormat::Pyroscope);

    let cmd = build_profiler_command(Path::new("/tmp/chronon"), 4242, "profile.4242.svg", &config);
    let args = cmd
        .get_args()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>();

    assert!(args
        .windows(2)
        .any(|pair| pair[0] == "--format" && pair[1] == "flamegraph"));
    assert!(args
        .windows(2)
        .any(|pair| pair[0] == "--format" && pair[1] == "pyroscope"));
}

#[test]
fn profiler_command_forwards_target_environment_label_selectors() {
    let mut config = subprocess_config(OutputFormat::Pyroscope);
    config.opts.pyroscope.labels_from_env = vec![
        ("REGION".to_string(), "REGION".to_string()),
        (
            "deployment.environment".to_string(),
            "DEPLOYMENT".to_string(),
        ),
    ];

    let cmd = build_profiler_command(
        Path::new("/tmp/chronon"),
        4242,
        "ignored.pyroscope",
        &config,
    );
    let args = cmd
        .get_args()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>();

    let selectors = args
        .windows(2)
        .filter(|pair| pair[0] == "--pyroscope-label-from-env")
        .map(|pair| pair[1].as_ref())
        .collect::<Vec<_>>();
    assert_eq!(selectors, ["REGION", "deployment.environment=DEPLOYMENT"]);
}

#[test]
fn profiler_command_forwards_labels_to_children() {
    let mut config = subprocess_config(OutputFormat::Binary);
    config.opts.labels = vec!["rank=0".parse().unwrap(), "run=nightly".parse().unwrap()];
    config.opts.labels_from_env = vec![
        "SLURM_PROCID".parse().unwrap(),
        "rank=SLURM_PROCID".parse().unwrap(),
    ];

    let cmd = build_profiler_command(Path::new("/tmp/chronon"), 4242, "ignored.bin", &config);
    let args = cmd
        .get_args()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>();

    let labels = args
        .windows(2)
        .filter(|pair| pair[0] == "--label")
        .map(|pair| pair[1].as_ref())
        .collect::<Vec<_>>();
    let env_labels = args
        .windows(2)
        .filter(|pair| pair[0] == "--label-from-env")
        .map(|pair| pair[1].as_ref())
        .collect::<Vec<_>>();
    assert_eq!(labels, ["rank=0", "run=nightly"]);
    assert_eq!(env_labels, ["SLURM_PROCID", "rank=SLURM_PROCID"]);
}

#[test]
fn profiler_command_keeps_bearer_tokens_out_of_argv() {
    let mut config = subprocess_config(OutputFormat::Pyroscope);
    config.opts.pyroscope.auth = Some(PyroscopeAuth::Bearer(
        crate::pyroscope::PyroscopeBearerToken::new("secret-token").unwrap(),
    ));

    let cmd = build_profiler_command(
        Path::new("/tmp/chronon"),
        4242,
        "ignored.pyroscope",
        &config,
    );

    assert!(!cmd
        .get_args()
        .any(|arg| arg.to_string_lossy().contains("secret-token")));
    assert!(cmd.get_envs().any(|(key, value)| {
        key == PYROSCOPE_BEARER_TOKEN_ENV && value.is_some_and(|value| value == "secret-token")
    }));
    assert!(cmd
        .get_envs()
        .any(|(key, value)| key == PYROSCOPE_BASIC_AUTH_ENV && value.is_none()));
}

#[test]
fn profiler_command_preserves_output_format_order() {
    let mut config = subprocess_config(OutputFormat::Gecko);
    config.formats = vec![
        OutputFormat::Speedscope,
        OutputFormat::Gecko,
        OutputFormat::Binary,
    ];

    let cmd = build_profiler_command(Path::new("/tmp/chronon"), 4242, "profile", &config);
    let args: Vec<_> = cmd.get_args().collect();
    let formats: Vec<_> = args
        .windows(2)
        .filter(|pair| pair[0] == "--format")
        .map(|pair| pair[1])
        .collect();

    assert_eq!(formats, ["speedscope", "gecko", "binary"]);
}

#[test]
fn profiler_command_preserves_gecko_capture_mode_for_bundle_spools() {
    let mut config = subprocess_config(OutputFormat::Gecko);
    config.bundle_dir = Some("/tmp/chronon-bundle".into());

    let cmd = build_profiler_command(
        Path::new("/tmp/chronon"),
        4242,
        "/tmp/chronon-bundle/4242.bin",
        &config,
    );
    let args: Vec<_> = cmd.get_args().collect();

    assert!(args
        .windows(2)
        .any(|arg| arg[0] == "--format" && arg[1] == "binary"));
    assert!(args
        .windows(2)
        .any(|arg| arg[0] == "--mode" && arg[1] == "all"));
}

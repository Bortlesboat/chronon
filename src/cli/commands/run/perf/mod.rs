//! `chronon run --perf` CLI glue.

use std::io::{IsTerminal, Write};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chronon_perf::{
    ErrorStatsFormatter, PerfOutputFormat, PerfProgressCallback, PerfProgressSnapshot,
    PerfReplayProgressCallback, PerfReplayProgressSnapshot, PerfRunOptions,
};
use chronon_python_engine::runtime::{
    detect_live_python_version, detect_python_version_from_executable, DetectedPythonVersion,
};
use colored::{Color, Colorize};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};

use crate::cli::output::{
    clear_progress_line_if_needed, ensure_process_exists, fatal_with, mark_progress_line_active,
    output_write_error_diagnostic, progress_ui_enabled, symbols, warn_with, write_profile_summary,
    write_status_line, CliDiagnostic,
};
use crate::cli::stats_output::{print_section_header, print_stat};
use crate::cli::PythonVersion;

use super::{format_command, RunConfig};

const PERF_PROGRESS_UPDATE_INTERVAL: Duration = Duration::from_millis(100);
const HIGH_PERF_LOSS_PERCENT: u64 = 1;

pub(super) fn run_attach(pid: i32, running: Arc<AtomicBool>, config: &RunConfig) -> ExitCode {
    let pid = chronon_perf::thread_group_id(pid);
    ensure_process_exists(pid);
    warn_if_python_perf_map_missing(pid);

    print_attaching(pid);
    super::session::print_profiling_banner(config.duration, config.rate);
    print_perf_mode_banner(config);
    warn_if_rate_clamped(config);

    let mut options = match options_from_config(config) {
        Ok(options) => options,
        Err(diagnostic) => fatal_with(diagnostic),
    };
    options.python_version = detect_live_python_version(pid)
        .and_then(python_version_tuple)
        .unwrap_or_default();
    options.capture_metadata = match super::build_capture_metadata(pid, config) {
        Ok(metadata) => metadata,
        Err(diagnostic) => fatal_with(diagnostic),
    };
    let result = chronon_perf::run_attach(pid, running, options);

    match result {
        Ok(outcome) => {
            finish_perf_run(config, outcome);
            ExitCode::SUCCESS
        }
        Err(err) if is_replay_cancelled(err.as_ref()) => replay_cancelled(),
        Err(err) => fatal_with(perf_error_diagnostic(err, config.opts.capture.kernel())),
    }
}

pub(super) fn run_spawn(
    command: &[String],
    running: Arc<AtomicBool>,
    config: &RunConfig,
) -> ExitCode {
    write_status_line(format_args!(
        "{} Running: {}",
        symbols::BULLET.cyan(),
        format_command(command).yellow().bold()
    ));
    super::session::print_profiling_banner(config.duration, config.rate);
    print_perf_mode_banner(config);
    warn_if_rate_clamped(config);

    let mut options = match options_from_config(config) {
        Ok(options) => options,
        Err(diagnostic) => fatal_with(diagnostic),
    };
    options.python_version = command
        .first()
        .and_then(|program| detect_python_version_from_executable(program))
        .and_then(python_version_tuple)
        .unwrap_or_default();
    let result = chronon_perf::run_spawn_with_target(command, running, options, |pid, options| {
        print_attaching(pid);
        options.capture_metadata = super::build_capture_metadata(pid, config)?;
        Ok(())
    });

    match result {
        Ok(outcome) => {
            let exit_code = exit_code_from_perf_status(outcome.exit_status);
            finish_perf_run(config, outcome);
            exit_code
        }
        Err(err) if is_replay_cancelled(err.as_ref()) => replay_cancelled(),
        Err(err) => fatal_with(perf_error_diagnostic(err, config.opts.capture.kernel())),
    }
}

fn is_replay_cancelled(err: &(dyn std::error::Error + 'static)) -> bool {
    find_source::<chronon_perf::PerfReplayCancelled>(err).is_some()
}

fn replay_cancelled() -> ExitCode {
    write_status_line(format_args!(
        "{} Perf replay interrupted by user",
        symbols::BULLET.yellow()
    ));
    ExitCode::from(130)
}

fn exit_code_from_perf_status(exit_status: Option<chronon_perf::PerfExitStatus>) -> ExitCode {
    exit_status
        .and_then(chronon_perf::PerfExitStatus::exit_code)
        .map(|code| ExitCode::from(code as u8))
        .unwrap_or(ExitCode::SUCCESS)
}

pub(super) fn validate_spawn_command(
    command: &[String],
    requested_kernel: bool,
) -> Result<(), CliDiagnostic> {
    chronon_perf::preflight_spawn_command(command)
        .map_err(|err| perf_error_diagnostic(err, requested_kernel))
}

fn options_from_config(config: &RunConfig) -> Result<PerfRunOptions, CliDiagnostic> {
    let format = perf_format(config.primary_format()).ok_or_else(|| {
        CliDiagnostic::error("`--perf` requires a local output format.").fix(
            "Choose one of flamegraph, binary, gecko, speedscope, chrometrace, or stackcollapse.",
        )
    })?;

    Ok(PerfRunOptions {
        output: config.output.clone(),
        format,
        duration: config.duration.unwrap_or(Duration::ZERO),
        rate: config
            .rate
            .per_second()
            .map_or(0, std::num::NonZeroU64::get),
        binary_compression: config.opts.binary_compression_enabled(),
        gecko_skip_idle: config.opts.gecko_skip_idle,
        full_filenames: config.opts.full_filenames,
        show_python_runtime: config.opts.capture.show_python_runtime(),
        hide_importlib: config.opts.capture.hide_importlib(),
        python_version: (0, 0, 0),
        capture_metadata: Default::default(),
        include_kernel: config.opts.capture.kernel(),
        inherit_child_processes: config.subprocesses,
        native_stack_size: config
            .opts
            .capture
            .native_stack_size()
            .map(|value| u32::try_from(value.get().get()).unwrap_or(u32::MAX)),
        kernel_unavailable: Some(Arc::new(warn_kernel_unavailable)),
        progress: perf_progress_callback(config),
        replay_progress: perf_replay_progress_callback(config),
    })
}

fn python_version_tuple(version: DetectedPythonVersion) -> Option<(u8, u8, u8)> {
    PythonVersion::try_from((version.major, version.minor, version.patch.unwrap_or(0)))
        .ok()
        .map(PythonVersion::as_tuple)
}

fn warn_kernel_unavailable() {
    let paranoid = chronon_perf::perf_event_paranoid()
        .map(|value| format!(" (kernel.perf_event_paranoid = {value})"))
        .unwrap_or_default();
    warn_with(
        CliDiagnostic::warning("Kernel stacks are unavailable; capturing user stacks only.")
            .detail(format!(
                "The kernel rejected perf sampling with kernel frames enabled{paranoid}."
            ))
            .fix("Set `kernel.perf_event_paranoid` to 1 or lower, grant CAP_PERFMON, or pass `--kernel false` to opt out."),
    );
}

fn print_attaching(pid: i32) {
    write_status_line(format_args!(
        "{} Attaching to process {} (perf mode)...",
        symbols::BULLET.cyan(),
        pid.to_string().yellow().bold()
    ));
}

fn print_perf_mode_banner(config: &RunConfig) {
    let scope = if config.subprocesses {
        "sampling CPU time, subprocesses included"
    } else {
        "sampling CPU time"
    };
    write_status_line(format_args!(
        "{} Perf mode: {scope}",
        symbols::BULLET.blue()
    ));
}

fn warn_if_rate_clamped(config: &RunConfig) {
    let Some(kernel_max) = chronon_perf::max_sample_rate() else {
        return;
    };
    if config
        .rate
        .per_second()
        .is_some_and(|rate| rate.get() > kernel_max)
    {
        warn_with(
            CliDiagnostic::warning(format!(
                "Requested rate {} exceeds the kernel limit; sampling at {}.",
                config.rate,
                super::config::format_rate(kernel_max)
            ))
            .detail(format!(
                "`kernel.perf_event_max_sample_rate` = {kernel_max}."
            ))
            .fix("Raise the sysctl if you need a faster rate."),
        );
    }
}

fn finish_perf_run(config: &RunConfig, outcome: chronon_perf::PerfRunOutcome) {
    write_perf_summary(&outcome, config);

    if outcome.replay.output_samples > 0 {
        write_profile_summary(&config.output, config.primary_format());
    }
}

fn write_perf_summary(outcome: &chronon_perf::PerfRunOutcome, config: &RunConfig) {
    write_status_line(format_args!(""));
    let output_samples = outcome.replay.output_samples;
    let sources = if config.stats_format.is_some() || outcome.summary.lost_events > 0 {
        format!(
            " from {} recorded perf events ({} lost)",
            outcome.summary.sample_events.to_string().cyan(),
            outcome.summary.lost_events.to_string().yellow()
        )
    } else {
        String::new()
    };
    write_status_line(format_args!(
        "{} Collected {} samples{sources} in {:.1}s",
        symbols::BULLET.green(),
        output_samples.to_string().cyan().bold(),
        outcome.elapsed_secs
    ));

    if output_samples == 0 {
        warn_with(zero_perf_samples_diagnostic(outcome));
    }
    if let Some(diagnostic) = high_perf_loss_diagnostic(outcome) {
        warn_with(diagnostic);
    }

    match config.stats_format {
        Some(crate::cli::StatsFormat::Text) => print_perf_stats(outcome),
        Some(crate::cli::StatsFormat::Json) => print_perf_stats_json(outcome),
        None => {}
    }
}

fn high_perf_loss_diagnostic(outcome: &chronon_perf::PerfRunOutcome) -> Option<CliDiagnostic> {
    let lost = outcome.summary.lost_events;
    let total = outcome.summary.sample_events.saturating_add(lost);
    if lost == 0
        || total == 0
        || u128::from(lost) * 100 < u128::from(total) * u128::from(HIGH_PERF_LOSS_PERCENT)
    {
        return None;
    }

    Some(
        CliDiagnostic::warning(format!(
            "Linux perf dropped {lost} of {total} sampling events ({:.1}%).",
            percentage(lost, total)
        ))
        .detail(
            "The profile is valid, but it may underrepresent the busiest threads because the recorder could not drain events fast enough.",
        )
        .fix(
            "Lower `--rate`, profile fewer subprocesses, or reserve CPU capacity for Chronon.",
        ),
    )
}

fn zero_perf_samples_diagnostic(outcome: &chronon_perf::PerfRunOutcome) -> CliDiagnostic {
    let mut diagnostic = CliDiagnostic::warning("Chronon did not collect any perf stack samples.");
    if outcome.summary.sample_events > 0
        || outcome.summary.samples > 0
        || outcome.replay.filtered_stack_samples > 0
    {
        diagnostic = diagnostic
            .detail(format!(
                "Perf recorded {} event(s), decoded {} sample(s), and filtered {} stack sample(s), but none produced output frames.",
                outcome.summary.sample_events,
                outcome.summary.samples,
                outcome.replay.filtered_stack_samples
            ))
            .fix("Check whether Python perf support is enabled, reduce `--native-stack-size` if stacks are truncated, or retry with `--show-stats` to inspect perf sample quality.");
    } else {
        diagnostic = diagnostic
            .detail("Perf mode samples CPU time only, so a target that was idle, sleeping, or blocked the whole run produces no samples.")
            .fix("Profile without `--perf` for wall-clock sampling of idle targets, or use a longer duration to catch short bursts of activity.");
    }
    diagnostic
}

fn print_perf_stats_json(outcome: &chronon_perf::PerfRunOutcome) {
    let value = perf_stats_json_value(outcome);
    if let Ok(rendered) = serde_json::to_string(&value) {
        let _ = writeln!(std::io::stderr(), "{rendered}");
    }
}

fn perf_stats_json_value(outcome: &chronon_perf::PerfRunOutcome) -> serde_json::Value {
    let summary = &outcome.summary;
    let recording_failures = summary.sample_events.saturating_sub(summary.samples);
    let sample_errors: serde_json::Map<String, serde_json::Value> = summary
        .error_stats
        .iter_nonzero()
        .map(|(kind, count)| (format!("{kind:?}"), serde_json::json!(count)))
        .collect();
    serde_json::json!({
        "perf_stats": {
            "wall_time_secs": outcome.elapsed_secs,
            "target_rate_hz": outcome.effective_rate,
            "perf_events": summary.sample_events,
            "decoded_samples": summary.samples,
            "output_samples": outcome.replay.output_samples,
            "recording_failures": recording_failures,
            "success_rate": percentage(summary.samples, summary.sample_events),
            "kernel_stacks_enabled": summary.kernel_enabled,
            "recording_drops": {
                "kernel_lost_events": summary.lost_events,
                "missing_pid_samples": summary.missing_pid_samples,
                "missing_tid_samples": summary.missing_tid_samples,
                "idle_tid_samples": summary.idle_tid_samples,
                "missing_timestamp_samples": summary.missing_timestamp_samples,
                "empty_stack_samples": summary.empty_stack_samples,
            },
            "unwind_quality": {
                "truncated_stack_markers": summary.truncated_frame_markers,
                "ignored_user_callchain_frames": summary.ignored_user_callchain_frames,
                "filtered_stack_samples": outcome.replay.filtered_stack_samples,
                "sample_error_total": summary.error_stats.total(),
            },
            "sample_errors": sample_errors,
        }
    })
}

struct PerfProgressState {
    last_update: Instant,
    tick: usize,
}

struct PerfReplayProgressState {
    pb: Option<ProgressBar>,
    last_position: u64,
}

fn perf_progress_callback(config: &RunConfig) -> Option<PerfProgressCallback> {
    if !perf_progress_ui_enabled(config) {
        return None;
    }

    let detailed = config.stats_format.is_some();
    let state = Arc::new(Mutex::new(PerfProgressState {
        last_update: Instant::now(),
        tick: 0,
    }));

    Some(Arc::new(move |snapshot| {
        let mut state = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.last_update.elapsed() < PERF_PROGRESS_UPDATE_INTERVAL {
            return;
        }
        state.last_update = Instant::now();
        state.tick = state.tick.wrapping_add(1);
        print_perf_progress(&snapshot, state.tick, detailed);
    }))
}

fn perf_replay_progress_callback(config: &RunConfig) -> Option<PerfReplayProgressCallback> {
    if !perf_progress_ui_enabled(config) {
        return None;
    }

    let output = config.output.clone();
    let format_label = config.primary_format().label().to_string();
    let state = Arc::new(Mutex::new(PerfReplayProgressState {
        pb: None,
        last_position: 0,
    }));

    Some(Arc::new(move |snapshot| {
        let mut state = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        print_perf_replay_progress(&snapshot, &mut state, &output, &format_label);
    }))
}

fn perf_progress_ui_enabled(config: &RunConfig) -> bool {
    !config.quiet && progress_ui_enabled() && std::io::stderr().is_terminal()
}

fn print_perf_replay_progress(
    snapshot: &PerfReplayProgressSnapshot,
    state: &mut PerfReplayProgressState,
    output: &str,
    format_label: &str,
) {
    if state.pb.is_none() {
        clear_progress_line_if_needed();
        write_status_line(format_args!(
            "{} Processing perf samples -> {} ({})",
            symbols::BULLET.blue(),
            output.cyan().bold(),
            format_label.bright_black()
        ));
        state.pb = Some(new_perf_replay_progress_bar(snapshot.total_samples));
        state.last_position = 0;
    }

    if let Some(pb) = state.pb.as_ref() {
        let position = snapshot.processed_samples.min(snapshot.total_samples);
        if position >= state.last_position {
            pb.inc(position - state.last_position);
        } else {
            pb.set_position(position);
        }
        pb.set_message(format!(
            "{} output, {} filtered",
            snapshot.output_samples, snapshot.filtered_stack_samples
        ));
        state.last_position = position;
        if snapshot.finished {
            pb.finish_and_clear();
        }
    }

    if snapshot.finished {
        state.pb = None;
        state.last_position = 0;
    }
}

fn new_perf_replay_progress_bar(total: u64) -> ProgressBar {
    let pb = ProgressBar::with_draw_target(Some(total), ProgressDrawTarget::stderr());
    if let Ok(style) = ProgressStyle::with_template(
        "  {spinner:.cyan} {bar:34.cyan/bright.black} {percent:>3}% | {human_pos}/{human_len} samples | {msg}",
    ) {
        pb.set_style(style.progress_chars("\u{2588}\u{2592}\u{2591}"));
    }
    pb.enable_steady_tick(Duration::from_millis(80));
    pb
}

fn print_perf_progress(snapshot: &PerfProgressSnapshot, tick: usize, detailed: bool) {
    let summary = &snapshot.summary;
    let elapsed = snapshot.elapsed_secs.max(0.001);
    let event_rate = summary.sample_events as f64 / elapsed;
    let dropped = chronon_perf::dropped_sample_count(summary);
    let errors = summary.error_stats.total();
    let dot = match tick % 4 {
        0 => symbols::BULLET.bright_black(),
        1 => symbols::BULLET.cyan(),
        2 => symbols::BULLET.bright_cyan(),
        _ => symbols::BULLET.cyan(),
    };

    let mut stderr = std::io::stderr().lock();
    let _ = write!(
        stderr,
        "\r\x1b[2K{} {} {} {} {} {}",
        dot,
        format!("{:.1}s", snapshot.elapsed_secs).cyan(),
        "samples".bright_black(),
        summary.samples.to_string().cyan(),
        "active".bright_black(),
        snapshot.active_processes.to_string().cyan(),
    );
    if detailed {
        let _ = write!(
            stderr,
            " {} {} {} {} {} {} {} {} {} {}",
            "events".bright_black(),
            summary.sample_events.to_string().cyan(),
            "@".bright_black(),
            format!("{event_rate:.1}Hz").cyan(),
            "lost".bright_black(),
            summary.lost_events.to_string().yellow(),
            "dropped".bright_black(),
            dropped.to_string().yellow(),
            "errors".bright_black(),
            errors.to_string().yellow(),
        );
        if summary.truncated_frame_markers > 0 {
            let _ = write!(
                stderr,
                " {} {}",
                "truncated".bright_black(),
                summary.truncated_frame_markers.to_string().yellow()
            );
        }
    }
    let _ = stderr.flush();
    mark_progress_line_active();
}

fn print_perf_stats(outcome: &chronon_perf::PerfRunOutcome) {
    let summary = &outcome.summary;
    let recording_failures = summary.sample_events.saturating_sub(summary.samples);
    let success_rate = percentage(summary.samples, summary.sample_events);

    print_section_header("Perf Recording Statistics", Color::Green);

    write_status_line(format_args!("\n{}", "Basic Statistics:".cyan().bold()));
    print_stat(
        "Wall time:",
        format!("{:.3} seconds", outcome.elapsed_secs),
        Color::Yellow,
    );
    print_stat(
        "Target rate:",
        format!("{} Hz", outcome.effective_rate),
        Color::Magenta,
    );
    print_stat(
        "Perf events:",
        summary.sample_events.to_string(),
        Color::Magenta,
    );
    print_stat(
        "Decoded samples:",
        summary.samples.to_string(),
        Color::Green,
    );
    print_stat(
        "Output samples:",
        outcome.replay.output_samples.to_string(),
        Color::Green,
    );
    print_stat(
        "Recording failures:",
        format!(
            "{recording_failures} ({:.2}%)",
            percentage(recording_failures, summary.sample_events)
        ),
        if recording_failures == 0 {
            Color::Green
        } else {
            Color::Yellow
        },
    );
    print_stat(
        "Success rate:",
        format!("{success_rate:.2}%"),
        if success_rate >= 95.0 {
            Color::Green
        } else {
            Color::Yellow
        },
    );

    write_status_line(format_args!("\n{}", "Recording Drops:".cyan().bold()));
    print_perf_counter("Kernel lost events:", summary.lost_events);
    print_perf_counter("Missing PID samples:", summary.missing_pid_samples);
    print_perf_counter("Missing TID samples:", summary.missing_tid_samples);
    print_perf_counter("Idle TID samples:", summary.idle_tid_samples);
    print_perf_counter(
        "Missing timestamp samples:",
        summary.missing_timestamp_samples,
    );
    print_perf_counter("Empty stack samples:", summary.empty_stack_samples);

    write_status_line(format_args!("\n{}", "Unwind Quality:".cyan().bold()));
    print_perf_counter("Truncated stack markers:", summary.truncated_frame_markers);
    print_perf_counter(
        "Ignored user callchain frames:",
        summary.ignored_user_callchain_frames,
    );
    print_perf_counter(
        "Chronon filtered bad stacks:",
        outcome.replay.filtered_stack_samples,
    );
    print_perf_counter("Sample decode errors:", summary.error_stats.total());
    print_stat(
        "Kernel stacks:",
        if summary.kernel_enabled {
            "enabled"
        } else {
            "disabled"
        },
        if summary.kernel_enabled {
            Color::Green
        } else {
            Color::Yellow
        },
    );

    write_status_line(format_args!(
        "\n{}",
        "Perf Sample Error Statistics".cyan().bold()
    ));
    let formatter =
        ErrorStatsFormatter::new(&summary.error_stats, summary.sample_events, summary.samples);
    for line in formatter.to_string().lines() {
        write_status_line(format_args!("{line}"));
    }
}

fn print_perf_counter(label: &str, value: u64) {
    let color = if value == 0 {
        Color::Green
    } else {
        Color::Yellow
    };
    print_stat(label, value.to_string(), color);
}

fn percentage(part: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        part as f64 / total as f64 * 100.0
    }
}

fn perf_format(format: crate::cli::OutputFormat) -> Option<PerfOutputFormat> {
    Some(match format {
        crate::cli::OutputFormat::Flamegraph => PerfOutputFormat::Flamegraph,
        crate::cli::OutputFormat::Binary => PerfOutputFormat::Binary,
        crate::cli::OutputFormat::Gecko => PerfOutputFormat::Gecko,
        crate::cli::OutputFormat::Speedscope => PerfOutputFormat::Speedscope,
        crate::cli::OutputFormat::Chrometrace => PerfOutputFormat::Chrometrace,
        crate::cli::OutputFormat::Stackcollapse => PerfOutputFormat::Stackcollapse,
        crate::cli::OutputFormat::Pyroscope => return None,
    })
}

fn perf_error_diagnostic(
    err: Box<dyn std::error::Error + Send + Sync>,
    requested_kernel: bool,
) -> CliDiagnostic {
    let err = match err.downcast::<CliDiagnostic>() {
        Ok(diagnostic) => return *diagnostic,
        Err(err) => err,
    };
    if let Some(command_err) = find_source::<chronon_perf::PerfCommandError>(err.as_ref()) {
        let cause = std::error::Error::source(command_err)
            .map_or_else(|| err.to_string(), ToString::to_string);
        return CliDiagnostic::error(format!(
            "Chronon couldn't start `{}`.",
            command_err.program()
        ))
        .cause(cause)
        .fix("Check the command path, executable permissions, and any required environment.");
    }
    if let Some(output_err) = find_source::<chronon_perf::PerfOutputError>(err.as_ref()) {
        if let Some(io_err) = find_source::<std::io::Error>(output_err) {
            return output_write_error_diagnostic(output_err.output(), io_err);
        }
        return CliDiagnostic::error(format!(
            "Chronon collected samples, but couldn't write `{}`.",
            output_err.output()
        ))
        .cause(output_err.to_string())
        .fix("Check the output path and retry with a writable destination.");
    }
    if is_process_gone_error(err.as_ref()) {
        return CliDiagnostic::error("The target process exited before Chronon could attach.")
            .cause(err.to_string())
            .fix("Retry while the process is still running, or launch it under `chronon run --perf -- <command>`.");
    }
    if is_perf_resource_error(err.as_ref()) {
        return CliDiagnostic::error("Chronon could not allocate Linux perf recording resources.")
            .cause(err.to_string())
            .detail(
                "Perf setup needs kernel buffers, memory-lock budget, and file descriptors for the target processes.",
            )
            .fix(
                "Lower `--native-stack-size`, reduce the profiled process tree, raise file-descriptor limits, or free memory before retrying.",
            );
    }
    if is_permission_error(err.as_ref()) {
        let paranoid = chronon_perf::perf_event_paranoid()
            .map(|value| format!(" (kernel.perf_event_paranoid = {value})"))
            .unwrap_or_default();
        let mut diagnostic =
            CliDiagnostic::error("Chronon does not have permission to use Linux perf.")
                .cause(err.to_string())
                .detail(format!("The kernel denied perf event setup{paranoid}."))
                .detail(
                    "Even at lower paranoid levels, unprivileged runs are usually blocked by the \
                     perf ring-buffer memory-lock budget (`kernel.perf_event_mlock_kb`).",
                );
        if requested_kernel {
            diagnostic = diagnostic.detail(
                "If only kernel stacks are blocked, `--kernel false` avoids the kernel-frame request and still collects user-space stacks.",
            );
        }
        let fix = if requested_kernel {
            "Set `kernel.perf_event_paranoid` to -1 \
             (`sudo sysctl kernel.perf_event_paranoid=-1`), run as root, grant \
             CAP_PERFMON, raise `kernel.perf_event_mlock_kb`, lower \
             `--native-stack-size`, or retry with `--kernel false` for user-space stacks only."
        } else {
            "Set `kernel.perf_event_paranoid` to -1 \
             (`sudo sysctl kernel.perf_event_paranoid=-1`), run as root, or grant \
             CAP_PERFMON. If the failure is the perf ring-buffer memory-lock budget, raise \
             `kernel.perf_event_mlock_kb` or lower `--native-stack-size`."
        };
        return diagnostic.fix(fix);
    }
    CliDiagnostic::error("Chronon perf mode stopped before it could finish cleanly.")
        .cause(err.to_string())
        .fix("Retry with a lower rate if the target is under heavy load.")
}

fn find_source<'a, E: std::error::Error + 'static>(
    err: &'a (dyn std::error::Error + 'static),
) -> Option<&'a E> {
    std::iter::successors(Some(err), |err| err.source()).find_map(|err| err.downcast_ref::<E>())
}

fn is_permission_error(err: &(dyn std::error::Error + 'static)) -> bool {
    std::iter::successors(Some(err), |err| err.source()).any(|err| {
        err.downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::PermissionDenied)
    })
}

fn is_process_gone_error(err: &(dyn std::error::Error + 'static)) -> bool {
    std::iter::successors(Some(err), |err| err.source()).any(|err| {
        err.downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| io_err.raw_os_error() == Some(libc::ESRCH))
    })
}

fn is_perf_resource_error(err: &(dyn std::error::Error + 'static)) -> bool {
    std::iter::successors(Some(err), |err| err.source()).any(|err| {
        err.downcast_ref::<std::io::Error>().is_some_and(|io_err| {
            matches!(
                io_err.raw_os_error(),
                Some(libc::ENOMEM | libc::EMFILE | libc::ENFILE)
            )
        })
    })
}

fn warn_if_python_perf_map_missing(pid: i32) {
    use chronon_process::startup::linux;
    let executable_is_python =
        linux::classify_process_executable(pid).is_ok_and(|kind| kind.is_python_binary());
    let has_loaded_libpython = linux::process_has_loaded_libpython(pid).unwrap_or(false);
    if !executable_is_python && !has_loaded_libpython {
        return;
    }

    let path = chronon_perf::python_perf_map_path(pid);
    if path.exists() {
        return;
    }

    warn_with(
        CliDiagnostic::warning(format!(
            "Python perf map `{}` was not found.",
            path.display()
        ))
        .detail("Perf attach mode can only resolve Python frames when the running Python process already has perf support enabled.")
        .fix(format!(
            "Start the target with `-X perf` or `{}`=1, then attach again.",
            chronon_perf::PYTHON_PERF_SUPPORT_ENV
        )),
    );
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::time::Duration;

    use crate::cli::{OutputFormat, StartupMethod};

    use super::{
        exit_code_from_perf_status, high_perf_loss_diagnostic, options_from_config,
        perf_error_diagnostic, perf_progress_callback, perf_replay_progress_callback,
        perf_stats_json_value, validate_spawn_command, zero_perf_samples_diagnostic, RunConfig,
    };

    fn quiet_config() -> RunConfig {
        RunConfig {
            output: "profile.gecko.json".to_string(),
            formats: vec![OutputFormat::Gecko],
            duration: None,
            rate: super::super::SampleRate::PerSecond(std::num::NonZeroU64::new(1_000).unwrap()),
            control: None,
            stats_format: Some(crate::cli::StatsFormat::Text),
            quiet: true,
            subprocesses: false,
            poll_interval: Duration::from_millis(50),
            opts: Default::default(),
            startup_timeout: Duration::from_secs(5),
            bundle: None,
            startup_method: StartupMethod::TraceExec,
        }
    }

    #[test]
    fn quiet_disables_perf_progress_callbacks() {
        let config = quiet_config();

        assert!(perf_progress_callback(&config).is_none());
        assert!(perf_replay_progress_callback(&config).is_none());
    }

    #[test]
    fn perf_options_do_not_inherit_children_by_default() {
        let config = quiet_config();

        assert!(options_from_config(&config).is_ok_and(|options| !options.inherit_child_processes));
    }

    #[test]
    fn perf_options_inherit_children_when_subprocesses_requested() {
        let mut config = quiet_config();
        config.subprocesses = true;

        assert!(options_from_config(&config).is_ok_and(|options| options.inherit_child_processes));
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
            perf_error_diagnostic(Box::new(io::Error::from_raw_os_error(libc::EPERM)), false)
                .render();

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

        let rendered = perf_error_diagnostic(Box::new(err), true).render();

        assert!(rendered.contains("couldn't write `profile.svg`"));
        assert!(rendered.contains("writable directory"));
        assert!(!rendered.contains("permission to use Linux perf"));
        assert!(!rendered.contains("kernel.perf_event_paranoid"));
    }

    #[test]
    fn perf_process_gone_error_has_attach_race_diagnostic() {
        let rendered =
            perf_error_diagnostic(Box::new(io::Error::from_raw_os_error(libc::ESRCH)), true)
                .render();

        assert!(rendered.contains("exited before Chronon could attach"));
        assert!(rendered.contains("still running"));
        assert!(!rendered.contains("lower rate"));
    }

    #[test]
    fn perf_plain_missing_file_error_is_not_attach_race() {
        let rendered =
            perf_error_diagnostic(Box::new(io::Error::from_raw_os_error(libc::ENOENT)), true)
                .render();

        assert!(rendered.contains("perf mode stopped"));
        assert!(!rendered.contains("exited before Chronon could attach"));
    }

    #[test]
    fn perf_resource_error_has_resource_guidance() {
        let rendered =
            perf_error_diagnostic(Box::new(io::Error::from_raw_os_error(libc::ENOMEM)), true)
                .render();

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
        chronon_perf::PerfRunOutcome {
            summary: chronon_perf::PerfSummary {
                sample_events,
                samples: decoded_samples,
                ..Default::default()
            },
            elapsed_secs: 0.1,
            exit_status: None,
            replay: chronon_perf::PerfReplaySummary {
                output_samples,
                filtered_stack_samples,
            },
            effective_rate: 100,
        }
    }

    #[test]
    fn perf_stats_json_reports_recording_and_replay_counts() {
        let value = perf_stats_json_value(&perf_outcome(12, 10, 8, 2));
        let stats = &value["perf_stats"];

        assert_eq!(stats["perf_events"], 12);
        assert_eq!(stats["decoded_samples"], 10);
        assert_eq!(stats["output_samples"], 8);
        assert_eq!(stats["recording_failures"], 2);
        assert_eq!(stats["unwind_quality"]["filtered_stack_samples"], 2);
        let success_rate = stats["success_rate"]
            .as_f64()
            .expect("success rate should be numeric");
        assert!((success_rate - 1000.0 / 12.0).abs() < 1e-12);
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
}

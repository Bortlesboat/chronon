//! Perf recording and replay progress rendering.

use std::io::{IsTerminal, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chronon_perf::{
    PerfProgressCallback, PerfProgressSnapshot, PerfReplayProgressCallback,
    PerfReplayProgressSnapshot,
};
use colored::Colorize;
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};

use crate::cli::output::{
    clear_progress_line_if_needed, mark_progress_line_active, progress_ui_enabled, symbols,
    write_status_line,
};

use super::RunConfig;

const PERF_PROGRESS_UPDATE_INTERVAL: Duration = Duration::from_millis(100);

struct PerfProgressState {
    last_update: Instant,
    tick: usize,
}

struct PerfReplayProgressState {
    pb: Option<ProgressBar>,
    last_position: u64,
}

pub(super) fn perf_progress_callback(config: &RunConfig) -> Option<PerfProgressCallback> {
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

pub(super) fn perf_replay_progress_callback(
    config: &RunConfig,
) -> Option<PerfReplayProgressCallback> {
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

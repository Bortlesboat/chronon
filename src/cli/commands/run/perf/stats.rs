//! Perf completion summaries and statistics rendering.
//!
//! Recording counters describe events accepted from the perf ring buffer.
//! Native unwind issue counters describe problems encountered after an event
//! was decoded, and multiple issue kinds can be attributed to one sample.

use std::fmt::Write as _;
use std::io::Write;

use colored::{Color, Colorize};

use crate::cli::output::{symbols, warn_with, write_profile_summary, write_status_line};
use crate::cli::stats_output::{
    format_count, native_unwind_fallback_label, print_section_header, print_stat,
};

use super::diagnostics::{high_perf_loss_diagnostic, zero_perf_samples_diagnostic};
use super::RunConfig;

const fn native_unwind_fallback_kind(
    kind: chronon_perf::UnwindFallbackKind,
) -> Option<chronon::NativeUnwindFallbackKind> {
    match kind {
        chronon_perf::UnwindFallbackKind::NoModule => {
            Some(chronon::NativeUnwindFallbackKind::NoModule)
        }
        chronon_perf::UnwindFallbackKind::NoModuleUnwindData => {
            Some(chronon::NativeUnwindFallbackKind::NoModuleUnwindData)
        }
        chronon_perf::UnwindFallbackKind::EhFrameHdrLookup => {
            Some(chronon::NativeUnwindFallbackKind::EhFrameHdrLookup)
        }
        chronon_perf::UnwindFallbackKind::DwarfCfiIndexLookup => {
            Some(chronon::NativeUnwindFallbackKind::DwarfCfiIndexLookup)
        }
        chronon_perf::UnwindFallbackKind::DwarfFdeRead => {
            Some(chronon::NativeUnwindFallbackKind::DwarfFdeRead)
        }
        chronon_perf::UnwindFallbackKind::DwarfUnwindInfo => {
            Some(chronon::NativeUnwindFallbackKind::DwarfUnwindInfo)
        }
        chronon_perf::UnwindFallbackKind::DwarfStackPointerMovedBackwards => {
            Some(chronon::NativeUnwindFallbackKind::DwarfStackPointerMovedBackwards)
        }
        chronon_perf::UnwindFallbackKind::DwarfDidNotAdvance => {
            Some(chronon::NativeUnwindFallbackKind::DwarfDidNotAdvance)
        }
        chronon_perf::UnwindFallbackKind::DwarfCouldNotRecoverCfa => {
            Some(chronon::NativeUnwindFallbackKind::DwarfCouldNotRecoverCfa)
        }
        chronon_perf::UnwindFallbackKind::DwarfCouldNotRecoverReturnAddress => {
            Some(chronon::NativeUnwindFallbackKind::DwarfCouldNotRecoverReturnAddress)
        }
        chronon_perf::UnwindFallbackKind::DwarfCouldNotRecoverFramePointer => {
            Some(chronon::NativeUnwindFallbackKind::DwarfCouldNotRecoverFramePointer)
        }
        _ => None,
    }
}

pub(super) const fn unwind_fallback_key(kind: chronon_perf::UnwindFallbackKind) -> &'static str {
    match native_unwind_fallback_kind(kind) {
        Some(kind) => kind.key(),
        None => "other_unwind_format",
    }
}

pub(super) const fn unwind_fallback_description(
    kind: chronon_perf::UnwindFallbackKind,
) -> &'static str {
    match native_unwind_fallback_kind(kind) {
        Some(kind) => native_unwind_fallback_label(kind),
        None => "Other unwind format:",
    }
}

/// Return the perf report label for one post-decode unwind issue.
///
/// The frame-pointer direction failure is a terminal condition that can leave
/// a useful partial stack. Its generic description sounds like a sample decode
/// failure, so perf reports use wording that describes the actual aftermath.
fn native_unwind_error_description(kind: chronon_perf::SampleErrorKind) -> &'static str {
    match kind {
        chronon_perf::SampleErrorKind::NativeFramehopMovedBackwards => {
            "Frame-pointer unwind stopped (non-forward pointer)"
        }
        _ => kind.description(),
    }
}

pub(super) fn finish_perf_run(config: &RunConfig, outcome: chronon_perf::PerfRunOutcome) {
    write_perf_summary(&outcome, config);

    if outcome.replay.local_output_samples > 0 {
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

fn print_perf_stats_json(outcome: &chronon_perf::PerfRunOutcome) {
    let value = perf_stats_json_value(outcome);
    if let Ok(rendered) = serde_json::to_string(&value) {
        let _ = writeln!(std::io::stderr(), "{rendered}");
    }
}

pub(super) fn perf_stats_json_value(outcome: &chronon_perf::PerfRunOutcome) -> serde_json::Value {
    let summary = &outcome.summary;
    let recording_failures = summary.sample_events.saturating_sub(summary.samples);
    let sample_errors: serde_json::Map<String, serde_json::Value> = summary
        .error_stats
        .nonzero_counts()
        .map(|(kind, count)| (format!("{kind:?}"), serde_json::json!(count)))
        .collect();
    let unwind_fallbacks: serde_json::Map<String, serde_json::Value> = summary
        .unwind_fallbacks
        .nonzero_counts()
        .map(|(kind, count)| {
            (
                unwind_fallback_key(kind).to_owned(),
                serde_json::json!(count),
            )
        })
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
                "frame_pointer_fallbacks": summary.unwind_fallbacks.total(),
            },
            "sample_errors": sample_errors,
            "unwind_fallbacks": unwind_fallbacks,
        }
    })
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
    print_perf_counter("Native unwind issues:", summary.error_stats.total());
    print_perf_counter(
        "Successful frame-pointer fallback steps:",
        summary.unwind_fallbacks.total(),
    );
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
        "Native Unwind Issue Statistics".cyan().bold()
    ));
    let error_stats =
        format_perf_error_stats(&summary.error_stats, summary.sample_events, summary.samples);
    for line in error_stats.lines() {
        write_status_line(format_args!("{line}"));
    }
    let fallback_total = summary.unwind_fallbacks.total();
    if fallback_total != 0 {
        write_status_line(format_args!(
            "\n{}",
            "Successful Frame-pointer Fallback Reasons:".cyan().bold()
        ));
        for (kind, count) in summary.unwind_fallbacks.nonzero_counts() {
            print_stat(
                unwind_fallback_description(kind),
                format!(
                    "{count} ({:.1}% of fallbacks)",
                    percentage(count, fallback_total)
                ),
                Color::Yellow,
            );
        }
    }
}

/// Render native unwind issue counts against their two distinct domains.
///
/// The overview success rate uses all recorded perf events. Per-kind sample
/// percentages use decoded samples because unwind issues are observed only
/// after decoding. Issue counts are occurrences, so their sum is not a count
/// of failed samples and need not match the recording-failure count.
fn format_perf_error_stats(
    stats: &chronon_perf::SampleErrorStats,
    perf_events: u64,
    decoded_samples: u64,
) -> String {
    const MIN_DESCRIPTION_WIDTH: usize = 24;
    const BAR_WIDTH: usize = 20;

    let total_errors = stats.total();
    let entries: Vec<_> = stats.nonzero_counts().collect();
    let description_width = entries
        .iter()
        .map(|(kind, _)| native_unwind_error_description(*kind).len() + 1)
        .max()
        .unwrap_or(MIN_DESCRIPTION_WIDTH)
        .max(MIN_DESCRIPTION_WIDTH);
    let mut output = String::new();
    writeln!(output, "\nOverview:").expect("writing to a String cannot fail");
    writeln!(
        output,
        "  Perf events:          {}",
        format_count(perf_events)
    )
    .expect("writing to a String cannot fail");
    writeln!(
        output,
        "  Decoded samples:      {} ({:.2}%)",
        format_count(decoded_samples),
        percentage(decoded_samples, perf_events)
    )
    .expect("writing to a String cannot fail");
    writeln!(
        output,
        "  Native unwind issues: {}",
        format_count(total_errors)
    )
    .expect("writing to a String cannot fail");

    if total_errors == 0 {
        writeln!(output, "\n  No native unwind issues recorded")
            .expect("writing to a String cannot fail");
        return output;
    }

    writeln!(output, "\nIssue reasons:").expect("writing to a String cannot fail");
    for (kind, count) in entries {
        let error_percentage = percentage(count, total_errors);
        let sample_percentage = percentage(count, decoded_samples);
        let filled = ((error_percentage / 100.0) * BAR_WIDTH as f64).round() as usize;
        let bar = format!(
            "{}{}",
            "█".repeat(filled),
            "░".repeat(BAR_WIDTH.saturating_sub(filled))
        );
        writeln!(
            output,
            "  {:3} {:<description_width$} {:>8} ({:>5.1}% of issues, {:>5.2}% of samples)  {}",
            "●",
            format!("{}:", native_unwind_error_description(kind)),
            format_count(count),
            error_percentage,
            sample_percentage,
            bar
        )
        .expect("writing to a String cannot fail");
    }
    if stats.count(chronon_perf::SampleErrorKind::NativeFramehopMovedBackwards) != 0 {
        // Framehop exposes the terminal direction error but not the successful
        // fallback step that preceded it, so these two reports cannot be paired.
        writeln!(
            output,
            "\n  Framehop does not pair terminal frame-pointer errors with fallback reasons."
        )
        .expect("writing to a String cannot fail");
    }
    output
}

fn print_perf_counter(label: &str, value: u64) {
    let color = if value == 0 {
        Color::Green
    } else {
        Color::Yellow
    };
    print_stat(label, value.to_string(), color);
}

pub(super) fn percentage(part: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        part as f64 / total as f64 * 100.0
    }
}

//! Shared CLI rendering for unwinder statistics.

use colored::{Color, Colorize};

use chronon::stats::ErrorStatsFormatter;

use super::output::{write_status, write_status_line};
use super::unwinder::{InitUnwinder, InitializedAnyUnwinder};

use serde_json::json;

macro_rules! statusln {
    () => {
        write_status_line(format_args!(""))
    };
    ($($arg:tt)*) => {
        write_status_line(format_args!($($arg)*))
    };
}

macro_rules! statusprint {
    ($($arg:tt)*) => {
        write_status(format_args!($($arg)*))
    };
}

const STATS_HEADER_WIDTH: usize = 60;
const SUCCESS_RATE_HIGH_THRESHOLD: f64 = 95.0;
const SUCCESS_RATE_MEDIUM_THRESHOLD: f64 = 80.0;
const BREAKDOWN_BAR_WIDTH: usize = 20;

pub(crate) fn success_rate_color(rate: f64) -> Color {
    if rate >= SUCCESS_RATE_HIGH_THRESHOLD {
        Color::Green
    } else if rate >= SUCCESS_RATE_MEDIUM_THRESHOLD {
        Color::Yellow
    } else {
        Color::Red
    }
}

enum SamplingStatsKind {
    Benchmark,
    ProfilingRun { collected_samples: u64 },
}

#[derive(Clone, Copy)]
pub(crate) struct SamplingCounts {
    pub total_attempts: u64,
    pub successful_count: u64,
    pub failed_count: u64,
}

/// Phase timings converted to `f64` seconds for display.
///
/// Built from [`chronon::PhaseTimingStats::phases()`], which uses an exhaustive
/// destructure to guarantee a compile error when a new phase is added.
#[derive(Clone, Default)]
pub(crate) struct PhaseTimingSummary {
    phases: Vec<(&'static str, f64)>,
}

impl From<&chronon::PhaseTimingStats> for PhaseTimingSummary {
    fn from(stats: &chronon::PhaseTimingStats) -> Self {
        Self {
            phases: stats
                .phases()
                .into_iter()
                .map(|(label, dur)| (label, dur.as_secs_f64()))
                .collect(),
        }
    }
}

fn pct_of_work(secs: f64, total_work_secs: f64) -> f64 {
    if total_work_secs > 0.0 {
        secs / total_work_secs * 100.0
    } else {
        0.0
    }
}

impl PhaseTimingSummary {
    fn tracked_secs(&self) -> f64 {
        self.phases.iter().map(|(_, secs)| secs).sum()
    }

    fn other_secs(&self, total_work_secs: f64) -> f64 {
        (total_work_secs - self.tracked_secs()).max(0.0)
    }

    fn phase_rows(&self, total_work_secs: f64) -> Vec<(&'static str, f64, f64)> {
        let mut rows: Vec<_> = self
            .phases
            .iter()
            .filter(|(_, secs)| *secs > 0.0)
            .map(|(label, secs)| (*label, *secs, pct_of_work(*secs, total_work_secs)))
            .collect();

        let other_secs = self.other_secs(total_work_secs);
        if other_secs > 0.0 {
            rows.push((
                "Other",
                other_secs,
                pct_of_work(other_secs, total_work_secs),
            ));
        }
        rows
    }
}

/// Profiler impact metrics grouped for named-field construction.
#[derive(Clone, Default)]
pub(crate) struct ImpactMetrics {
    pub target_stop_time_secs: f64,
    pub phase_timing: PhaseTimingSummary,
    pub show: bool,
}

impl ImpactMetrics {
    /// Build impact metrics from unwinder stats, showing the impact section
    /// only when `show_stats` is requested and profiler work was recorded
    /// (non-zero stop time or phase timing).
    pub(crate) fn from_stats(
        stats: Result<&chronon::UnwinderStats, chronon::Error>,
        show_stats: bool,
    ) -> Self {
        let (target_stop_time_secs, phase_timing) = stats
            .map(|s| {
                (
                    s.target_stop_time.as_secs_f64(),
                    PhaseTimingSummary::from(&s.phase_timing),
                )
            })
            .unwrap_or((0.0, PhaseTimingSummary::default()));
        let show = show_stats && (target_stop_time_secs > 0.0 || phase_timing.tracked_secs() > 0.0);
        Self {
            target_stop_time_secs,
            phase_timing,
            show,
        }
    }
}

pub(crate) struct SamplingStatsSummary {
    title: &'static str,
    wall_time_secs: f64,
    counts: SamplingCounts,
    total_work_time_secs: f64,
    impact: ImpactMetrics,
    kind: SamplingStatsKind,
}

impl SamplingStatsSummary {
    pub(crate) fn benchmark(
        title: &'static str,
        wall_time_secs: f64,
        counts: SamplingCounts,
        total_work_time_secs: f64,
        impact: ImpactMetrics,
    ) -> Self {
        Self {
            title,
            wall_time_secs,
            counts,
            total_work_time_secs,
            impact,
            kind: SamplingStatsKind::Benchmark,
        }
    }

    pub(crate) fn profiling_run(
        title: &'static str,
        wall_time_secs: f64,
        counts: SamplingCounts,
        collected_samples: u64,
        total_work_time_secs: f64,
        impact: ImpactMetrics,
    ) -> Self {
        Self {
            title,
            wall_time_secs,
            counts,
            total_work_time_secs,
            impact,
            kind: SamplingStatsKind::ProfilingRun { collected_samples },
        }
    }

    fn success_label(&self) -> &'static str {
        match self.kind {
            SamplingStatsKind::Benchmark => "Successful samples:",
            SamplingStatsKind::ProfilingRun { .. } => "Successful attempts:",
        }
    }

    fn failure_label(&self) -> &'static str {
        match self.kind {
            SamplingStatsKind::Benchmark => "Failed samples:",
            SamplingStatsKind::ProfilingRun { .. } => "Failed attempts:",
        }
    }

    fn extra_basic_stat(&self) -> Option<(&'static str, u64)> {
        match self.kind {
            SamplingStatsKind::Benchmark => None,
            SamplingStatsKind::ProfilingRun { collected_samples } => {
                Some(("Collected records:", collected_samples))
            }
        }
    }

    fn sample_count_for_rate(&self) -> u64 {
        match self.kind {
            SamplingStatsKind::Benchmark => self.counts.successful_count,
            SamplingStatsKind::ProfilingRun { collected_samples } => collected_samples,
        }
    }

    fn success_rate(&self) -> f64 {
        if self.counts.total_attempts > 0 {
            self.counts.successful_count as f64 / self.counts.total_attempts as f64 * 100.0
        } else {
            0.0
        }
    }

    fn average_call_time_us(&self) -> f64 {
        if self.counts.total_attempts > 0 {
            self.total_work_time_secs / self.counts.total_attempts as f64 * 1e6
        } else {
            0.0
        }
    }

    fn work_rate_hz(&self) -> f64 {
        if self.total_work_time_secs > 0.0 {
            self.counts.total_attempts as f64 / self.total_work_time_secs
        } else {
            0.0
        }
    }

    fn sample_rate_hz(&self) -> f64 {
        if self.wall_time_secs > 0.0 {
            self.sample_count_for_rate() as f64 / self.wall_time_secs
        } else {
            0.0
        }
    }

    fn sample_rate_display_parts(&self) -> (&'static str, &'static str) {
        match self.kind {
            SamplingStatsKind::Benchmark => ("Sample rate:", "samples/sec"),
            SamplingStatsKind::ProfilingRun { .. } => ("Sample record rate:", "records/sec"),
        }
    }

    fn work_efficiency(&self) -> f64 {
        if self.wall_time_secs > 0.0 {
            self.total_work_time_secs / self.wall_time_secs * 100.0
        } else {
            0.0
        }
    }

    /// Percentage of wall time the target spent stopped. Accumulates per-thread
    /// stop durations, so on a multithreaded target it can exceed 100%.
    fn target_stopped_pct(&self) -> f64 {
        if self.wall_time_secs > 0.0 {
            self.impact.target_stop_time_secs / self.wall_time_secs * 100.0
        } else {
            0.0
        }
    }

    fn estimated_slowdown_multiplier(&self) -> Option<f64> {
        let uninterrupted_runtime_secs = self.wall_time_secs - self.impact.target_stop_time_secs;
        // Need a floor of uninterrupted time, else a near-zero or negative
        // denominator yields a meaningless multiplier.
        if uninterrupted_runtime_secs > 0.001 {
            Some(self.wall_time_secs / uninterrupted_runtime_secs)
        } else {
            None
        }
    }

    fn estimated_slowdown_pct(&self) -> Option<f64> {
        self.estimated_slowdown_multiplier()
            .map(|multiplier| (multiplier - 1.0) * 100.0)
    }

    fn estimated_slowdown_display(&self) -> String {
        match (
            self.estimated_slowdown_pct(),
            self.estimated_slowdown_multiplier(),
        ) {
            (Some(pct), Some(multiplier)) => format!("{pct:.1}% slower ({multiplier:.2}x)"),
            _ => "N/A (cumulative thread stop time equals wall time)".to_string(),
        }
    }
}

fn print_section_header(title: &str, color: Color) {
    let separator = "=".repeat(STATS_HEADER_WIDTH + 1);
    statusln!("\n{}", separator.color(color).bold());
    statusln!("{}", title.color(color).bold());
    statusln!("{}", separator.color(color).bold());
}

fn print_stat(label: &str, value: &str, color: Color) {
    statusln!("  {} {}", label.cyan(), value.color(color));
}

fn percentage_bar_color(pct: f64) -> Color {
    if pct > 50.0 {
        Color::Red
    } else if pct > 10.0 {
        Color::Yellow
    } else {
        Color::Green
    }
}

fn percentage_bar(pct: f64) -> String {
    let filled = ((pct.clamp(0.0, 100.0) / 100.0) * BREAKDOWN_BAR_WIDTH as f64).round() as usize;
    format!(
        "{}{}",
        "\u{2588}".repeat(filled),
        "\u{2591}".repeat(BREAKDOWN_BAR_WIDTH.saturating_sub(filled))
    )
}

fn print_phase_breakdown_stat(
    label: &str,
    secs: f64,
    pct: f64,
    label_width: usize,
    detail_width: usize,
) {
    let pct_color = percentage_bar_color(pct);
    let bar = percentage_bar(pct);
    let label_text = format!("{label}:");
    let detail_text = format!("{secs:.3} seconds ({pct:.1}% of work)");

    statusprint!(
        "  {} {} {}",
        "\u{25cf}".cyan(),
        format!("{label_text:<label_width$}").cyan(),
        format!("{detail_text:<detail_width$}").yellow(),
    );

    for c in bar.chars() {
        if c == '\u{2588}' {
            statusprint!("{}", format!("{c}").color(pct_color));
        } else {
            statusprint!("{}", format!("{c}").bright_black());
        }
    }
    statusln!();
}

pub(crate) fn sampling_stats_summary_json(stats: &SamplingStatsSummary) -> serde_json::Value {
    let mut value = json!({
        "title": stats.title,
        "basic_statistics": {
            "wall_time": stats.wall_time_secs,
            "total_attempts": stats.counts.total_attempts,
            "successful_count": stats.counts.successful_count,
            "failed_count": stats.counts.failed_count,
        },
        "performance_metrics": {
            "total_work_time_secs": stats.total_work_time_secs,
            "success_rate": stats.success_rate(),
            "average_call_time_us": stats.average_call_time_us(),
            "work_rate_hz": stats.work_rate_hz(),
            "sample_rate_hz": stats.sample_rate_hz(),
            "work_efficiency": stats.work_efficiency(),
        },
    });

    if let Some((_, collected_records)) = stats.extra_basic_stat() {
        value["basic_statistics"]["collected_records"] = json!(collected_records);
    }

    if stats.impact.show {
        let phase_breakdown: Vec<_> = stats
            .impact
            .phase_timing
            .phase_rows(stats.total_work_time_secs)
            .into_iter()
            .map(|(label, secs, pct)| json!({ "label": label, "secs": secs, "pct": pct }))
            .collect();

        value["impact"] = json!({
            "target_stop_time_secs": stats.impact.target_stop_time_secs,
            "phase_breakdown": phase_breakdown,
        });
    }
    value
}

pub(crate) fn print_sampling_stats_summary(stats: &SamplingStatsSummary) {
    print_section_header(stats.title, Color::Green);

    statusln!("\n{}", "Basic Statistics:".cyan().bold());
    print_stat(
        "Wall time:",
        &format!("{:.3} seconds", stats.wall_time_secs),
        Color::Yellow,
    );
    print_stat(
        "Total attempts:",
        &format!("{}", stats.counts.total_attempts),
        Color::Magenta,
    );
    print_stat(
        stats.success_label(),
        &format!("{}", stats.counts.successful_count),
        Color::Green,
    );
    print_stat(
        stats.failure_label(),
        &format!("{}", stats.counts.failed_count),
        Color::Red,
    );
    if let Some((label, value)) = stats.extra_basic_stat() {
        print_stat(label, &format!("{value}"), Color::Magenta);
    }

    let success_rate = stats.success_rate();
    statusln!(
        "  {} {}",
        "Success rate:".cyan(),
        format!("{success_rate:.2}%")
            .color(success_rate_color(success_rate))
            .bold()
    );

    let average_call_time_us = stats.average_call_time_us();
    let work_rate_hz = stats.work_rate_hz();
    let sample_rate_hz = stats.sample_rate_hz();
    let (sample_rate_label, sample_rate_unit) = stats.sample_rate_display_parts();
    let work_efficiency = stats.work_efficiency();
    let efficiency_color = if work_efficiency >= 80.0 {
        Color::Green
    } else if work_efficiency >= 50.0 {
        Color::Yellow
    } else {
        Color::Red
    };

    statusln!("\n{}", "Performance Metrics:".cyan().bold());
    print_stat(
        "Average call time:",
        &format!("{average_call_time_us:.2} \u{b5}s"),
        Color::Yellow,
    );
    print_stat(
        "Work rate:",
        &format!("{work_rate_hz:.1} calls/sec"),
        Color::Magenta,
    );
    print_stat(
        sample_rate_label,
        &format!("{sample_rate_hz:.1} {sample_rate_unit}"),
        Color::Magenta,
    );
    print_stat(
        "Total work time:",
        &format!("{:.3} seconds", stats.total_work_time_secs),
        Color::Yellow,
    );
    print_stat(
        "Work efficiency:",
        &format!("{work_efficiency:.1}%"),
        efficiency_color,
    );

    if stats.impact.show {
        print_stat(
            "Target stopped % of runtime:",
            &format!("{:.1}%", stats.target_stopped_pct()),
            Color::Yellow,
        );
        print_stat(
            "Estimated stop-induced slowdown:",
            &stats.estimated_slowdown_display(),
            Color::Yellow,
        );

        statusln!("\n{}", "Profiler Work Breakdown:".cyan().bold());
        let phase_rows = stats
            .impact
            .phase_timing
            .phase_rows(stats.total_work_time_secs);
        let label_width = phase_rows
            .iter()
            .map(|(label, _, _)| label.len() + 1)
            .max()
            .unwrap_or_default();
        let detail_width = phase_rows
            .iter()
            .map(|(_, secs, pct)| format!("{secs:.3} seconds ({pct:.1}% of work)").len())
            .max()
            .unwrap_or_default();
        for (label, secs, pct) in phase_rows {
            print_phase_breakdown_stat(label, secs, pct, label_width, detail_width);
        }
    }
}

pub(crate) fn unwinder_stats_summary_json(
    unwinder: &InitializedAnyUnwinder,
    stats: &chronon::UnwinderStats,
) -> serde_json::Value {
    let mut value = json!({
        "total_samples": stats.total_samples,
        "memory_reads": stats.memory_reads,
        "memory_bytes_read": stats.memory_bytes_read,
    });

    if let Some(frame_cache) = unwinder.frame_cache() {
        let fc_stats = frame_cache.stats();
        value["frame_cache"] = json!({
            "hits": fc_stats.hits,
            "partial_hits": fc_stats.partial_hits,
            "misses": fc_stats.misses,
            "frames_from_cache": fc_stats.frames_from_cache,
            "stale_invalidations": fc_stats.stale_invalidations,
        });
    }

    if let Some(co_stats) = unwinder.code_object_cache_stats() {
        value["code_object_cache"] = json!({
            "hits": co_stats.hits,
            "misses": co_stats.misses,
            "invalidations": co_stats.invalidations,
        });
    }

    if let Some(tlbc_stats) = unwinder.tlbc_cache_stats() {
        value["tlbc_cache"] = json!({
            "hits": tlbc_stats.hits,
            "misses": tlbc_stats.misses,
            "invalidations": tlbc_stats.invalidations,
            "stale_removals": tlbc_stats.stale_removals,
            "lookup_failures": stats.tlbc_lookup_failures,
        });
    }

    if let Some(native) = unwinder.native_unwinder_stats() {
        value["native_unwinding"] = json!({
            "samples_captured": native.samples_captured(),
            "frames_unwound": native.frames_unwound(),
            "symbols_resolved": native.symbols_resolved(),
            "symbol_failures": native.symbol_failures(),
            "symbol_success_rate": native.symbol_success_rate(),
            "module_refreshes": native.module_refreshes(),
        });
    }
    value
}

pub(crate) fn print_unwinder_stats_summary(unwinder: &InitializedAnyUnwinder) {
    let Ok(stats) = unwinder.get_stats() else {
        return;
    };

    print_section_header("Unwinder Statistics", Color::Cyan);

    statusln!("\n{}", "Frame Cache:".bold());
    print_stat(
        "Total samples:",
        &format!("{}", stats.total_samples),
        Color::Magenta,
    );

    if let Some(frame_cache) = unwinder.frame_cache() {
        let fc_stats = frame_cache.stats();
        let total_cache_attempts = fc_stats.hits + fc_stats.partial_hits + fc_stats.misses;

        print_stat("Cache hits:", &format!("{}", fc_stats.hits), Color::Green);
        print_stat(
            "Partial hits:",
            &format!("{}", fc_stats.partial_hits),
            Color::Yellow,
        );
        print_stat("Cache misses:", &format!("{}", fc_stats.misses), Color::Red);
        print_stat(
            "Hit rate:",
            &format!("{:.1}%", percent(fc_stats.hits, total_cache_attempts)),
            Color::Green,
        );
        print_stat(
            "Frames served from cache:",
            &format!("{}", fc_stats.frames_from_cache),
            Color::Magenta,
        );
        print_stat(
            "Stale invalidations:",
            &format!("{}", fc_stats.stale_invalidations),
            Color::Yellow,
        );
    } else {
        statusln!("  {} disabled", "Cache:".cyan());
    }

    if let Some(co_stats) = unwinder.code_object_cache_stats() {
        let attempts = co_stats.hits + co_stats.misses;
        statusln!("\n{}", "Code Object Cache:".bold());
        print_stat("Cache hits:", &format!("{}", co_stats.hits), Color::Green);
        print_stat("Cache misses:", &format!("{}", co_stats.misses), Color::Red);
        print_stat(
            "Hit rate:",
            &format!("{:.1}%", percent(co_stats.hits, attempts)),
            Color::Green,
        );
        print_stat(
            "Invalidations:",
            &format!("{}", co_stats.invalidations),
            Color::Yellow,
        );
    }

    if let Some(tlbc_stats) = unwinder.tlbc_cache_stats() {
        let attempts = tlbc_stats.hits + tlbc_stats.misses;
        statusln!("\n{}", "TLBC Cache (free-threaded):".bold());
        print_stat("Cache hits:", &format!("{}", tlbc_stats.hits), Color::Green);
        print_stat(
            "Cache misses:",
            &format!("{}", tlbc_stats.misses),
            Color::Red,
        );
        print_stat(
            "Hit rate:",
            &format!("{:.1}%", percent(tlbc_stats.hits, attempts)),
            Color::Green,
        );
        print_stat(
            "Invalidations:",
            &format!("{}", tlbc_stats.invalidations),
            Color::Yellow,
        );
        print_stat(
            "Stale removals:",
            &format!("{}", tlbc_stats.stale_removals),
            Color::Yellow,
        );
        print_stat(
            "Lookup failures:",
            &format!("{}", stats.tlbc_lookup_failures),
            Color::Red,
        );
    }

    if let Some(native) = unwinder.native_unwinder_stats() {
        statusln!("\n{}", "Native Unwinding:".bold());
        print_stat(
            "Samples captured:",
            &format!("{}", native.samples_captured()),
            Color::Magenta,
        );
        print_stat(
            "Frames unwound:",
            &format!("{}", native.frames_unwound()),
            Color::Green,
        );
        print_stat(
            "Symbols resolved:",
            &format!("{}", native.symbols_resolved()),
            Color::Green,
        );
        print_stat(
            "Symbol failures:",
            &format!("{}", native.symbol_failures()),
            Color::Red,
        );
        print_stat(
            "Symbol success rate:",
            &format!("{:.1}%", native.symbol_success_rate() * 100.0),
            Color::Green,
        );
        print_stat(
            "Module refreshes:",
            &format!("{}", native.module_refreshes()),
            Color::Yellow,
        );
    }

    statusln!("\n{}", "Memory:".bold());
    let bytes_mb = stats.memory_bytes_read as f64 / (1024.0 * 1024.0);
    statusln!(
        "  {} {} ({})",
        "Read operations:".cyan(),
        format!("{}", stats.memory_reads).magenta(),
        format!("{bytes_mb:.1} MB").yellow()
    );
}

/// Percentage of `hits` out of `total`, returning 0.0 when `total` is zero.
fn percent(hits: u64, total: u64) -> f64 {
    if total > 0 {
        (hits as f64 / total as f64) * 100.0
    } else {
        0.0
    }
}

pub(crate) fn failed_sample_stats_json(
    stats: &chronon::UnwinderStats,
    sample_count: u64,
) -> serde_json::Value {
    let total_errors = stats.error_stats.total();
    let errors: Vec<_> = stats
        .error_stats
        .iter_nonzero()
        .map(|(kind, count)| {
            json!({
                "kind": kind.description(),
                "category": kind.category(),
                "count": count,
            })
        })
        .collect();

    json!({
        "overview": {
            "total_samples": sample_count,
            "successful_samples": sample_count.saturating_sub(total_errors),
            "total_errors": total_errors,
        },
        "errors": errors,
    })
}

pub(crate) fn print_failed_sample_stats(stats: &chronon::UnwinderStats, sample_count: u64) {
    print_section_header("Failed Sample Statistics", Color::Cyan);

    // Use sample_count (per-thread) as the denominator, not stats.total_samples
    // (per-iteration). The error_stats entries are recorded per-thread, so the
    // denominator must also be per-thread for consistent percentages.
    let successful = sample_count.saturating_sub(stats.error_stats.total());
    let formatter = ErrorStatsFormatter::new(&stats.error_stats, sample_count, successful);
    let mut output = String::new();
    if formatter.write_to(&mut output).is_ok() {
        for line in output.lines() {
            print_stats_line(line);
        }
    }
}

fn print_stats_line(line: &str) {
    let line = line
        .replace("Failed:", "Failed samples:")
        .replace("No sample errors", "No failed samples");
    if line.starts_with("Overview:") || (line.ends_with(':') && !line.contains('\u{25cf}')) {
        statusln!("{}", line.bold());
    } else if line.contains('\u{25cf}') {
        print_error_entry(&line);
    } else if line.contains("Total samples:")
        || line.contains("Successful:")
        || line.contains("Failed samples:")
    {
        print_overview_line(&line);
    } else if line.contains("No failed samples") {
        statusln!("  {}", line.trim().green());
    } else {
        statusln!("{line}");
    }
}

fn print_overview_line(line: &str) {
    if let Some((label, rest)) = line.split_once(':') {
        let label = label.trim();
        let value = rest.trim();

        let color = if label.contains("Failed") {
            if value.starts_with('0') {
                Color::Green
            } else {
                Color::Yellow
            }
        } else if label.contains("Successful") {
            Color::Green
        } else {
            Color::Magenta
        };

        statusln!("  {} {}", format!("{label}:").cyan(), value.color(color));
    } else {
        statusln!("{line}");
    }
}

fn parse_percentage_color(text: &str) -> Color {
    let Some(pct_start) = text.find('(') else {
        return Color::Yellow;
    };
    let Some(pct_end) = text.find('%') else {
        return Color::Yellow;
    };
    text[pct_start + 1..pct_end]
        .trim()
        .parse::<f64>()
        .map(percentage_bar_color)
        .unwrap_or(Color::Yellow)
}

fn print_error_entry(line: &str) {
    if let Some(bullet_pos) = line.find('\u{25cf}') {
        let after_bullet = &line[bullet_pos + '\u{25cf}'.len_utf8()..];
        let pct_color = parse_percentage_color(after_bullet);

        let bar_start = after_bullet
            .find(['\u{2588}', '\u{2591}'])
            .unwrap_or(after_bullet.len());
        let (text_part, bar_part) = after_bullet.split_at(bar_start);

        statusprint!("  {} {}", "\u{25cf}".cyan(), text_part.trim().cyan());

        for c in bar_part.chars() {
            if c == '\u{2588}' {
                statusprint!("{}", format!("{c}").color(pct_color));
            } else {
                statusprint!("{}", format!("{c}").bright_black());
            }
        }
        statusln!();
    } else {
        statusln!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::{
        failed_sample_stats_json, percentage_bar, sampling_stats_summary_json, ImpactMetrics,
        PhaseTimingSummary, SamplingCounts, SamplingStatsSummary, BREAKDOWN_BAR_WIDTH,
    };
    use chronon::{SampleErrorKind, UnwinderStats};

    fn impact(stop: f64) -> ImpactMetrics {
        ImpactMetrics {
            target_stop_time_secs: stop,
            phase_timing: PhaseTimingSummary::default(),
            show: true,
        }
    }

    fn sample_phase_timing() -> PhaseTimingSummary {
        PhaseTimingSummary {
            phases: vec![
                ("Suspend control", 0.5),
                ("Native capture", 0.25),
                ("Python unwind", 1.0),
                ("Native unwind", 0.75),
                ("Symbolization", 0.4),
                ("Merge", 0.1),
            ],
        }
    }

    fn counts(total_attempts: u64, successful_count: u64, failed_count: u64) -> SamplingCounts {
        SamplingCounts {
            total_attempts,
            successful_count,
            failed_count,
        }
    }

    #[test]
    fn failed_sample_stats_json_reports_overview_and_errors() {
        let stats = UnwinderStats::default();
        for _ in 0..80 {
            stats
                .error_stats
                .record(SampleErrorKind::FrameChainIncomplete);
        }
        for _ in 0..20 {
            stats
                .error_stats
                .record(SampleErrorKind::StackChunkReadFailure);
        }

        let value = failed_sample_stats_json(&stats, 1000);

        assert_eq!(value["overview"]["total_samples"], 1000);
        assert_eq!(value["overview"]["total_errors"], 100);
        assert_eq!(value["overview"]["successful_samples"], 900);

        let errors = value["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 2);
        // Ordering follows SampleErrorKind::ALL: stack chunk before frame chain.
        assert_eq!(errors[0]["category"], "Stack Chunks");
        assert_eq!(errors[0]["count"], 20);
        assert_eq!(errors[1]["kind"], "Incomplete walk");
        assert_eq!(errors[1]["count"], 80);
    }

    #[test]
    fn sampling_summary_json_emits_raw_stop_time_and_derived_metrics() {
        // Stop time (8s) exceeds wall time (4s); the JSON reports the raw value.
        let summary =
            SamplingStatsSummary::benchmark("Benchmark", 4.0, counts(10, 8, 2), 1.0, impact(8.0));
        let value = sampling_stats_summary_json(&summary);

        assert_eq!(value["impact"]["target_stop_time_secs"], 8.0);
        assert_eq!(value["basic_statistics"]["wall_time"], 4.0);
        assert_eq!(value["performance_metrics"]["success_rate"], 80.0);
        assert!(value["performance_metrics"]["average_call_time_us"].is_number());
    }

    #[test]
    fn profiling_run_uses_attempt_success_rate() {
        let summary = SamplingStatsSummary::profiling_run(
            "Profiling Statistics",
            10.0,
            counts(10, 7, 3),
            20,
            5.0,
            impact(0.5),
        );

        assert_eq!(summary.success_label(), "Successful attempts:");
        assert_eq!(summary.failure_label(), "Failed attempts:");
        assert_eq!(summary.sample_count_for_rate(), 20);
        assert_eq!(summary.extra_basic_stat(), Some(("Collected records:", 20)));
        assert_eq!(summary.success_rate(), 70.0);
    }

    #[test]
    fn benchmark_uses_collected_samples_for_rate() {
        let summary =
            SamplingStatsSummary::benchmark("Benchmark", 10.0, counts(10, 8, 2), 5.0, impact(1.0));

        assert_eq!(summary.success_label(), "Successful samples:");
        assert_eq!(summary.failure_label(), "Failed samples:");
        assert_eq!(summary.sample_count_for_rate(), 8);
        assert_eq!(summary.extra_basic_stat(), None);
        assert_eq!(summary.success_rate(), 80.0);
    }

    #[test]
    fn profiling_run_sample_rate_uses_collected_thread_samples() {
        let summary = SamplingStatsSummary::profiling_run(
            "Profiling Statistics",
            2.0,
            counts(200, 180, 20),
            3600,
            0.5,
            impact(0.1),
        );

        assert_eq!(summary.sample_rate_hz(), 1800.0);
        assert_eq!(
            summary.sample_rate_display_parts(),
            ("Sample record rate:", "records/sec")
        );
    }

    #[test]
    fn profiling_run_still_reports_collected_records_separately() {
        let summary = SamplingStatsSummary::profiling_run(
            "Profiling Statistics",
            2.0,
            counts(200, 180, 20),
            3600,
            0.5,
            impact(0.1),
        );

        assert_eq!(
            summary.extra_basic_stat(),
            Some(("Collected records:", 3600))
        );
    }

    #[test]
    fn target_stopped_pct_is_based_on_wall_time() {
        let summary =
            SamplingStatsSummary::benchmark("Benchmark", 4.0, counts(10, 8, 2), 1.0, impact(0.5));

        assert_eq!(summary.target_stopped_pct(), 12.5);
    }

    #[test]
    fn target_stopped_pct_is_zero_when_wall_time_is_zero() {
        let summary =
            SamplingStatsSummary::benchmark("Benchmark", 0.0, counts(10, 8, 2), 1.0, impact(0.5));

        assert_eq!(summary.target_stopped_pct(), 0.0);
    }

    #[test]
    fn estimated_slowdown_uses_unstopped_runtime_baseline() {
        let summary =
            SamplingStatsSummary::benchmark("Benchmark", 4.0, counts(10, 8, 2), 1.0, impact(1.0));

        assert_eq!(summary.estimated_slowdown_multiplier(), Some(4.0 / 3.0));
        assert_eq!(
            summary.estimated_slowdown_pct().map(|pct| pct.round()),
            Some(33.0)
        );
    }

    #[test]
    fn estimated_slowdown_display_includes_pct_and_multiplier() {
        let summary =
            SamplingStatsSummary::benchmark("Benchmark", 10.0, counts(10, 8, 2), 1.0, impact(1.0));

        assert_eq!(summary.estimated_slowdown_display(), "11.1% slower (1.11x)");
    }

    #[test]
    fn estimated_slowdown_display_when_stop_exceeds_wall_time() {
        let summary =
            SamplingStatsSummary::benchmark("Benchmark", 5.0, counts(10, 8, 2), 1.0, impact(5.0));
        assert_eq!(
            summary.estimated_slowdown_display(),
            "N/A (cumulative thread stop time equals wall time)"
        );

        let summary =
            SamplingStatsSummary::benchmark("Benchmark", 5.0, counts(10, 8, 2), 1.0, impact(8.0));
        assert_eq!(
            summary.estimated_slowdown_display(),
            "N/A (cumulative thread stop time equals wall time)"
        );
        // Cumulative stop time (8s) over wall time (5s) reads above 100%.
        assert_eq!(summary.target_stopped_pct(), 160.0);
    }

    #[test]
    fn percentage_bar_boundary_inputs() {
        let bar_0 = percentage_bar(0.0);
        assert_eq!(bar_0.chars().filter(|c| *c == '\u{2588}').count(), 0);
        assert_eq!(
            bar_0.chars().filter(|c| *c == '\u{2591}').count(),
            BREAKDOWN_BAR_WIDTH
        );

        let bar_100 = percentage_bar(100.0);
        assert_eq!(
            bar_100.chars().filter(|c| *c == '\u{2588}').count(),
            BREAKDOWN_BAR_WIDTH
        );
        assert_eq!(bar_100.chars().filter(|c| *c == '\u{2591}').count(), 0);

        assert_eq!(percentage_bar(-10.0), percentage_bar(0.0));
        assert_eq!(percentage_bar(200.0), percentage_bar(100.0));

        let bar_50 = percentage_bar(50.0);
        assert_eq!(
            bar_50.chars().filter(|c| *c == '\u{2588}').count(),
            BREAKDOWN_BAR_WIDTH / 2
        );
    }

    #[test]
    fn phase_rows_with_zero_total_work_yields_no_nan() {
        let timing = sample_phase_timing();
        let rows = timing.phase_rows(0.0);
        for (_, _, pct) in &rows {
            assert!(pct.is_finite(), "expected finite percentage, got {pct}");
            assert_eq!(*pct, 0.0);
        }
    }

    #[test]
    fn phase_rows_default_is_empty() {
        let rows = PhaseTimingSummary::default().phase_rows(0.0);
        assert!(rows.is_empty());
    }

    #[test]
    fn phase_breakdown_percentages_use_total_work_time() {
        let rows = sample_phase_timing().phase_rows(5.0);
        let python_unwind = rows
            .iter()
            .find(|(label, _, _)| *label == "Python unwind")
            .expect("python unwind row");
        let other = rows
            .iter()
            .find(|(label, _, _)| *label == "Other")
            .expect("other row");

        assert_eq!(python_unwind.1, 1.0);
        assert_eq!(python_unwind.2, 20.0);
        assert_eq!(other.1, 2.0);
        assert_eq!(other.2, 40.0);
    }
}

//! Shared CLI rendering for unwinder statistics.

use colored::{Color, Colorize};

use super::output::{write_status, write_status_line};
use crate::profiler::unwinder::InitializedAnyUnwinder;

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

pub(super) fn success_rate_color(rate: f64) -> Color {
    if rate >= SUCCESS_RATE_HIGH_THRESHOLD {
        Color::Green
    } else if rate >= SUCCESS_RATE_MEDIUM_THRESHOLD {
        Color::Yellow
    } else {
        Color::Red
    }
}

/// Attempt counters shown in a sampling summary.
pub(super) struct SamplingCounts {
    pub(super) total_attempts: u64,
    pub(super) successful_count: u64,
    pub(super) failed_count: u64,
    pub(super) dropped_iterations: u64,
}

/// Phase timings converted to `f64` seconds for display.
///
/// Built from [`chronon::PhaseTimingStats::phases()`], which uses an exhaustive
/// destructure to guarantee a compile error when a new phase is added.
#[derive(Default)]
struct PhaseTimingSummary {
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
pub(super) struct ImpactMetrics {
    target_stop_time_secs: f64,
    phase_timing: PhaseTimingSummary,
    show: bool,
}

impl ImpactMetrics {
    /// Build impact metrics from unwinder stats, showing the impact section
    /// only when `show_stats` is requested and profiler work was recorded
    /// (non-zero stop time or phase timing).
    pub(super) fn from_stats(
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

/// Data rendered in the final sampling summary.
pub(super) struct SamplingStatsSummary {
    title: &'static str,
    wall_time_secs: f64,
    counts: SamplingCounts,
    collected_samples: u64,
    total_work_time_secs: f64,
    impact: ImpactMetrics,
}

impl SamplingStatsSummary {
    pub(super) fn profiling_run(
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
            collected_samples,
            total_work_time_secs,
            impact,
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
            self.collected_samples as f64 / self.wall_time_secs
        } else {
            0.0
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

pub(crate) fn print_section_header(title: &str, color: Color) {
    let separator = "=".repeat(STATS_HEADER_WIDTH + 1);
    statusln!("\n{}", separator.color(color).bold());
    statusln!("{}", title.color(color).bold());
    statusln!("{}", separator.color(color).bold());
}

pub(crate) fn print_stat(label: &str, value: impl std::fmt::Display, color: Color) {
    statusln!("  {} {}", label.cyan(), value.to_string().color(color));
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

fn print_breakdown_stat(
    label_text: &str,
    detail_text: &str,
    pct: f64,
    label_width: usize,
    detail_width: usize,
    detail_color: Color,
) {
    let pct_color = percentage_bar_color(pct);
    let bar = percentage_bar(pct);

    statusprint!(
        "  {} {} {}",
        "\u{25cf}".cyan(),
        format!("{label_text:<label_width$}").cyan(),
        format!("{detail_text:<detail_width$}").color(detail_color),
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

fn print_phase_breakdown_stat(
    label: &str,
    secs: f64,
    pct: f64,
    label_width: usize,
    detail_width: usize,
) {
    print_breakdown_stat(
        &format!("{label}:"),
        &format!("{secs:.3} seconds ({pct:.1}% of work)"),
        pct,
        label_width,
        detail_width,
        Color::Yellow,
    );
}

pub(super) fn sampling_stats_summary_json(stats: &SamplingStatsSummary) -> serde_json::Value {
    let mut value = json!({
        "title": stats.title,
        "basic_statistics": {
            "wall_time": stats.wall_time_secs,
            "total_attempts": stats.counts.total_attempts,
            "successful_count": stats.counts.successful_count,
            "failed_count": stats.counts.failed_count,
            "dropped_iterations": stats.counts.dropped_iterations,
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

    value["basic_statistics"]["collected_records"] = json!(stats.collected_samples);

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

pub(super) fn print_sampling_stats_summary(stats: &SamplingStatsSummary) {
    print_section_header(stats.title, Color::Green);

    statusln!("\n{}", "Basic Statistics:".cyan().bold());
    print_stat(
        "Wall time:",
        format!("{:.3} seconds", stats.wall_time_secs),
        Color::Yellow,
    );
    print_stat(
        "Total attempts:",
        format!("{}", stats.counts.total_attempts),
        Color::Magenta,
    );
    print_stat(
        "Successful attempts:",
        format!("{}", stats.counts.successful_count),
        Color::Green,
    );
    print_stat(
        "Failed attempts:",
        format!("{}", stats.counts.failed_count),
        Color::Red,
    );
    if stats.counts.dropped_iterations > 0 {
        print_stat(
            "Dropped iterations:",
            format!("{}", stats.counts.dropped_iterations),
            Color::Yellow,
        );
    }
    print_stat(
        "Collected records:",
        stats.collected_samples,
        Color::Magenta,
    );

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
        format!("{average_call_time_us:.2} \u{b5}s"),
        Color::Yellow,
    );
    print_stat(
        "Work rate:",
        format!("{work_rate_hz:.1} calls/sec"),
        Color::Magenta,
    );
    print_stat(
        "Sample record rate:",
        format!("{sample_rate_hz:.1} records/sec"),
        Color::Magenta,
    );
    print_stat(
        "Total work time:",
        format!("{:.3} seconds", stats.total_work_time_secs),
        Color::Yellow,
    );
    print_stat(
        "Work efficiency:",
        format!("{work_efficiency:.1}%"),
        efficiency_color,
    );

    if stats.impact.show {
        print_stat(
            "Target stopped % of runtime:",
            format!("{:.1}%", stats.target_stopped_pct()),
            Color::Yellow,
        );
        print_stat(
            "Estimated stop-induced slowdown:",
            stats.estimated_slowdown_display(),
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

/// A statistic and the information needed to render it.
enum UnwinderStatValue {
    Count(u64),
    Ratio(f64),
    CountBreakdown {
        count: u64,
        total: u64,
        total_label: &'static str,
    },
}

impl UnwinderStatValue {
    fn json(&self) -> serde_json::Value {
        match self {
            Self::Count(value) => json!(value),
            Self::Ratio(value) => json!(value),
            Self::CountBreakdown { count, .. } => json!(count),
        }
    }

    fn display(&self) -> String {
        match self {
            Self::Count(value) => value.to_string(),
            Self::Ratio(value) => format!("{:.1}%", value * 100.0),
            Self::CountBreakdown {
                count,
                total,
                total_label,
            } => format!("{count} ({:.1}% {total_label})", percent(*count, *total)),
        }
    }

    fn breakdown_percentage(&self) -> Option<f64> {
        match self {
            Self::CountBreakdown { count, total, .. } => Some(percent(*count, *total)),
            Self::Count(_) | Self::Ratio(_) => None,
        }
    }
}

/// One labeled row in an unwinder statistics section.
struct UnwinderStatRow {
    key: &'static str,
    label: &'static str,
    value: UnwinderStatValue,
    color: Color,
}

impl UnwinderStatRow {
    fn count(key: &'static str, label: &'static str, value: u64, color: Color) -> Self {
        Self {
            key,
            label,
            value: UnwinderStatValue::Count(value),
            color,
        }
    }

    fn ratio(key: &'static str, label: &'static str, value: f64, color: Color) -> Self {
        Self {
            key,
            label,
            value: UnwinderStatValue::Ratio(value),
            color,
        }
    }

    fn count_breakdown(
        key: &'static str,
        label: &'static str,
        count: u64,
        total: u64,
        total_label: &'static str,
        color: Color,
    ) -> Self {
        Self {
            key,
            label,
            value: UnwinderStatValue::CountBreakdown {
                count,
                total,
                total_label,
            },
            color,
        }
    }
}

macro_rules! stat_rows {
    ($($kind:ident($key:literal, $label:literal, $value:expr, $color:ident)),* $(,)?) => {
        vec![$(
            UnwinderStatRow::$kind($key, $label, $value, Color::$color)
        ),*]
    };
}

/// A named group of unwinder statistics.
struct UnwinderStatSection {
    key: &'static str,
    title: &'static str,
    rows: Vec<UnwinderStatRow>,
}

const fn miss_cause_label(cause: chronon::MissCause) -> &'static str {
    match cause {
        chronon::MissCause::NoAnchor => "Misses: no anchor:",
        chronon::MissCause::NoSlot => "Misses: no slot:",
        chronon::MissCause::SeqMoved => "Misses: stack changed:",
        chronon::MissCause::AnchorRaced => "Misses: anchor raced:",
        chronon::MissCause::StopParentMismatch => "Misses: parent mismatch:",
        chronon::MissCause::StopNotReached => "Misses: anchor not in chain:",
        chronon::MissCause::TopMoved => "Misses: top frame moved:",
        chronon::MissCause::Unproven => "Misses: unproven (write/read failed):",
        chronon::MissCause::WalkIncomplete => "Misses: incomplete walk:",
    }
}

pub(crate) const fn native_unwind_fallback_label(
    kind: chronon::NativeUnwindFallbackKind,
) -> &'static str {
    match kind {
        chronon::NativeUnwindFallbackKind::NoModule => "No module:",
        chronon::NativeUnwindFallbackKind::NoModuleUnwindData => "No module unwind data:",
        chronon::NativeUnwindFallbackKind::EhFrameHdrLookup => ".eh_frame_hdr lookup failed:",
        chronon::NativeUnwindFallbackKind::DwarfCfiIndexLookup => "DWARF CFI index lookup failed:",
        chronon::NativeUnwindFallbackKind::DwarfFdeRead => "DWARF FDE read failed:",
        chronon::NativeUnwindFallbackKind::DwarfUnwindInfo => "DWARF unwind row missing:",
        chronon::NativeUnwindFallbackKind::DwarfStackPointerMovedBackwards => {
            "DWARF moved stack backwards:"
        }
        chronon::NativeUnwindFallbackKind::DwarfDidNotAdvance => "DWARF did not advance:",
        chronon::NativeUnwindFallbackKind::DwarfCouldNotRecoverCfa => "DWARF CFA unavailable:",
        chronon::NativeUnwindFallbackKind::DwarfCouldNotRecoverReturnAddress => {
            "DWARF return address unavailable:"
        }
        chronon::NativeUnwindFallbackKind::DwarfCouldNotRecoverFramePointer => {
            "DWARF frame pointer unavailable:"
        }
        chronon::NativeUnwindFallbackKind::CompactUnwindInfo => "Compact unwind failed:",
        chronon::NativeUnwindFallbackKind::NoDwarfData => "Referenced DWARF data unavailable:",
        chronon::NativeUnwindFallbackKind::PeUnwindInfo => "PE unwind failed:",
    }
}

/// Unwinder counters arranged for text or JSON output.
pub(super) struct UnwinderStatsSummary {
    total_samples: u64,
    memory_reads: u64,
    memory_bytes_read: u64,
    frame_cache: Option<UnwinderStatSection>,
    sections: Vec<UnwinderStatSection>,
}

impl UnwinderStatsSummary {
    /// Arrange raw unwinder and cache counters into stable output sections.
    pub(super) fn new(unwinder: &InitializedAnyUnwinder, stats: &chronon::UnwinderStats) -> Self {
        let frame_cache = unwinder.frame_cache_stats().map(|stats| {
            let attempts = stats.hits + stats.partial_hits + stats.misses;
            let mut rows = stat_rows![
                count("hits", "Cache hits:", stats.hits, Green),
                count("partial_hits", "Partial hits:", stats.partial_hits, Yellow),
                count("misses", "Cache misses:", stats.misses, Red),
                ratio(
                    "hit_rate",
                    "Hit rate:",
                    fraction(stats.hits, attempts),
                    Green
                ),
                count(
                    "frames_from_cache",
                    "Frames served from cache:",
                    stats.frames_from_cache,
                    Magenta
                ),
            ];
            rows.extend(chronon::MissCause::ALL.iter().map(|&cause| {
                UnwinderStatRow::count_breakdown(
                    cause.key(),
                    miss_cause_label(cause),
                    stats.cause(cause),
                    stats.misses,
                    "of misses",
                    Color::Red,
                )
            }));
            rows.extend(stat_rows![
                count("evictions", "Slot evictions:", stats.evictions, Yellow),
                count(
                    "evict_refused",
                    "Stores refused (recent slots):",
                    stats.evict_refused,
                    Yellow
                ),
                count(
                    "overflows",
                    "Stores refused (overflow):",
                    stats.overflows,
                    Yellow
                ),
            ]);
            UnwinderStatSection {
                key: "frame_cache",
                title: "Frame Cache:",
                rows,
            }
        });

        let mut sections = Vec::with_capacity(5);
        sections.push(UnwinderStatSection {
            key: "walk_retries",
            title: "Python Walk Retries:",
            rows: stat_rows![
                count(
                    "retries",
                    "Extra walks after failures:",
                    stats.python_walk_retries,
                    Yellow
                ),
                count(
                    "recoveries",
                    "Samples recovered by a retry:",
                    stats.python_walk_retry_recoveries,
                    Green
                ),
            ],
        });
        if let Some(interner) = unwinder.interner_stats() {
            sections.push(UnwinderStatSection {
                key: "interner",
                title: "String Interner:",
                rows: stat_rows![
                    count("interned", "Strings interned:", interner.interned, Green),
                    count("hits", "Lookups served:", interner.hits, Green),
                ],
            });
        }
        if let Some(cache) = unwinder.code_table_stats() {
            sections.push(UnwinderStatSection {
                key: "code_table",
                title: "Code Table:",
                rows: stat_rows![
                    count("hits", "Cache hits:", cache.hits, Green),
                    count("misses", "Cache misses:", cache.misses, Red),
                    ratio(
                        "hit_rate",
                        "Hit rate:",
                        fraction(cache.hits, cache.hits + cache.misses),
                        Green
                    ),
                    count(
                        "invalidations",
                        "Invalidations:",
                        cache.invalidations,
                        Yellow
                    ),
                ],
            });
        }
        if let Some(cache) = unwinder.tlbc_cache_stats() {
            sections.push(UnwinderStatSection {
                key: "tlbc_cache",
                title: "TLBC Cache (free-threaded):",
                rows: stat_rows![
                    count("hits", "Cache hits:", cache.hits, Green),
                    count("misses", "Cache misses:", cache.misses, Red),
                    ratio(
                        "hit_rate",
                        "Hit rate:",
                        fraction(cache.hits, cache.hits + cache.misses),
                        Green
                    ),
                    count(
                        "invalidations",
                        "Invalidations:",
                        cache.invalidations,
                        Yellow
                    ),
                    count(
                        "stale_removals",
                        "Stale removals:",
                        cache.stale_removals,
                        Yellow
                    ),
                    count(
                        "lookup_failures",
                        "Lookup failures:",
                        stats.tlbc_lookup_failures,
                        Red
                    ),
                ],
            });
        }
        if let Some(native) = unwinder.native_unwinder_stats() {
            let fallback_count = native.unwind_fallbacks();
            let mut rows = stat_rows![
                count(
                    "samples_captured",
                    "Samples captured:",
                    native.samples_captured(),
                    Magenta
                ),
                count(
                    "frames_unwound",
                    "Frames unwound:",
                    native.frames_unwound(),
                    Green
                ),
                count(
                    "symbols_resolved",
                    "Symbols resolved:",
                    native.symbols_resolved(),
                    Green
                ),
                count(
                    "symbol_failures",
                    "Symbol failures:",
                    native.symbol_failures(),
                    Red
                ),
                ratio(
                    "symbol_success_rate",
                    "Symbol success rate:",
                    native.symbol_success_rate(),
                    Green
                ),
                count(
                    "module_refreshes",
                    "Module refreshes:",
                    native.module_refreshes(),
                    Yellow
                ),
            ];
            rows.push(UnwinderStatRow::count_breakdown(
                "frame_pointer_fallbacks",
                "Successful frame-pointer fallback steps:",
                fallback_count,
                native.frames_unwound(),
                "of frames",
                Color::Yellow,
            ));
            rows.extend(native.nonzero_unwind_fallbacks().map(|(kind, count)| {
                UnwinderStatRow::count_breakdown(
                    kind.key(),
                    native_unwind_fallback_label(kind),
                    count,
                    fallback_count,
                    "of fallbacks",
                    Color::Yellow,
                )
            }));
            sections.push(UnwinderStatSection {
                key: "native_unwinding",
                title: "Native Unwinding:",
                rows,
            });
        }

        Self {
            total_samples: stats.total_samples,
            memory_reads: stats.memory_reads,
            memory_bytes_read: stats.memory_bytes_read,
            frame_cache,
            sections,
        }
    }

    fn all_sections(&self) -> impl Iterator<Item = &UnwinderStatSection> {
        self.frame_cache.iter().chain(&self.sections)
    }
}

pub(super) fn unwinder_stats_summary_json(summary: &UnwinderStatsSummary) -> serde_json::Value {
    let mut value = json!({
        "total_samples": summary.total_samples,
        "memory_reads": summary.memory_reads,
        "memory_bytes_read": summary.memory_bytes_read,
    });
    for section in summary.all_sections() {
        let mut rows = serde_json::Map::with_capacity(section.rows.len());
        for row in &section.rows {
            if row.key != "hit_rate" {
                rows.insert(row.key.to_string(), row.value.json());
            }
        }
        value[section.key] = serde_json::Value::Object(rows);
    }
    value
}

pub(super) fn print_unwinder_stats_summary(summary: &UnwinderStatsSummary) {
    print_section_header("Unwinder Statistics", Color::Cyan);

    statusln!("\n{}", "Frame Cache:".bold());
    print_stat("Total samples:", summary.total_samples, Color::Magenta);
    if let Some(section) = summary.frame_cache.as_ref() {
        print_unwinder_stat_rows(section);
    } else {
        statusln!("  {} disabled", "Cache:".cyan());
    }

    for section in &summary.sections {
        statusln!("\n{}", section.title.bold());
        print_unwinder_stat_rows(section);
    }

    statusln!("\n{}", "Memory:".bold());
    let bytes_mb = summary.memory_bytes_read as f64 / (1024.0 * 1024.0);
    statusln!(
        "  {} {} ({})",
        "Read operations:".cyan(),
        summary.memory_reads.to_string().magenta(),
        format!("{bytes_mb:.1} MB").yellow()
    );
}

fn print_unwinder_stat_rows(section: &UnwinderStatSection) {
    let breakdown_label_width = section
        .rows
        .iter()
        .filter(|row| row.value.breakdown_percentage().is_some())
        .map(|row| row.label.len())
        .max()
        .unwrap_or_default();
    let breakdown_detail_width = section
        .rows
        .iter()
        .filter(|row| row.value.breakdown_percentage().is_some())
        .map(|row| row.value.display().len())
        .max()
        .unwrap_or_default();

    for row in &section.rows {
        if let Some(pct) = row.value.breakdown_percentage() {
            print_breakdown_stat(
                row.label,
                &row.value.display(),
                pct,
                breakdown_label_width,
                breakdown_detail_width,
                row.color,
            );
        } else {
            print_stat(row.label, row.value.display(), row.color);
        }
    }
}

fn fraction(part: u64, total: u64) -> f64 {
    if total > 0 {
        part as f64 / total as f64
    } else {
        0.0
    }
}

/// Percentage of `hits` out of `total`, returning 0.0 when `total` is zero.
fn percent(hits: u64, total: u64) -> f64 {
    fraction(hits, total) * 100.0
}

/// Count for one failed-sample category.
struct FailedSampleEntry {
    kind: chronon::SampleErrorKind,
    count: u64,
}

/// Failed-sample counts arranged for text or JSON output.
pub(super) struct FailedSampleSummary {
    sample_count: u64,
    successful: u64,
    total_errors: u64,
    errors: Vec<FailedSampleEntry>,
}

impl FailedSampleSummary {
    pub(super) fn new(stats: &chronon::UnwinderStats, sample_count: u64) -> Self {
        // Error entries are recorded per thread, so the denominator must use
        // the per-thread sample count rather than per-iteration total_samples.
        let total_errors = stats.error_stats.total();
        let sample_count = sample_count.saturating_add(
            stats
                .error_stats
                .get(chronon::SampleErrorKind::NativeThreadCapture),
        );
        Self {
            sample_count,
            successful: sample_count.saturating_sub(total_errors),
            total_errors,
            errors: stats
                .error_stats
                .iter_nonzero()
                .map(|(kind, count)| FailedSampleEntry { kind, count })
                .collect(),
        }
    }
}

pub(super) fn failed_sample_stats_json(summary: &FailedSampleSummary) -> serde_json::Value {
    let errors: Vec<_> = summary
        .errors
        .iter()
        .map(|entry| {
            json!({
                "kind": entry.kind.description(),
                "category": entry.kind.category(),
                "count": entry.count,
            })
        })
        .collect();

    json!({
        "overview": {
            "total_samples": summary.sample_count,
            "successful_samples": summary.successful,
            "total_errors": summary.total_errors,
        },
        "errors": errors,
    })
}

pub(super) fn print_failed_sample_stats(summary: &FailedSampleSummary) {
    print_section_header("Failed Sample Statistics", Color::Cyan);

    statusln!("\n{}", "Overview:".bold());
    print_stat(
        "Total samples:",
        format_count(summary.sample_count),
        Color::Magenta,
    );
    print_stat(
        "Successful:",
        format!(
            "{} ({:.2}%)",
            format_count(summary.successful),
            percent(summary.successful, summary.sample_count)
        ),
        Color::Green,
    );
    print_stat(
        "Sample errors:",
        format!(
            "{} ({:.2}%)",
            format_count(summary.total_errors),
            percent(summary.total_errors, summary.sample_count)
        ),
        if summary.total_errors == 0 {
            Color::Green
        } else {
            Color::Yellow
        },
    );

    if summary.total_errors == 0 {
        statusln!("\n  {}", "No failed samples recorded".green());
        return;
    }

    let description_width = summary
        .errors
        .iter()
        .map(|entry| entry.kind.description().len() + 1)
        .max()
        .unwrap_or(24)
        .max(24);
    let mut current_category = "";

    for entry in &summary.errors {
        if entry.kind.category() != current_category {
            current_category = entry.kind.category();
            statusln!("\n{}", format!("{current_category}:").bold());
        }

        let error_percentage = percent(entry.count, summary.total_errors);
        let sample_percentage = percent(entry.count, summary.sample_count);
        let text = format!(
            "{:<description_width$} {:>8} ({:>5.1}% of errors, {:>5.2}% of samples)  ",
            format!("{}:", entry.kind.description()),
            format_count(entry.count),
            error_percentage,
            sample_percentage,
        );
        statusprint!("  {} {}", "\u{25cf}".cyan(), text.cyan());

        for character in percentage_bar(error_percentage).chars() {
            if character == '\u{2588}' {
                statusprint!(
                    "{}",
                    character
                        .to_string()
                        .color(percentage_bar_color(error_percentage))
                );
            } else {
                statusprint!("{}", character.to_string().bright_black());
            }
        }
        statusln!();
    }
}

pub(super) fn format_count(count: u64) -> String {
    let digits = count.to_string();
    let mut formatted = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, character) in digits.chars().rev().enumerate() {
        if index > 0 && index % 3 == 0 {
            formatted.push(',');
        }
        formatted.push(character);
    }
    formatted.chars().rev().collect()
}

#[cfg(test)]
#[path = "stats_output_tests.rs"]
mod tests;

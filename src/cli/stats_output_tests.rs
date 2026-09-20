use super::{
    failed_sample_stats_json, format_count, percentage_bar, sampling_stats_summary_json,
    FailedSampleSummary, ImpactMetrics, PhaseTimingSummary, SamplingCounts, SamplingStatsSummary,
    BREAKDOWN_BAR_WIDTH,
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
        dropped_iterations: 0,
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

    let summary = FailedSampleSummary::new(&stats, 1000);
    let value = failed_sample_stats_json(&summary);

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
fn failed_capture_attempts_are_counted_without_output_records() {
    let stats = UnwinderStats::default();
    stats
        .error_stats
        .record(SampleErrorKind::NativeThreadCapture);
    stats
        .error_stats
        .record(SampleErrorKind::NativeThreadCapture);
    let summary = FailedSampleSummary::new(&stats, 0);
    let value = failed_sample_stats_json(&summary);
    assert_eq!(value["overview"]["total_samples"], 2);
    assert_eq!(value["overview"]["total_errors"], 2);
    assert_eq!(value["overview"]["successful_samples"], 0);
}

#[test]
fn sampling_summary_json_emits_raw_stop_time_and_derived_metrics() {
    // Stop time (8s) exceeds wall time (4s); the JSON reports the raw value.
    let summary = SamplingStatsSummary::profiling_run(
        "Profiling Statistics",
        4.0,
        counts(10, 8, 2),
        8,
        1.0,
        impact(8.0),
    );
    let value = sampling_stats_summary_json(&summary);

    assert_eq!(value["impact"]["target_stop_time_secs"], 8.0);
    assert_eq!(value["basic_statistics"]["wall_time"], 4.0);
    assert_eq!(value["performance_metrics"]["success_rate"], 80.0);
    assert!(value["performance_metrics"]["average_call_time_us"].is_number());
}

#[test]
fn unwinder_summary_json_preserves_cache_schema() {
    let summary = super::UnwinderStatsSummary {
        total_samples: 10,
        memory_reads: 20,
        memory_bytes_read: 30,
        frame_cache: Some(super::UnwinderStatSection {
            key: "frame_cache",
            title: "Frame Cache:",
            rows: vec![
                super::UnwinderStatRow::count("hits", "Cache hits:", 8, colored::Color::Green),
                super::UnwinderStatRow::ratio("hit_rate", "Hit rate:", 0.8, colored::Color::Green),
                super::UnwinderStatRow::count_breakdown(
                    "top_moved",
                    "Misses: top frame moved:",
                    2,
                    10,
                    "of misses",
                    colored::Color::Red,
                ),
            ],
        }),
        sections: Vec::new(),
    };

    let value = super::unwinder_stats_summary_json(&summary);

    assert_eq!(value["frame_cache"]["hits"], 8);
    assert_eq!(value["frame_cache"]["top_moved"], 2);
    assert!(value["frame_cache"].get("hit_rate").is_none());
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

    let value = sampling_stats_summary_json(&summary);
    assert_eq!(value["basic_statistics"]["total_attempts"], 10);
    assert_eq!(value["basic_statistics"]["successful_count"], 7);
    assert_eq!(value["basic_statistics"]["failed_count"], 3);
    assert_eq!(value["performance_metrics"]["success_rate"], 70.0);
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
}

#[test]
fn profiling_run_still_reports_collected_records_separately() {
    for collected_records in [0, 3600] {
        let summary = SamplingStatsSummary::profiling_run(
            "Profiling Statistics",
            2.0,
            counts(200, 180, 20),
            collected_records,
            0.5,
            impact(0.1),
        );
        let value = sampling_stats_summary_json(&summary);

        assert_eq!(value["basic_statistics"]["successful_count"], 180);
        assert_eq!(
            value["basic_statistics"]["collected_records"],
            collected_records
        );
    }
}

#[test]
fn target_stopped_pct_is_based_on_wall_time() {
    let summary = SamplingStatsSummary::profiling_run(
        "Profiling Statistics",
        4.0,
        counts(10, 8, 2),
        8,
        1.0,
        impact(0.5),
    );

    assert_eq!(summary.target_stopped_pct(), 12.5);
}

#[test]
fn target_stopped_pct_is_zero_when_wall_time_is_zero() {
    let summary = SamplingStatsSummary::profiling_run(
        "Profiling Statistics",
        0.0,
        counts(10, 8, 2),
        8,
        1.0,
        impact(0.5),
    );

    assert_eq!(summary.target_stopped_pct(), 0.0);
}

#[test]
fn estimated_slowdown_uses_unstopped_runtime_baseline() {
    let summary = SamplingStatsSummary::profiling_run(
        "Profiling Statistics",
        4.0,
        counts(10, 8, 2),
        8,
        1.0,
        impact(1.0),
    );

    assert_eq!(summary.estimated_slowdown_multiplier(), Some(4.0 / 3.0));
    assert_eq!(summary.estimated_slowdown_pct().map(f64::round), Some(33.0));
}

#[test]
fn estimated_slowdown_display_includes_pct_and_multiplier() {
    let summary = SamplingStatsSummary::profiling_run(
        "Profiling Statistics",
        10.0,
        counts(10, 8, 2),
        8,
        1.0,
        impact(1.0),
    );

    assert_eq!(summary.estimated_slowdown_display(), "11.1% slower (1.11x)");
}

#[test]
fn estimated_slowdown_display_when_stop_exceeds_wall_time() {
    let summary = SamplingStatsSummary::profiling_run(
        "Profiling Statistics",
        5.0,
        counts(10, 8, 2),
        8,
        1.0,
        impact(5.0),
    );
    assert_eq!(
        summary.estimated_slowdown_display(),
        "N/A (cumulative thread stop time equals wall time)"
    );

    let summary = SamplingStatsSummary::profiling_run(
        "Profiling Statistics",
        5.0,
        counts(10, 8, 2),
        8,
        1.0,
        impact(8.0),
    );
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
fn counts_use_thousands_separators() {
    assert_eq!(format_count(0), "0");
    assert_eq!(format_count(999), "999");
    assert_eq!(format_count(1_000), "1,000");
    assert_eq!(format_count(12_345_678), "12,345,678");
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

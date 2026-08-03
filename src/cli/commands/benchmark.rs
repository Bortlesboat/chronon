//! Benchmark command implementation.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use colored::Colorize;

use crate::cli::output::{fatal_with, target_pid_diagnostic, with_buffered_stdout};
use crate::cli::stats_output::{
    print_failed_sample_stats, print_sampling_stats_summary, print_unwinder_stats_summary,
    success_rate_color, FailedSampleSummary, ImpactMetrics, SamplingCounts, SamplingStatsSummary,
    UnwinderStatsSummary,
};
use crate::cli::unwinder::{AnyUnwinder, InitUnwinder, InitializedAnyUnwinder};
use crate::cli::ThreadMode;

const BENCHMARK_PROGRESS_INTERVAL: u64 = 10000;

struct BenchmarkResults {
    wall_time: f64,
    total_attempts: u64,
    sample_count: u64,
    fail_count: u64,
    total_work_time: f64,
    impact: ImpactMetrics,
}

pub(crate) fn run(
    pid: i32,
    duration: Duration,
    threads: ThreadMode,
    capture: super::super::CaptureOptions,
) -> io::Result<()> {
    with_buffered_stdout(|out| run_inner(out, pid, duration, threads, capture))
}

fn run_inner(
    out: &mut impl Write,
    pid: i32,
    duration: Duration,
    threads: ThreadMode,
    capture: super::super::CaptureOptions,
) -> io::Result<()> {
    writeln!(out, "{}", "Chronon Benchmark Tool".magenta().bold())?;
    writeln!(out, "{}", "=".repeat(22).magenta().bold())?;
    writeln!(out)?;

    writeln!(out, "{} {}", "Target PID:".cyan(), format!("{pid}").bold())?;
    writeln!(
        out,
        "{} {}",
        "Duration:".cyan(),
        format!("{duration:?}").yellow()
    )?;
    writeln!(
        out,
        "{} {}",
        "Thread mode:".cyan(),
        match threads {
            ThreadMode::All => "all",
            ThreadMode::Main => "main only",
            ThreadMode::Active => "active only",
        }
        .yellow()
    )?;
    writeln!(
        out,
        "{} {}",
        "Frame caching:".cyan(),
        if capture.cache_frames() {
            "enabled"
        } else {
            "disabled"
        }
    )?;
    writeln!(
        out,
        "{} {}",
        "Native unwinding:".cyan(),
        if capture.native() {
            "enabled"
        } else {
            "disabled"
        }
    )?;
    writeln!(
        out,
        "{} {}",
        "Blocking mode:".cyan(),
        if capture.blocking() {
            "enabled"
        } else {
            "disabled"
        }
    )?;
    writeln!(out, "\n{}", "Initializing unwinder...".blue())?;

    let config = capture.to_unwinder_config(chronon::ProfilingMode::Wall);
    let thread_selection = threads.thread_selection();

    let unwinder = AnyUnwinder::create(pid, config).unwrap_or_else(|err| {
        fatal_with(target_pid_diagnostic(
            format!("Chronon couldn't attach to process {pid} for benchmarking."),
            &err,
            pid,
        ))
    });
    let mut unwinder = unwinder.init(thread_selection).unwrap_or_else(|err| {
        fatal_with(target_pid_diagnostic(
            format!(
                "Chronon attached to process {pid}, but benchmarking could not be initialized."
            ),
            &err,
            pid,
        ))
    });

    #[cfg(target_os = "linux")]
    {
        let chosen = capture.memory_reader();
        let effective = chronon::resolve_reader(chosen);
        let note = if effective == chosen {
            String::new()
        } else {
            format!(" (this kernel has no {})", chosen.description())
        };
        writeln!(
            out,
            "{} {}{note}",
            "Memory reader:".cyan(),
            effective.description()
        )?;
    }

    writeln!(out, "{}", "Unwinder initialized successfully".green())?;

    let show_stats = capture.collect_stats();
    let results = run_benchmark(out, &mut unwinder, duration, show_stats)?;
    let sample_count = results.sample_count;
    // Stats summaries go to stderr via the `statusln!` macro, so they don't
    // need (and can't share) the stdout writer threaded through here.
    print_benchmark_results(results);
    print_unwinder_stats(&unwinder, show_stats, sample_count);
    Ok(())
}
fn run_benchmark(
    out: &mut impl Write,
    unwinder: &mut InitializedAnyUnwinder,
    duration: Duration,
    show_stats: bool,
) -> io::Result<BenchmarkResults> {
    let mut sample_count: u64 = 0;
    let mut fail_count: u64 = 0;
    let mut total_work_time: f64 = 0.0;
    let mut total_attempts: u64 = 0;

    let start_time = Instant::now();

    writeln!(
        out,
        "{}",
        format!("Benchmarking sampling speed for {duration:?}...")
            .cyan()
            .bold()
    )?;

    while start_time.elapsed() < duration {
        total_attempts += 1;
        let work_start = Instant::now();

        match unwinder.get_stack_trace() {
            Ok(result) => {
                if !result.is_empty() {
                    sample_count += 1;
                }
            }
            Err(_) => {
                fail_count += 1;
            }
        }

        let work_elapsed = work_start.elapsed().as_secs_f64();
        total_work_time += work_elapsed;

        #[allow(clippy::manual_is_multiple_of)]
        if total_attempts % BENCHMARK_PROGRESS_INTERVAL == 0 {
            let avg_work_time_us = (total_work_time / total_attempts as f64) * 1e6;
            let work_rate = if total_work_time > 0.0 {
                total_attempts as f64 / total_work_time
            } else {
                0.0
            };
            let success_rate = (sample_count as f64 / total_attempts as f64) * 100.0;

            let success_color = success_rate_color(success_rate);

            write!(
                out,
                "\r{} {total_attempts} | {} {} | {} {} | {} {}    ",
                "Attempts:".cyan(),
                "Success:".cyan(),
                format!("{success_rate:.1}%").color(success_color),
                "Rate:".cyan(),
                format!("{work_rate:.1}Hz").magenta(),
                "Avg:".cyan(),
                format!("{avg_work_time_us:.2}\u{b5}s").yellow(),
            )?;
            out.flush()?;
        }
    }

    writeln!(out)?;

    let wall_time = start_time.elapsed().as_secs_f64();

    Ok(BenchmarkResults {
        wall_time,
        total_attempts,
        sample_count,
        fail_count,
        total_work_time,
        impact: ImpactMetrics::from_stats(unwinder.get_stats(), show_stats),
    })
}

fn print_benchmark_results(results: BenchmarkResults) {
    let summary = SamplingStatsSummary::benchmark(
        "get_stack_trace() Benchmark Results",
        results.wall_time,
        SamplingCounts {
            total_attempts: results.total_attempts,
            successful_count: results.sample_count,
            failed_count: results.fail_count,
        },
        results.total_work_time,
        results.impact,
    );
    print_sampling_stats_summary(&summary);
}
fn print_unwinder_stats(
    unwinder: &InitializedAnyUnwinder,
    show_error_stats: bool,
    sample_count: u64,
) {
    if let Ok(stats) = unwinder.get_stats() {
        let summary = UnwinderStatsSummary::new(unwinder, stats);
        print_unwinder_stats_summary(&summary);
        if show_error_stats {
            let failed_summary = FailedSampleSummary::new(stats, sample_count);
            print_failed_sample_stats(&failed_summary);
        }
    }
}

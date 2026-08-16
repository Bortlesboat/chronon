//! Benchmark command implementation.

use std::io::{self, Write};
use std::time::Duration;

use colored::Colorize;

use crate::cli::output::{fatal_with, target_pid_diagnostic, with_buffered_stdout};
use crate::cli::stats_output::{
    print_failed_sample_stats, print_sampling_stats_summary, print_unwinder_stats_summary,
    success_rate_color, FailedSampleSummary, ImpactMetrics, SamplingCounts, SamplingStatsSummary,
    UnwinderStatsSummary,
};
use crate::cli::ThreadMode;
use crate::profiler::benchmark::{
    self, BenchmarkError, BenchmarkEvent, BenchmarkProgress, BenchmarkRequest, BenchmarkResults,
};
use crate::profiler::unwinder::{InitUnwinder, InitializedAnyUnwinder};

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

    let show_stats = capture.collect_stats();
    let run = match benchmark::execute(
        BenchmarkRequest {
            pid,
            duration,
            thread_selection,
            unwinder: config,
        },
        |event| match event {
            BenchmarkEvent::InitializingNative => {
                crate::cli::unwinder::write_native_initialization_status();
                Ok(())
            }
            BenchmarkEvent::Initialized => {
                #[cfg(target_os = "linux")]
                print_memory_reader(out, capture.memory_reader())?;
                print_unwinder_initialized(out)
            }
            BenchmarkEvent::SamplingStarted => print_benchmark_started(out, duration),
            BenchmarkEvent::Progress(progress) => print_progress(out, progress),
            BenchmarkEvent::Finished => writeln!(out),
        },
    ) {
        Ok(run) => run,
        Err(BenchmarkError::Attach(error)) => fatal_with(target_pid_diagnostic(
            format!("Chronon couldn't attach to process {pid} for benchmarking."),
            &error,
            pid,
        )),
        Err(BenchmarkError::Initialize(error)) => fatal_with(target_pid_diagnostic(
            format!(
                "Chronon attached to process {pid}, but benchmarking could not be initialized."
            ),
            &error,
            pid,
        )),
        Err(BenchmarkError::Event(error)) => return Err(error),
    };
    let impact = ImpactMetrics::from_stats(run.unwinder.get_stats(), show_stats);
    let results = run.results;
    let sample_count = results.sample_count;
    // Stats summaries go to stderr via the `statusln!` macro, so they don't
    // need (and can't share) the stdout writer threaded through here.
    print_benchmark_results(results, impact);
    print_unwinder_stats(&run.unwinder, show_stats, sample_count);
    Ok(())
}

#[cfg(target_os = "linux")]
fn print_memory_reader(out: &mut impl Write, chosen: chronon::LinuxMemoryReader) -> io::Result<()> {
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
    )
}

fn print_unwinder_initialized(out: &mut impl Write) -> io::Result<()> {
    writeln!(out, "{}", "Unwinder initialized successfully".green())
}

fn print_benchmark_started(out: &mut impl Write, duration: Duration) -> io::Result<()> {
    writeln!(
        out,
        "{}",
        format!("Benchmarking sampling speed for {duration:?}...")
            .cyan()
            .bold()
    )
}

fn print_progress(out: &mut impl Write, progress: BenchmarkProgress) -> io::Result<()> {
    let success_color = success_rate_color(progress.success_rate);
    write!(
        out,
        "\r{} {} | {} {} | {} {} | {} {}    ",
        "Attempts:".cyan(),
        progress.total_attempts,
        "Success:".cyan(),
        format!("{:.1}%", progress.success_rate).color(success_color),
        "Rate:".cyan(),
        format!("{:.1}Hz", progress.work_rate).magenta(),
        "Avg:".cyan(),
        format!("{:.2}\u{b5}s", progress.average_work_time_us).yellow(),
    )?;
    out.flush()
}

fn print_benchmark_results(results: BenchmarkResults, impact: ImpactMetrics) {
    let summary = SamplingStatsSummary::benchmark(
        "get_stack_trace() Benchmark Results",
        results.wall_time,
        SamplingCounts {
            total_attempts: results.total_attempts,
            successful_count: results.sample_count,
            failed_count: results.fail_count,
        },
        results.total_work_time,
        impact,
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

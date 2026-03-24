//! Benchmark command implementation.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use colored::{Color, Colorize};

use chronon::{ThreadSelection, UnwinderConfig};

use crate::cli::output::{fatal_with, target_pid_diagnostic};
use crate::cli::stats_output::{
    print_failed_sample_stats, print_sampling_stats_summary, print_unwinder_stats_summary,
    SamplingStatsSummary,
};
use crate::cli::unwinder::{AnyUnwinder, InitUnwinder, InitializedAnyUnwinder, UninitUnwinder};
use crate::cli::ThreadMode;

const BENCHMARK_PROGRESS_INTERVAL: u64 = 10000;
const SUCCESS_RATE_HIGH_THRESHOLD: f64 = 95.0;
const SUCCESS_RATE_MEDIUM_THRESHOLD: f64 = 80.0;

struct BenchmarkResults {
    wall_time: f64,
    total_attempts: u64,
    sample_count: u64,
    fail_count: u64,
    total_work_time: f64,
}

pub struct BenchmarkOptions {
    pub capture: super::super::CaptureOptions,
    pub show_stats: bool,
}

pub fn run(pid: i32, duration: u64, threads: ThreadMode, opts: &BenchmarkOptions) {
    use chronon::{DebugConfig, NativeUnwindConfig, ProfilingConfig, PythonUnwindConfig};

    println!("{}", "Chronon Benchmark Tool".magenta().bold());
    println!("{}", "=".repeat(22).magenta().bold());
    println!();

    let (all_threads, only_active_thread) = match threads {
        ThreadMode::All => (true, false),
        ThreadMode::Main => (false, false),
        ThreadMode::Active => (true, true),
    };

    println!("{} {}", "Target PID:".cyan(), format!("{pid}").bold());
    println!(
        "{} {} seconds",
        "Duration:".cyan(),
        format!("{duration}").yellow()
    );
    println!(
        "{} {}",
        "All threads:".cyan(),
        if all_threads { "yes" } else { "no" }
    );
    println!(
        "{} {}",
        "Only active:".cyan(),
        if only_active_thread { "yes" } else { "no" }
    );
    println!(
        "{} {}",
        "Frame caching:".cyan(),
        if opts.capture.cache_frames {
            "enabled"
        } else {
            "disabled"
        }
    );
    println!(
        "{} {}",
        "Native unwinding:".cyan(),
        if opts.capture.native {
            "enabled"
        } else {
            "disabled"
        }
    );
    println!(
        "{} {}",
        "Blocking mode:".cyan(),
        if opts.capture.blocking {
            "enabled"
        } else {
            "disabled"
        }
    );

    println!("\n{}", "Initializing unwinder...".blue());

    let config = UnwinderConfig {
        profiling: ProfilingConfig {
            only_active_thread,
            blocking: opts.capture.blocking,
            ..Default::default()
        },
        native: NativeUnwindConfig {
            enabled: opts.capture.native,
            ..Default::default()
        },
        python: PythonUnwindConfig {
            cache_frames: opts.capture.cache_frames,
            ..Default::default()
        },
        debug: DebugConfig {
            collect_stats: true,
            ..Default::default()
        },
    };

    let unwinder = AnyUnwinder::create(pid, opts.capture.native, config).unwrap_or_else(|err| {
        fatal_with(target_pid_diagnostic(
            format!("Chronon couldn't attach to process {pid} for benchmarking."),
            &err,
            pid,
        ))
    });
    let mut unwinder = unwinder
        .init(ThreadSelection::AllThreads)
        .unwrap_or_else(|err| {
            fatal_with(target_pid_diagnostic(
                format!(
                    "Chronon attached to process {pid}, but benchmarking could not be initialized."
                ),
                &err,
                pid,
            ))
        });

    println!("{}", "Unwinder initialized successfully".green());

    let results = run_benchmark(&mut unwinder, duration);
    print_benchmark_results(&results);
    print_unwinder_stats(&unwinder, opts.show_stats, results.sample_count);
}
fn run_benchmark(unwinder: &mut InitializedAnyUnwinder, duration_seconds: u64) -> BenchmarkResults {
    let mut sample_count: u64 = 0;
    let mut fail_count: u64 = 0;
    let mut total_work_time: f64 = 0.0;
    let mut total_attempts: u64 = 0;

    let start_time = Instant::now();
    let end_duration = Duration::from_secs(duration_seconds);

    println!(
        "{}",
        format!("Benchmarking sampling speed for {duration_seconds} seconds...")
            .cyan()
            .bold()
    );

    while start_time.elapsed() < end_duration {
        total_attempts += 1;
        let work_start = Instant::now();

        let _span = tracing::debug_span!("sample", n = total_attempts).entered();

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

            let success_color = if success_rate >= SUCCESS_RATE_HIGH_THRESHOLD {
                Color::Green
            } else if success_rate >= SUCCESS_RATE_MEDIUM_THRESHOLD {
                Color::Yellow
            } else {
                Color::Red
            };

            print!(
                "\r{} {total_attempts} | {} {} | {} {} | {} {}    ",
                "Attempts:".cyan(),
                "Success:".cyan(),
                format!("{success_rate:.1}%").color(success_color),
                "Rate:".cyan(),
                format!("{work_rate:.1}Hz").magenta(),
                "Avg:".cyan(),
                format!("{avg_work_time_us:.2}\u{b5}s").yellow(),
            );
            let _ = io::stdout().flush();
        }
    }

    println!();

    let wall_time = start_time.elapsed().as_secs_f64();

    BenchmarkResults {
        wall_time,
        total_attempts,
        sample_count,
        fail_count,
        total_work_time,
    }
}

fn print_benchmark_results(results: &BenchmarkResults) {
    let summary = SamplingStatsSummary::benchmark(
        "get_stack_trace() Benchmark Results",
        results.wall_time,
        results.total_attempts,
        results.sample_count,
        results.fail_count,
        results.total_work_time,
    );
    print_sampling_stats_summary(&summary);
}
fn print_unwinder_stats(
    unwinder: &InitializedAnyUnwinder,
    show_error_stats: bool,
    sample_count: u64,
) {
    if let Ok(stats) = unwinder.get_stats() {
        print_unwinder_stats_summary(unwinder);
        if show_error_stats {
            print_failed_sample_stats(stats, sample_count);
        }
    }
}

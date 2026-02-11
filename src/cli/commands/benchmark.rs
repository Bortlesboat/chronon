//! Benchmark command implementation.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use colored::Colorize;

use chronon::stats::ErrorStatsFormatter;
use chronon::{ThreadSelection, UnwinderConfig};

use crate::cli::output::{
    fatal_error, BLUE, BOLD, BOLD_CYAN, BOLD_GREEN, BOLD_MAGENTA, BOLD_RED, BOLD_YELLOW, CYAN,
    GREEN, MAGENTA, RED, RESET, YELLOW,
};
use crate::cli::unwinder::{AnyUnwinder, InitUnwinder, InitializedAnyUnwinder, UninitUnwinder};
use crate::cli::ThreadMode;

const BENCHMARK_PROGRESS_INTERVAL: u64 = 10000;
const SUCCESS_RATE_HIGH_THRESHOLD: f64 = 95.0;
const SUCCESS_RATE_MEDIUM_THRESHOLD: f64 = 80.0;
const STATS_HEADER_WIDTH: usize = 60;

struct BenchmarkResults {
    wall_time: f64,
    total_attempts: u64,
    sample_count: u64,
    fail_count: u64,
    success_rate: f64,
    total_work_time: f64,
    avg_work_time_us: f64,
    work_rate_hz: f64,
    samples_per_sec: f64,
}

pub struct BenchmarkOptions {
    pub profiling: super::super::ProfilingFlags,
    pub no_cache: bool,
    pub show_stats: bool,
}

pub fn run(pid: i32, duration: u64, threads: ThreadMode, opts: &BenchmarkOptions) {
    use chronon::{DebugConfig, NativeUnwindConfig, ProfilingConfig, PythonUnwindConfig};

    println!("{BOLD_MAGENTA}Chronon Benchmark Tool{RESET}");
    println!("{}={}", BOLD_MAGENTA, "=".repeat(21));
    println!();

    let (all_threads, only_active_thread) = match threads {
        ThreadMode::All => (true, false),
        ThreadMode::Main => (false, false),
        ThreadMode::Active => (true, true),
    };

    println!("{CYAN}Target PID:{RESET}         {BOLD}{pid}{RESET}");
    println!("{CYAN}Duration:{RESET}           {YELLOW}{duration}{RESET} seconds");
    println!(
        "{}All threads:{}        {}",
        CYAN,
        RESET,
        if all_threads { "yes" } else { "no" }
    );
    println!(
        "{}Only active:{}        {}",
        CYAN,
        RESET,
        if only_active_thread { "yes" } else { "no" }
    );
    println!(
        "{}Frame caching:{}      {}",
        CYAN,
        RESET,
        if opts.no_cache { "disabled" } else { "enabled" }
    );
    println!(
        "{}Native unwinding:{}   {}",
        CYAN,
        RESET,
        if opts.profiling.native {
            "enabled"
        } else {
            "disabled"
        }
    );
    println!(
        "{}Blocking mode:{}      {}",
        CYAN,
        RESET,
        if opts.profiling.blocking {
            "enabled"
        } else {
            "disabled"
        }
    );

    println!("\n{BLUE}Initializing unwinder...{RESET}");

    let config = UnwinderConfig {
        profiling: ProfilingConfig {
            only_active_thread,
            blocking: opts.profiling.blocking,
            ..Default::default()
        },
        native: NativeUnwindConfig {
            enabled: opts.profiling.native,
            ..Default::default()
        },
        python: PythonUnwindConfig {
            cache_frames: !opts.no_cache,
            ..Default::default()
        },
        debug: DebugConfig {
            collect_stats: true,
            ..Default::default()
        },
    };

    let unwinder = AnyUnwinder::create(pid, opts.profiling.native, config)
        .unwrap_or_else(|e| fatal_error("Failed to create unwinder", e));
    let mut unwinder = unwinder
        .init(ThreadSelection::AllThreads)
        .unwrap_or_else(|e| fatal_error("Failed to initialize unwinder", e));

    println!("{GREEN}Unwinder initialized successfully{RESET}");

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

    println!("{BOLD_CYAN}Benchmarking sampling speed for {duration_seconds} seconds...{RESET}");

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
                GREEN
            } else if success_rate >= SUCCESS_RATE_MEDIUM_THRESHOLD {
                YELLOW
            } else {
                RED
            };

            print!(
                "\r{CYAN}Attempts:{RESET} {total_attempts} | {CYAN}Success:{RESET} {success_color}{success_rate:.1}%{RESET} | {CYAN}Rate:{RESET} {MAGENTA}{work_rate:.1}Hz{RESET} | {CYAN}Avg:{RESET} {YELLOW}{avg_work_time_us:.2}µs{RESET}    "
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
        success_rate: if total_attempts > 0 {
            (sample_count as f64 / total_attempts as f64) * 100.0
        } else {
            0.0
        },
        total_work_time,
        avg_work_time_us: if total_attempts > 0 {
            (total_work_time / total_attempts as f64) * 1e6
        } else {
            0.0
        },
        work_rate_hz: if total_work_time > 0.0 {
            total_attempts as f64 / total_work_time
        } else {
            0.0
        },
        samples_per_sec: if wall_time > 0.0 {
            sample_count as f64 / wall_time
        } else {
            0.0
        },
    }
}

fn print_benchmark_results(results: &BenchmarkResults) {
    println!("\n{}{}={}", BOLD_GREEN, "=".repeat(60), RESET);
    println!("{BOLD_GREEN}get_stack_trace() Benchmark Results{RESET}");
    println!("{}{}={}", BOLD_GREEN, "=".repeat(60), RESET);

    println!("\n{BOLD_CYAN}Basic Statistics:{RESET}");
    println!(
        "  {}Wall time:{}           {}{:.3}{} seconds",
        CYAN, RESET, YELLOW, results.wall_time, RESET
    );
    println!(
        "  {}Total attempts:{}      {}{}{}",
        CYAN, RESET, MAGENTA, results.total_attempts, RESET
    );
    println!(
        "  {}Successful samples:{}  {}{}{}",
        CYAN, RESET, GREEN, results.sample_count, RESET
    );
    println!(
        "  {}Failed samples:{}      {}{}{}",
        CYAN, RESET, RED, results.fail_count, RESET
    );

    let success_color = if results.success_rate >= 95.0 {
        BOLD_GREEN
    } else if results.success_rate >= 80.0 {
        BOLD_YELLOW
    } else {
        BOLD_RED
    };

    println!(
        "  {}Success rate:{}        {}{:.2}%{}",
        CYAN, RESET, success_color, results.success_rate, RESET
    );

    println!("\n{BOLD_CYAN}Performance Metrics:{RESET}");
    println!(
        "  {}Average call time:{}   {}{:.2}{} µs",
        CYAN, RESET, YELLOW, results.avg_work_time_us, RESET
    );
    println!(
        "  {}Work rate:{}           {}{:.1}{} calls/sec",
        CYAN, RESET, MAGENTA, results.work_rate_hz, RESET
    );
    println!(
        "  {}Sample rate:{}         {}{:.1}{} samples/sec",
        CYAN, RESET, MAGENTA, results.samples_per_sec, RESET
    );
    println!(
        "  {}Total work time:{}     {}{:.3}{} seconds",
        CYAN, RESET, YELLOW, results.total_work_time, RESET
    );

    let efficiency = (results.total_work_time / results.wall_time) * 100.0;
    let efficiency_color = if efficiency >= 80.0 {
        GREEN
    } else if efficiency >= 50.0 {
        YELLOW
    } else {
        RED
    };

    println!("  {CYAN}Work efficiency:{RESET}     {efficiency_color}{efficiency:.1}%{RESET}");
}
fn print_unwinder_stats(
    unwinder: &InitializedAnyUnwinder,
    show_error_stats: bool,
    sample_count: u64,
) {
    if let Ok(stats) = unwinder.get_stats() {
        println!(
            "\n{}{}={}",
            BOLD_CYAN,
            "=".repeat(STATS_HEADER_WIDTH),
            RESET
        );
        println!("{BOLD_CYAN}Unwinder Statistics{RESET}");
        println!("{}{}={}", BOLD_CYAN, "=".repeat(STATS_HEADER_WIDTH), RESET);

        println!("\n{BOLD}Frame Cache:{RESET}");
        println!(
            "  {}Total samples:{}       {}{}{}",
            CYAN, RESET, MAGENTA, stats.total_samples, RESET
        );

        if let Some(frame_cache) = unwinder.frame_cache() {
            let fc_stats = frame_cache.stats();
            let total_cache_attempts = fc_stats.hits + fc_stats.partial_hits + fc_stats.misses;
            let hit_rate = if total_cache_attempts > 0 {
                (fc_stats.hits as f64 / total_cache_attempts as f64) * 100.0
            } else {
                0.0
            };

            println!(
                "  {}Cache hits:{}          {}{}{}",
                CYAN, RESET, GREEN, fc_stats.hits, RESET
            );
            println!(
                "  {}Partial hits:{}        {}{}{}",
                CYAN, RESET, YELLOW, fc_stats.partial_hits, RESET
            );
            println!(
                "  {}Cache misses:{}        {}{}{}",
                CYAN, RESET, RED, fc_stats.misses, RESET
            );
            println!("  {CYAN}Hit rate:{RESET}            {GREEN}{hit_rate:.1}%{RESET}");
        } else {
            println!("  {CYAN}Cache:{RESET} disabled");
        }

        println!("\n{BOLD}Memory:{RESET}");
        let bytes_mb = stats.memory_bytes_read as f64 / (1024.0 * 1024.0);
        println!(
            "  {}Read operations:{}     {}{}{} ({}{:.1} MB{})",
            CYAN, RESET, MAGENTA, stats.memory_reads, RESET, YELLOW, bytes_mb, RESET
        );

        if show_error_stats {
            print_error_stats(stats, sample_count);
        }
    }
}

fn print_error_stats(stats: &chronon::UnwinderStats, sample_count: u64) {
    println!(
        "\n{}{}={}",
        BOLD_CYAN,
        "=".repeat(STATS_HEADER_WIDTH),
        RESET
    );
    println!("{BOLD_CYAN}Failed Sample Statistics{RESET}");
    println!("{}{}={}", BOLD_CYAN, "=".repeat(STATS_HEADER_WIDTH), RESET);

    let formatter = ErrorStatsFormatter::new(&stats.error_stats, stats.total_samples, sample_count);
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
    if line.starts_with("Overview:") || line.ends_with(':') && !line.contains("●") {
        println!("{BOLD}{line}{RESET}");
    } else if line.contains("●") {
        print_error_entry(&line);
    } else if line.contains("Total samples:")
        || line.contains("Successful:")
        || line.contains("Failed samples:")
    {
        print_overview_line(&line);
    } else if line.contains("No failed samples") {
        println!("  {}{}{}", GREEN, line.trim(), RESET);
    } else {
        println!("{line}");
    }
}

fn print_overview_line(line: &str) {
    if let Some((label, rest)) = line.split_once(':') {
        let label = label.trim();
        let value = rest.trim();

        let color = if label.contains("Failed") {
            if value.starts_with('0') {
                GREEN
            } else {
                YELLOW
            }
        } else if label.contains("Successful") {
            GREEN
        } else {
            MAGENTA
        };

        println!("  {CYAN}{label}:{RESET} {color}{value}{RESET}");
    } else {
        println!("{line}");
    }
}

/// Parse a percentage from text like "name (XX.X%)" and return an ANSI color code.
fn parse_percentage_color(text: &str) -> &'static str {
    let Some(pct_start) = text.find('(') else {
        return YELLOW;
    };
    let Some(pct_end) = text.find('%') else {
        return YELLOW;
    };
    match text[pct_start + 1..pct_end].trim().parse::<f64>() {
        Ok(pct) if pct > 50.0 => RED,
        Ok(pct) if pct > 10.0 => YELLOW,
        Ok(_) => GREEN,
        Err(_) => YELLOW,
    }
}

fn print_error_entry(line: &str) {
    if let Some(bullet_pos) = line.find('●') {
        let after_bullet = &line[bullet_pos + 3..];
        let pct_color = parse_percentage_color(after_bullet);

        let bar_start = after_bullet.find(['█', '░']).unwrap_or(after_bullet.len());
        let (text_part, bar_part) = after_bullet.split_at(bar_start);

        print!("  {} {}{}{}", "●".cyan(), CYAN, text_part.trim(), RESET);

        for c in bar_part.chars() {
            if c == '█' {
                print!("{pct_color}{c}{RESET}");
            } else {
                print!("\x1b[90m{c}\x1b[0m");
            }
        }
        println!();
    } else {
        println!("{line}");
    }
}

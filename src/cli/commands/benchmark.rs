//! Benchmark command implementation.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use colored::{Color, Colorize};

use chronon::stats::ErrorStatsFormatter;
use chronon::{ThreadSelection, UnwinderConfig};

use crate::cli::output::{fatal_with, target_pid_diagnostic};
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
    let separator = "=".repeat(61);
    println!("\n{}", separator.green().bold());
    println!("{}", "get_stack_trace() Benchmark Results".green().bold());
    println!("{}", separator.green().bold());

    println!("\n{}", "Basic Statistics:".cyan().bold());
    println!(
        "  {} {} seconds",
        "Wall time:".cyan(),
        format!("{:.3}", results.wall_time).yellow()
    );
    println!(
        "  {} {}",
        "Total attempts:".cyan(),
        format!("{}", results.total_attempts).magenta()
    );
    println!(
        "  {} {}",
        "Successful samples:".cyan(),
        format!("{}", results.sample_count).green()
    );
    println!(
        "  {} {}",
        "Failed samples:".cyan(),
        format!("{}", results.fail_count).red()
    );

    let success_color = if results.success_rate >= 95.0 {
        Color::Green
    } else if results.success_rate >= 80.0 {
        Color::Yellow
    } else {
        Color::Red
    };

    println!(
        "  {} {}",
        "Success rate:".cyan(),
        format!("{:.2}%", results.success_rate)
            .color(success_color)
            .bold()
    );

    println!("\n{}", "Performance Metrics:".cyan().bold());
    println!(
        "  {} {} \u{b5}s",
        "Average call time:".cyan(),
        format!("{:.2}", results.avg_work_time_us).yellow()
    );
    println!(
        "  {} {} calls/sec",
        "Work rate:".cyan(),
        format!("{:.1}", results.work_rate_hz).magenta()
    );
    println!(
        "  {} {} samples/sec",
        "Sample rate:".cyan(),
        format!("{:.1}", results.samples_per_sec).magenta()
    );
    println!(
        "  {} {} seconds",
        "Total work time:".cyan(),
        format!("{:.3}", results.total_work_time).yellow()
    );

    let efficiency = (results.total_work_time / results.wall_time) * 100.0;
    let efficiency_color = if efficiency >= 80.0 {
        Color::Green
    } else if efficiency >= 50.0 {
        Color::Yellow
    } else {
        Color::Red
    };

    println!(
        "  {} {}",
        "Work efficiency:".cyan(),
        format!("{efficiency:.1}%").color(efficiency_color)
    );
}
fn print_unwinder_stats(
    unwinder: &InitializedAnyUnwinder,
    show_error_stats: bool,
    sample_count: u64,
) {
    if let Ok(stats) = unwinder.get_stats() {
        let separator = "=".repeat(STATS_HEADER_WIDTH + 1);
        println!("\n{}", separator.cyan().bold());
        println!("{}", "Unwinder Statistics".cyan().bold());
        println!("{}", separator.cyan().bold());

        println!("\n{}", "Frame Cache:".bold());
        println!(
            "  {} {}",
            "Total samples:".cyan(),
            format!("{}", stats.total_samples).magenta()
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
                "  {} {}",
                "Cache hits:".cyan(),
                format!("{}", fc_stats.hits).green()
            );
            println!(
                "  {} {}",
                "Partial hits:".cyan(),
                format!("{}", fc_stats.partial_hits).yellow()
            );
            println!(
                "  {} {}",
                "Cache misses:".cyan(),
                format!("{}", fc_stats.misses).red()
            );
            println!(
                "  {} {}",
                "Hit rate:".cyan(),
                format!("{hit_rate:.1}%").green()
            );
        } else {
            println!("  {} disabled", "Cache:".cyan());
        }

        println!("\n{}", "Memory:".bold());
        let bytes_mb = stats.memory_bytes_read as f64 / (1024.0 * 1024.0);
        println!(
            "  {} {} ({})",
            "Read operations:".cyan(),
            format!("{}", stats.memory_reads).magenta(),
            format!("{bytes_mb:.1} MB").yellow()
        );

        if show_error_stats {
            print_error_stats(stats, sample_count);
        }
    }
}

fn print_error_stats(stats: &chronon::UnwinderStats, sample_count: u64) {
    let separator = "=".repeat(STATS_HEADER_WIDTH + 1);
    println!("\n{}", separator.cyan().bold());
    println!("{}", "Failed Sample Statistics".cyan().bold());
    println!("{}", separator.cyan().bold());

    // Use sample_count (per-thread) as the denominator, not stats.total_samples
    // (per-iteration). The error_stats entries are recorded per-thread, so the
    // denominator must also be per-thread for consistent percentages.
    let formatter = ErrorStatsFormatter::new(&stats.error_stats, sample_count, sample_count);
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
    if line.starts_with("Overview:") || line.ends_with(':') && !line.contains('\u{25cf}') {
        println!("{}", line.bold());
    } else if line.contains('\u{25cf}') {
        print_error_entry(&line);
    } else if line.contains("Total samples:")
        || line.contains("Successful:")
        || line.contains("Failed samples:")
    {
        print_overview_line(&line);
    } else if line.contains("No failed samples") {
        println!("  {}", line.trim().green());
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
                Color::Green
            } else {
                Color::Yellow
            }
        } else if label.contains("Successful") {
            Color::Green
        } else {
            Color::Magenta
        };

        println!("  {} {}", format!("{label}:").cyan(), value.color(color));
    } else {
        println!("{line}");
    }
}

/// Parse a percentage from text like "name (XX.X%)" and return a color.
fn parse_percentage_color(text: &str) -> Color {
    let Some(pct_start) = text.find('(') else {
        return Color::Yellow;
    };
    let Some(pct_end) = text.find('%') else {
        return Color::Yellow;
    };
    match text[pct_start + 1..pct_end].trim().parse::<f64>() {
        Ok(pct) if pct > 50.0 => Color::Red,
        Ok(pct) if pct > 10.0 => Color::Yellow,
        Ok(_) => Color::Green,
        Err(_) => Color::Yellow,
    }
}

fn print_error_entry(line: &str) {
    if let Some(bullet_pos) = line.find('\u{25cf}') {
        let after_bullet = &line[bullet_pos + 3..];
        let pct_color = parse_percentage_color(after_bullet);

        let bar_start = after_bullet
            .find(['\u{2588}', '\u{2591}'])
            .unwrap_or(after_bullet.len());
        let (text_part, bar_part) = after_bullet.split_at(bar_start);

        print!("  {} {}", "\u{25cf}".cyan(), text_part.trim().cyan());

        for c in bar_part.chars() {
            if c == '\u{2588}' {
                print!("{}", format!("{c}").color(pct_color));
            } else {
                print!("{}", format!("{c}").bright_black());
            }
        }
        println!();
    } else {
        println!("{line}");
    }
}

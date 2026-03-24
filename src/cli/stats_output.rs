//! Shared CLI rendering for unwinder statistics.

use colored::{Color, Colorize};

use chronon::stats::ErrorStatsFormatter;

use super::unwinder::{InitUnwinder, InitializedAnyUnwinder};

const STATS_HEADER_WIDTH: usize = 60;
const SUCCESS_RATE_HIGH_THRESHOLD: f64 = 95.0;
const SUCCESS_RATE_MEDIUM_THRESHOLD: f64 = 80.0;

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

pub(crate) struct SamplingStatsSummary {
    title: &'static str,
    wall_time_secs: f64,
    total_attempts: u64,
    successful_count: u64,
    failed_count: u64,
    total_work_time_secs: f64,
    kind: SamplingStatsKind,
}

impl SamplingStatsSummary {
    pub(crate) fn benchmark(
        title: &'static str,
        wall_time_secs: f64,
        total_attempts: u64,
        successful_samples: u64,
        failed_samples: u64,
        total_work_time_secs: f64,
    ) -> Self {
        Self {
            title,
            wall_time_secs,
            total_attempts,
            successful_count: successful_samples,
            failed_count: failed_samples,
            total_work_time_secs,
            kind: SamplingStatsKind::Benchmark,
        }
    }

    pub(crate) fn profiling_run(
        title: &'static str,
        wall_time_secs: f64,
        total_attempts: u64,
        successful_attempts: u64,
        failed_attempts: u64,
        collected_samples: u64,
        total_work_time_secs: f64,
    ) -> Self {
        Self {
            title,
            wall_time_secs,
            total_attempts,
            successful_count: successful_attempts,
            failed_count: failed_attempts,
            total_work_time_secs,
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
                Some(("Collected samples:", collected_samples))
            }
        }
    }

    fn sample_count_for_rate(&self) -> u64 {
        match self.kind {
            SamplingStatsKind::Benchmark => self.successful_count,
            SamplingStatsKind::ProfilingRun { collected_samples } => collected_samples,
        }
    }

    fn success_rate(&self) -> f64 {
        if self.total_attempts > 0 {
            self.successful_count as f64 / self.total_attempts as f64 * 100.0
        } else {
            0.0
        }
    }

    fn average_call_time_us(&self) -> f64 {
        if self.total_attempts > 0 {
            self.total_work_time_secs / self.total_attempts as f64 * 1e6
        } else {
            0.0
        }
    }

    fn work_rate_hz(&self) -> f64 {
        if self.total_work_time_secs > 0.0 {
            self.total_attempts as f64 / self.total_work_time_secs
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

    fn work_efficiency(&self) -> f64 {
        if self.wall_time_secs > 0.0 {
            self.total_work_time_secs / self.wall_time_secs * 100.0
        } else {
            0.0
        }
    }
}

fn print_section_header(title: &str, color: Color) {
    let separator = "=".repeat(STATS_HEADER_WIDTH + 1);
    println!("\n{}", separator.color(color).bold());
    println!("{}", title.color(color).bold());
    println!("{}", separator.color(color).bold());
}

fn print_stat(label: &str, value: &str, color: Color) {
    println!("  {} {}", label.cyan(), value.color(color));
}

pub(crate) fn print_sampling_stats_summary(stats: &SamplingStatsSummary) {
    print_section_header(stats.title, Color::Green);

    println!("\n{}", "Basic Statistics:".cyan().bold());
    print_stat(
        "Wall time:",
        &format!("{:.3} seconds", stats.wall_time_secs),
        Color::Yellow,
    );
    print_stat(
        "Total attempts:",
        &format!("{}", stats.total_attempts),
        Color::Magenta,
    );
    print_stat(
        stats.success_label(),
        &format!("{}", stats.successful_count),
        Color::Green,
    );
    print_stat(
        stats.failure_label(),
        &format!("{}", stats.failed_count),
        Color::Red,
    );
    if let Some((label, value)) = stats.extra_basic_stat() {
        print_stat(label, &format!("{value}"), Color::Magenta);
    }

    let success_rate = stats.success_rate();
    println!(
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

    println!("\n{}", "Performance Metrics:".cyan().bold());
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
        "Sample rate:",
        &format!("{sample_rate_hz:.1} samples/sec"),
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
}

pub(crate) fn print_unwinder_stats_summary(unwinder: &InitializedAnyUnwinder) {
    let Ok(stats) = unwinder.get_stats() else {
        return;
    };

    print_section_header("Unwinder Statistics", Color::Cyan);

    println!("\n{}", "Frame Cache:".bold());
    print_stat(
        "Total samples:",
        &format!("{}", stats.total_samples),
        Color::Magenta,
    );

    if let Some(frame_cache) = unwinder.frame_cache() {
        let fc_stats = frame_cache.stats();
        let total_cache_attempts = fc_stats.hits + fc_stats.partial_hits + fc_stats.misses;
        let hit_rate = if total_cache_attempts > 0 {
            (fc_stats.hits as f64 / total_cache_attempts as f64) * 100.0
        } else {
            0.0
        };

        print_stat("Cache hits:", &format!("{}", fc_stats.hits), Color::Green);
        print_stat(
            "Partial hits:",
            &format!("{}", fc_stats.partial_hits),
            Color::Yellow,
        );
        print_stat("Cache misses:", &format!("{}", fc_stats.misses), Color::Red);
        print_stat("Hit rate:", &format!("{hit_rate:.1}%"), Color::Green);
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
}

pub(crate) fn print_failed_sample_stats(stats: &chronon::UnwinderStats, sample_count: u64) {
    print_section_header("Failed Sample Statistics", Color::Cyan);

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
    if line.starts_with("Overview:") || (line.ends_with(':') && !line.contains('\u{25cf}')) {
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
        let after_bullet = &line[bullet_pos + '\u{25cf}'.len_utf8()..];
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

#[cfg(test)]
mod tests {
    use super::SamplingStatsSummary;

    #[test]
    fn profiling_run_uses_attempt_success_rate() {
        let summary =
            SamplingStatsSummary::profiling_run("Profiling Statistics", 10.0, 10, 7, 3, 20, 5.0);

        assert_eq!(summary.success_label(), "Successful attempts:");
        assert_eq!(summary.failure_label(), "Failed attempts:");
        assert_eq!(summary.sample_count_for_rate(), 20);
        assert_eq!(summary.extra_basic_stat(), Some(("Collected samples:", 20)));
        assert_eq!(summary.success_rate(), 70.0);
    }

    #[test]
    fn benchmark_uses_collected_samples_for_rate() {
        let summary = SamplingStatsSummary::benchmark("Benchmark", 10.0, 10, 8, 2, 5.0);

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
            200,
            180,
            20,
            3600,
            0.5,
        );

        assert_eq!(summary.sample_rate_hz(), 1800.0);
    }

    #[test]
    fn profiling_run_still_reports_collected_samples_separately() {
        let summary = SamplingStatsSummary::profiling_run(
            "Profiling Statistics",
            2.0,
            200,
            180,
            20,
            3600,
            0.5,
        );

        assert_eq!(
            summary.extra_basic_stat(),
            Some(("Collected samples:", 3600))
        );
    }
}

//! Shared CLI rendering for unwinder statistics.

use colored::{Color, Colorize};

use chronon::stats::ErrorStatsFormatter;

use super::unwinder::{InitUnwinder, InitializedAnyUnwinder};

const STATS_HEADER_WIDTH: usize = 60;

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
            // Run collectors count per-thread samples, so use successful
            // sampling iterations here to keep the reported rate comparable
            // to the configured cadence and benchmark output.
            SamplingStatsKind::ProfilingRun { .. } => self.successful_count,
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

pub(crate) fn print_sampling_stats_summary(stats: &SamplingStatsSummary) {
    let separator = "=".repeat(STATS_HEADER_WIDTH + 1);
    println!("\n{}", separator.green().bold());
    println!("{}", stats.title.green().bold());
    println!("{}", separator.green().bold());

    println!("\n{}", "Basic Statistics:".cyan().bold());
    println!(
        "  {} {} seconds",
        "Wall time:".cyan(),
        format!("{:.3}", stats.wall_time_secs).yellow()
    );
    println!(
        "  {} {}",
        "Total attempts:".cyan(),
        format!("{}", stats.total_attempts).magenta()
    );
    println!(
        "  {} {}",
        stats.success_label().cyan(),
        format!("{}", stats.successful_count).green()
    );
    println!(
        "  {} {}",
        stats.failure_label().cyan(),
        format!("{}", stats.failed_count).red()
    );
    if let Some((label, value)) = stats.extra_basic_stat() {
        println!("  {} {}", label.cyan(), format!("{value}").magenta());
    }

    let success_rate = stats.success_rate();
    let success_color = if success_rate >= 95.0 {
        Color::Green
    } else if success_rate >= 80.0 {
        Color::Yellow
    } else {
        Color::Red
    };
    println!(
        "  {} {}",
        "Success rate:".cyan(),
        format!("{success_rate:.2}%").color(success_color).bold()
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
    println!(
        "  {} {} \u{b5}s",
        "Average call time:".cyan(),
        format!("{average_call_time_us:.2}").yellow()
    );
    println!(
        "  {} {} calls/sec",
        "Work rate:".cyan(),
        format!("{work_rate_hz:.1}").magenta()
    );
    println!(
        "  {} {} samples/sec",
        "Sample rate:".cyan(),
        format!("{sample_rate_hz:.1}").magenta()
    );
    println!(
        "  {} {} seconds",
        "Total work time:".cyan(),
        format!("{:.3}", stats.total_work_time_secs).yellow()
    );
    println!(
        "  {} {}",
        "Work efficiency:".cyan(),
        format!("{work_efficiency:.1}%").color(efficiency_color)
    );
}

pub(crate) fn print_unwinder_stats_summary(unwinder: &InitializedAnyUnwinder) {
    let Ok(stats) = unwinder.get_stats() else {
        return;
    };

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
}

pub(crate) fn print_failed_sample_stats(stats: &chronon::UnwinderStats, sample_count: u64) {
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

#[cfg(test)]
mod tests {
    use super::SamplingStatsSummary;

    #[test]
    fn profiling_run_uses_attempt_success_rate() {
        let summary =
            SamplingStatsSummary::profiling_run("Profiling Statistics", 10.0, 10, 7, 3, 20, 5.0);

        assert_eq!(summary.success_label(), "Successful attempts:");
        assert_eq!(summary.failure_label(), "Failed attempts:");
        assert_eq!(summary.sample_count_for_rate(), 7);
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
    fn profiling_run_sample_rate_uses_successful_attempts_not_collected_thread_samples() {
        let summary = SamplingStatsSummary::profiling_run(
            "Profiling Statistics",
            2.0,
            200,
            180,
            20,
            3600,
            0.5,
        );

        assert_eq!(summary.sample_rate_hz(), 90.0);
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

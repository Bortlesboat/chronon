//! Output generation and formatting.
//!
//! This module provides utilities for generating profiling output
//! including flamegraph SVG and collapsed format formatting.

pub mod formatting;

use std::collections::HashMap;
use std::fs::File;
use std::hash::BuildHasher;
use std::io;

pub const PROGRESS_INDICATOR_MASK: u64 = 0xFFF;

/// Format a sample rate for display (Hz, kHz, or MHz).
#[must_use]
pub fn format_sample_rate(rate: f64) -> String {
    if rate >= 1_000_000.0 {
        format!("{:.1} MHz", rate / 1_000_000.0)
    } else if rate >= 1_000.0 {
        format!("{:.1} kHz", rate / 1_000.0)
    } else {
        format!("{rate:.0} Hz")
    }
}

/// Write collapsed stack format to the output file and generate SVG.
///
/// # Errors
/// Returns an I/O error if writing the SVG file fails.
pub fn write_flamegraph_svg<S: BuildHasher>(
    stack_counts: &HashMap<String, u64, S>,
    output: &str,
    pid: i32,
    sample_count: u64,
) -> io::Result<()> {
    let mut collapsed_lines: Vec<String> = stack_counts
        .iter()
        .map(|(stack, count)| format!("{stack} {count}"))
        .collect();
    collapsed_lines.sort();

    let mut options = inferno::flamegraph::Options::default();
    options.title = format!("Python Flamegraph - PID {pid} ({sample_count} samples)");
    options.count_name = "samples".to_string();

    let mut output_file = File::create(output)?;

    let lines: Vec<&str> = collapsed_lines
        .iter()
        .map(std::string::String::as_str)
        .collect();
    inferno::flamegraph::from_lines(&mut options, lines, &mut output_file)
        .map_err(|e| io::Error::other(e.to_string()))?;

    Ok(())
}

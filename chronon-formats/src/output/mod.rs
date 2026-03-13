//! Output generation and formatting.
//!
//! This module provides utilities for generating profiling output
//! including flamegraph SVG and collapsed format formatting.

pub mod formatting;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::File;
use std::hash::BuildHasher;
use std::io;
use std::path::Path;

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

/// Generate a sequenced snapshot filename from a base output path.
///
/// Given `profile.svg` and sequence number 1, returns `profile.001.svg`.
/// Given `profile.bin` and sequence number 2, returns `profile.002.bin`.
#[must_use]
pub fn snapshot_filename(base: &str, sequence: u32) -> String {
    let path = Path::new(base);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(base);
    let ext = path.extension().and_then(|s| s.to_str());

    // Handle double extensions like `.gecko.json` or `.speedscope.json`.
    let stem_path = Path::new(stem);
    let (real_stem, inner_ext) = if let Some(inner) = stem_path.extension().and_then(|e| e.to_str())
    {
        let rs = stem_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(stem);
        (rs, Some(inner))
    } else {
        (stem, None)
    };

    // Build result directly to avoid intermediate String allocations.
    let mut out = String::with_capacity(base.len() + 8);
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = write!(out, "{}/", parent.display());
    }
    let _ = write!(out, "{real_stem}.{sequence:03}");
    if let Some(inner) = inner_ext {
        out.push('.');
        out.push_str(inner);
    }
    if let Some(e) = ext {
        out.push('.');
        out.push_str(e);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_filename_svg() {
        assert_eq!(snapshot_filename("profile.svg", 1), "profile.001.svg");
        assert_eq!(snapshot_filename("profile.svg", 12), "profile.012.svg");
    }

    #[test]
    fn snapshot_filename_bin() {
        assert_eq!(snapshot_filename("profile.bin", 3), "profile.003.bin");
    }

    #[test]
    fn snapshot_filename_gecko_json() {
        assert_eq!(
            snapshot_filename("profile.gecko.json", 1),
            "profile.001.gecko.json"
        );
    }

    #[test]
    fn snapshot_filename_with_dir() {
        assert_eq!(
            snapshot_filename("/tmp/profile.svg", 5),
            "/tmp/profile.005.svg"
        );
    }

    #[test]
    fn snapshot_filename_no_ext() {
        assert_eq!(snapshot_filename("profile", 1), "profile.001");
    }
}

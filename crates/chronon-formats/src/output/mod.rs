//! Output helpers for flamegraph rendering and snapshot file naming.
//!
//! The [`formatting`] submodule contains the low-level collapsed-stack
//! formatters used by the collectors.

pub mod formatting;

use std::fmt::Write as _;
use std::path::Path;
#[cfg(feature = "flamegraph")]
use std::{collections::HashMap, hash::BuildHasher, io};

#[cfg(feature = "flamegraph")]
use crate::collectors::output_fs::write_atomic;

/// Buffer size for the atomic SVG write.
#[cfg(feature = "flamegraph")]
const FLAMEGRAPH_IO_CAPACITY: usize = 256 * 1024;

/// Render lexically sorted collapsed stacks and atomically replace `output`.
///
/// # Errors
/// Returns an I/O error if writing the SVG file fails.
#[cfg(feature = "flamegraph")]
pub(crate) fn write_flamegraph_svg<S: BuildHasher>(
    stack_counts: &HashMap<String, u64, S>,
    output: &str,
    pid: i32,
    sample_count: u64,
    subtitle: Option<&str>,
) -> io::Result<()> {
    let mut collapsed_lines: Vec<String> = stack_counts
        .iter()
        .map(|(stack, count)| format!("{stack} {count}"))
        .collect();
    collapsed_lines.sort();

    let mut options = inferno::flamegraph::Options::default();
    options.title = format!("Python Flamegraph - PID {pid} ({sample_count} samples)");
    if let Some(subtitle) = subtitle {
        options.subtitle = Some(subtitle.to_string());
    }
    options.count_name = "samples".to_string();

    write_atomic(
        Path::new(output),
        "flamegraph.tmp",
        FLAMEGRAPH_IO_CAPACITY,
        |writer| {
            inferno::flamegraph::from_lines(
                &mut options,
                collapsed_lines.iter().map(String::as_str),
                writer,
            )
            .map_err(io::Error::other)
        },
    )
}

/// Generate a sequenced snapshot filename from a base output path.
///
/// Given `profile.svg` and sequence number 1, returns `profile.001.svg`.
/// Given `profile.bin` and sequence number 2, returns `profile.002.bin`.
/// Given `run.chronon` and sequence number 3, returns `run.003.chronon`.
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

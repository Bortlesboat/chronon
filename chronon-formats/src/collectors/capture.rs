//! Self-describing capture context, shared across all output formats.
//!
//! A profile records not just stacks but the who/where/when of the run that
//! produced it: capture host, user, pid, command line, and arbitrary labels.
//! This makes an archived profile self-describing instead of anonymous.
//!
//! This module holds only the format-agnostic data model. The binary format
//! persists it (see
//! [`binary_format::metadata`](super::binary_format::metadata) for the wire
//! codec) and the JSON collectors render it, but the type belongs to no single
//! format.

/// Per-process capture context.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcessCaptureInfo {
    /// OS process ID this context describes.
    pub pid: u32,
    /// Host the process ran on.
    pub host: Option<String>,
    /// User the process ran as.
    pub user: Option<String>,
    /// Full command line of the process.
    pub command_line: Option<String>,
    /// Human-friendly display name (usually the executable basename).
    pub name: Option<String>,
    /// Arbitrary key/value labels attached to this process.
    pub labels: Vec<(String, String)>,
}

/// Self-describing capture context for a profile.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CaptureMetadata {
    /// Version of Chronon that produced the profile.
    pub profiler_version: Option<String>,
    /// Per-process capture context.
    pub processes: Vec<ProcessCaptureInfo>,
}

impl CaptureMetadata {
    /// Return whether there is nothing worth persisting.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.profiler_version.is_none() && self.processes.is_empty()
    }
}

/// Collapse duplicate label keys, keeping the last value for each key.
#[must_use]
pub fn normalize_labels(labels: Vec<(String, String)>) -> Vec<(String, String)> {
    labels
        .into_iter()
        .collect::<std::collections::BTreeMap<_, _>>()
        .into_iter()
        .collect()
}

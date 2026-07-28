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

use rustc_hash::FxHashMap;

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

#[derive(Default)]
pub(crate) struct ProcessNames(FxHashMap<i32, String>);

fn normalized_process_name(process: &ProcessCaptureInfo) -> Option<(i32, &str)> {
    let pid = i32::try_from(process.pid).ok()?;
    let name = process.name.as_deref()?.trim();
    (!name.is_empty()).then_some((pid, name))
}

impl ProcessNames {
    pub(crate) fn get(&self, pid: i32) -> Option<&str> {
        self.0.get(&pid).map(String::as_str)
    }
}

impl CaptureMetadata {
    /// Return whether there is nothing worth persisting.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.profiler_version.is_none() && self.processes.is_empty()
    }

    /// Look up a process's display name, or `None` if unknown.
    #[must_use]
    pub fn process_name(&self, pid: i32) -> Option<&str> {
        let target = u32::try_from(pid).ok()?;
        self.processes
            .iter()
            .filter(|process| process.pid == target)
            .filter_map(|process| {
                let trimmed = process.name.as_deref()?.trim();
                (!trimmed.is_empty()).then_some(trimmed)
            })
            .next_back()
    }

    pub(crate) fn process_names(&self) -> ProcessNames {
        let mut names = FxHashMap::default();
        for process in &self.processes {
            if let Some((pid, name)) = normalized_process_name(process) {
                names.insert(pid, name.to_string());
            }
        }
        ProcessNames(names)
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

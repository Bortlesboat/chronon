//! Capture metadata shared by all output formats.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;

use rustc_hash::FxHashMap;

use super::json::{write_escaped_json, Separator};

/// Per-process capture context.
#[derive(Clone, Debug, Default, PartialEq)]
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
    /// Key/value labels attached to this process.
    pub labels: BTreeMap<String, String>,
}

/// Self-describing capture context for a profile.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CaptureMetadata {
    /// Version of Chronon that produced the profile.
    pub profiler_version: Option<String>,
    /// Per-process capture context.
    pub processes: Vec<ProcessCaptureInfo>,
}

fn process_name(pid: i32) -> Option<String> {
    let executable = chronon_process::executable_path(pid).ok().flatten()?;
    let executable = executable.to_string_lossy();
    let displayed = Path::new(executable.as_ref())
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or(executable.as_ref());
    Some(
        displayed
            .strip_suffix(" (deleted)")
            .unwrap_or(displayed)
            .to_owned(),
    )
}

/// Build capture metadata for a live process.
#[must_use]
pub fn capture_metadata_for_process(
    pid: i32,
    labels: BTreeMap<String, String>,
) -> Option<CaptureMetadata> {
    let pid_value = u32::try_from(pid).ok()?;
    Some(CaptureMetadata {
        profiler_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        processes: vec![ProcessCaptureInfo {
            pid: pid_value,
            host: Some(super::current_host()),
            user: chronon_process::process_owner(pid),
            command_line: chronon_process::command_line(pid),
            name: process_name(pid),
            labels,
        }],
    })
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
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.profiler_version.is_none() && self.processes.is_empty()
    }

    #[must_use]
    pub fn process_name(&self, pid: i32) -> Option<&str> {
        self.processes.iter().rev().find_map(|process| {
            let (process_pid, name) = normalized_process_name(process)?;
            (process_pid == pid).then_some(name)
        })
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

fn write_labels_json(
    writer: &mut impl Write,
    labels: &std::collections::BTreeMap<String, String>,
) -> io::Result<()> {
    writer.write_all(b"{")?;
    let mut separator = Separator::default();
    for (key, value) in labels {
        separator.next(writer)?;
        writer.write_all(b"\"")?;
        write_escaped_json(writer, key)?;
        writer.write_all(b"\":\"")?;
        write_escaped_json(writer, value)?;
        writer.write_all(b"\"")?;
    }
    writer.write_all(b"}")
}

fn write_optional_string_field(
    writer: &mut impl Write,
    name: &str,
    value: Option<&str>,
) -> io::Result<()> {
    if let Some(value) = value {
        write!(writer, r#","{name}":""#)?;
        write_escaped_json(writer, value)?;
        writer.write_all(b"\"")?;
    }
    Ok(())
}

/// Write capture metadata as a JSON object value.
pub(crate) fn write_capture_metadata_json(
    writer: &mut impl Write,
    metadata: &CaptureMetadata,
) -> io::Result<()> {
    writer.write_all(b"{")?;
    if let Some(version) = &metadata.profiler_version {
        write!(writer, r#""profilerVersion":""#)?;
        write_escaped_json(writer, version)?;
        writer.write_all(br#"","#)?;
    }

    writer.write_all(br#""processes":["#)?;
    let mut separator = Separator::default();
    for process in &metadata.processes {
        separator.next(writer)?;
        write!(writer, r#"{{"pid":{}"#, process.pid)?;
        write_optional_string_field(writer, "host", process.host.as_deref())?;
        write_optional_string_field(writer, "user", process.user.as_deref())?;
        write_optional_string_field(writer, "commandLine", process.command_line.as_deref())?;
        write_optional_string_field(writer, "name", process.name.as_deref())?;
        if !process.labels.is_empty() {
            writer.write_all(br#","labels":"#)?;
            write_labels_json(writer, &process.labels)?;
        }
        writer.write_all(b"}")?;
    }
    writer.write_all(b"]}")
}

#[cfg(test)]
pub(crate) fn sample_capture_metadata() -> CaptureMetadata {
    CaptureMetadata {
        profiler_version: Some("9.9.9".to_string()),
        processes: vec![ProcessCaptureInfo {
            pid: 42,
            host: Some("host-a".to_string()),
            user: Some("alice".to_string()),
            command_line: Some("python3 train.py".to_string()),
            name: Some("python3".to_string()),
            labels: BTreeMap::from([("rank".to_string(), "0".to_string())]),
        }],
    }
}

#[cfg(test)]
pub(crate) fn sample_capture_metadata_json() -> serde_json::Value {
    serde_json::json!({
        "profilerVersion": "9.9.9",
        "processes": [{
            "pid": 42,
            "host": "host-a",
            "user": "alice",
            "commandLine": "python3 train.py",
            "name": "python3",
            "labels": {"rank": "0"}
        }]
    })
}

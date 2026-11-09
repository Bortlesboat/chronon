//! Capture metadata shared by all output formats.

use std::collections::BTreeMap;
use std::io::{self, Write};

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
    /// Last observed OS name for each native thread ID.
    pub thread_names: BTreeMap<u64, String>,
}

/// Self-describing capture context for a profile.
#[derive(Clone, Debug, Default, PartialEq)]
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

impl ProcessCaptureInfo {
    fn sample_interval_ns(&self) -> Option<f64> {
        let interval = self
            .labels
            .get("chronon.sample_interval_ns")?
            .parse::<f64>()
            .ok()?;
        (interval > 0.0 && interval <= u64::MAX as f64).then_some(interval)
    }
}

impl CaptureMetadata {
    /// Keep each process's interval separate when captures are merged.
    pub(crate) fn process_intervals_ns(&self) -> FxHashMap<i32, f64> {
        self.processes
            .iter()
            .filter_map(|process| {
                Some((
                    i32::try_from(process.pid).ok()?,
                    process.sample_interval_ns()?,
                ))
            })
            .collect()
    }

    /// Scale measured intervals for retained samples during downsampling.
    pub fn scale_sample_intervals(&mut self, stride: usize) {
        if stride == 1 {
            return;
        }
        for process in &mut self.processes {
            if let Some(interval) = process.sample_interval_ns() {
                process.labels.insert(
                    "chronon.sample_interval_ns".into(),
                    (interval * stride as f64).min(u64::MAX as f64).to_string(),
                );
            }
        }
    }

    /// Average capture interval, independent of the requested rate.
    pub fn sample_interval_ns(&self) -> Option<f64> {
        self.processes
            .iter()
            .find_map(ProcessCaptureInfo::sample_interval_ns)
    }

    /// Store timing in existing process metadata so older readers can ignore it.
    pub fn set_sample_interval_ns(&mut self, interval: f64) {
        if interval.is_finite() && interval > 0.0 {
            if let Some(process) = self.processes.first_mut() {
                process
                    .labels
                    .insert("chronon.sample_interval_ns".into(), interval.to_string());
            }
        }
    }

    /// Describe a capture of one process by this version of Chronon.
    #[must_use]
    pub fn for_process(process: ProcessCaptureInfo) -> Self {
        Self {
            profiler_version: Some(env!("CARGO_PKG_VERSION").to_string()),
            processes: vec![process],
        }
    }

    /// Record the last observed OS name without changing thread identity.
    pub fn set_thread_name(&mut self, pid: i32, tid: u64, name: &str) {
        if tid == 0 {
            return;
        }
        let Ok(pid) = u32::try_from(pid) else { return };
        let index = match self
            .processes
            .iter()
            .rposition(|process| process.pid == pid)
        {
            Some(index) => index,
            None => {
                self.processes.push(ProcessCaptureInfo {
                    pid,
                    ..Default::default()
                });
                self.processes.len() - 1
            }
        };
        self.processes[index]
            .thread_names
            .insert(tid, name.to_owned());
    }

    /// Return the latest recorded OS name, or `None` if it is empty.
    #[must_use]
    pub fn thread_name(&self, pid: i32, tid: u64) -> Option<&str> {
        let pid = u32::try_from(pid).ok()?;
        self.processes
            .iter()
            .rev()
            .filter(|process| process.pid == pid)
            .find_map(|process| process.thread_names.get(&tid))
            .map(String::as_str)
            .filter(|name| !name.is_empty())
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.profiler_version.is_none() && self.processes.is_empty()
    }

    #[must_use]
    /// Return the last nonempty name recorded for `pid`.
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
///
/// Field names use lower camel case. Optional strings and empty label maps are
/// omitted. Processes keep input order, and labels use `BTreeMap` key order.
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
        if !process.thread_names.is_empty() {
            writer.write_all(br#","threadNames":{"#)?;
            let mut names = Separator::default();
            for (tid, name) in &process.thread_names {
                names.next(writer)?;
                write!(writer, "\"{tid}\":\"")?;
                write_escaped_json(writer, name)?;
                writer.write_all(b"\"")?;
            }
            writer.write_all(b"}")?;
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
            thread_names: BTreeMap::new(),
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

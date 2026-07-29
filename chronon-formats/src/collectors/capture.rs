//! Capture metadata shared by all output formats.

use std::collections::BTreeMap;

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
    /// Key/value labels attached to this process.
    pub labels: BTreeMap<String, String>,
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

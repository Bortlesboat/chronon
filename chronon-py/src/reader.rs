//! Python bindings for binary profile format reader.

use pyo3::exceptions::PyIOError;
use pyo3::prelude::*;
use pyo3::types::PyDict;
use std::collections::HashMap;
use std::hash::Hash;
use std::path::PathBuf;

use chronon_formats::collectors::binary_format::LendingIterator;

use crate::error::binary_err_to_py;

const SAMPLE_HAS_GIL: u8 = 1 << 0;
const SAMPLE_ON_CPU: u8 = 1 << 1;
const SAMPLE_CPU_UNKNOWN: u8 = 1 << 2;
const SAMPLE_GIL_REQUESTED: u8 = 1 << 3;
const SAMPLE_HAS_EXCEPTION: u8 = 1 << 4;
const SAMPLE_IN_GC: u8 = 1 << 5;

/// Helper trait to convert aggregation keys to Python objects.
trait ToPyKey {
    fn set_in_dict(&self, dict: &Bound<'_, PyDict>, value: u64) -> PyResult<()>;
}

impl ToPyKey for (String, i32) {
    fn set_in_dict(&self, dict: &Bound<'_, PyDict>, value: u64) -> PyResult<()> {
        dict.set_item((&self.0, self.1), value)
    }
}

impl ToPyKey for (String, String, i32) {
    fn set_in_dict(&self, dict: &Bound<'_, PyDict>, value: u64) -> PyResult<()> {
        dict.set_item((&self.0, &self.1, self.2), value)
    }
}

impl ToPyKey for (String, i32, i32) {
    fn set_in_dict(&self, dict: &Bound<'_, PyDict>, value: u64) -> PyResult<()> {
        dict.set_item((&self.0, self.1, self.2), value)
    }
}

/// Aggregate frame data into a Python dictionary.
fn aggregate_frames<K, F>(
    samples: &[Sample],
    py: Python<'_>,
    self_only: bool,
    value_per_sample: u64,
    key_fn: F,
) -> PyResult<Py<PyAny>>
where
    K: Eq + Hash + ToPyKey,
    F: Fn(&Frame) -> Option<K>,
{
    let mut map: HashMap<K, u64> = HashMap::new();

    for sample in samples {
        let frames = if self_only {
            &sample.frames_data[..sample.frames_data.len().min(1)]
        } else {
            &sample.frames_data[..]
        };

        for frame in frames {
            if let Some(key) = key_fn(frame) {
                *map.entry(key).or_insert(0) += value_per_sample;
            }
        }
    }

    let result = PyDict::new(py);
    for (key, val) in map {
        key.set_in_dict(&result, val)?;
    }
    Ok(result.into())
}

/// A resolved stack frame.
#[pyclass]
#[derive(Clone)]
pub struct Frame {
    #[pyo3(get)]
    pub file: String,
    #[pyo3(get)]
    pub function: String,
    #[pyo3(get)]
    pub line: i32,
    #[pyo3(get)]
    pub end_line: Option<i32>,
    #[pyo3(get)]
    pub column: Option<i32>,
    #[pyo3(get)]
    pub end_column: Option<i32>,
    #[pyo3(get)]
    pub opcode: Option<u8>,
}

#[pymethods]
impl Frame {
    fn __repr__(&self) -> String {
        match self.opcode {
            Some(op) => format!(
                "Frame({} at {}:{} op={})",
                self.function, self.file, self.line, op
            ),
            None => format!("Frame({} at {}:{})", self.function, self.file, self.line),
        }
    }

    fn __str__(&self) -> String {
        format!("{} ({}:{})", self.function, self.file, self.line)
    }
}

/// A single profile sample.
#[pyclass]
#[derive(Clone)]
pub struct Sample {
    #[pyo3(get)]
    pub thread_id: u64,
    #[pyo3(get)]
    pub timestamp_us: u64,
    status_bits: u8,
    frames_data: Vec<Frame>,
}

#[pymethods]
impl Sample {
    #[inline]
    #[must_use]
    fn status_flag(&self, bit: u8) -> bool {
        (self.status_bits & bit) != 0
    }

    /// Get the stack frames (innermost first).
    #[getter]
    fn frames(&self) -> Vec<Frame> {
        self.frames_data.clone()
    }

    #[getter]
    fn has_gil(&self) -> bool {
        self.status_flag(SAMPLE_HAS_GIL)
    }

    #[getter]
    fn on_cpu(&self) -> bool {
        self.status_flag(SAMPLE_ON_CPU)
    }

    #[getter]
    fn cpu_unknown(&self) -> bool {
        self.status_flag(SAMPLE_CPU_UNKNOWN)
    }

    #[getter]
    fn gil_requested(&self) -> bool {
        self.status_flag(SAMPLE_GIL_REQUESTED)
    }

    #[getter]
    fn has_exception(&self) -> bool {
        self.status_flag(SAMPLE_HAS_EXCEPTION)
    }

    #[getter]
    fn in_gc(&self) -> bool {
        self.status_flag(SAMPLE_IN_GC)
    }

    fn __repr__(&self) -> String {
        format!(
            "Sample(thread={}, frames={}, has_gil={}, on_cpu={}, cpu_unknown={}, gil_requested={}, has_exception={}, in_gc={})",
            self.thread_id,
            self.frames_data.len(),
            self.has_gil(),
            self.on_cpu(),
            self.cpu_unknown(),
            self.gil_requested(),
            self.has_exception(),
            self.in_gc()
        )
    }

    fn __len__(&self) -> usize {
        self.frames_data.len()
    }
}

/// Complete profile with all samples.
#[pyclass]
pub struct Profile {
    #[pyo3(get)]
    pub python_version: (u8, u8, u8),
    #[pyo3(get)]
    pub start_timestamp_us: u64,
    #[pyo3(get)]
    pub sample_interval_us: u64,
    #[pyo3(get)]
    pub sample_count: usize,
    samples_data: Vec<Sample>,
}

#[pymethods]
impl Profile {
    /// Get all samples.
    fn samples(&self) -> Vec<Sample> {
        self.samples_data.clone()
    }

    /// Get aggregated cumulative time per (file, line) as a dictionary.
    ///
    /// Cumulative time counts ALL frames in the stack - if a function appears
    /// anywhere in the call stack when a sample is taken, it gets counted.
    ///
    /// Returns a dict mapping (file, line) tuples to total time in microseconds.
    fn line_times(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        aggregate_frames(
            &self.samples_data,
            py,
            false,
            self.sample_interval_us,
            |frame| Some((frame.file.clone(), frame.line)),
        )
    }

    /// Get aggregated self time per (file, line) as a dictionary.
    ///
    /// Self time counts ONLY the top frame (leaf) of each sample - this represents
    /// time spent directly executing code in that location, not waiting for callees.
    ///
    /// Returns a dict mapping (file, line) tuples to self time in microseconds.
    fn line_self_times(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        aggregate_frames(
            &self.samples_data,
            py,
            true,
            self.sample_interval_us,
            |frame| Some((frame.file.clone(), frame.line)),
        )
    }

    /// Get aggregated time per function as a dictionary.
    ///
    /// Returns a dict mapping (file, function, line) tuples to total time in microseconds.
    fn function_times(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        aggregate_frames(
            &self.samples_data,
            py,
            false,
            self.sample_interval_us,
            |frame| Some((frame.file.clone(), frame.function.clone(), frame.line)),
        )
    }

    /// Get total profiling duration in microseconds.
    fn total_duration_us(&self) -> u64 {
        self.sample_count as u64 * self.sample_interval_us
    }

    /// Get aggregated opcode counts per (file, line, opcode).
    ///
    /// Returns a dict mapping (file, line, opcode) tuples to count.
    /// Only includes frames where opcode was captured.
    fn opcode_counts(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        aggregate_frames(&self.samples_data, py, false, 1, |frame| {
            frame
                .opcode
                .map(|op| (frame.file.clone(), frame.line, i32::from(op)))
        })
    }

    /// Get aggregated self opcode counts (leaf frames only).
    ///
    /// Returns a dict mapping (file, line, opcode) tuples to count.
    fn opcode_self_counts(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        aggregate_frames(&self.samples_data, py, true, 1, |frame| {
            frame
                .opcode
                .map(|op| (frame.file.clone(), frame.line, i32::from(op)))
        })
    }

    /// Check if this profile has opcode data.
    fn has_opcodes(&self) -> bool {
        self.samples_data
            .iter()
            .any(|s| s.frames_data.iter().any(|f| f.opcode.is_some()))
    }

    /// Get runtime statistics in a single pass.
    ///
    /// Returns a dict with:
    ///     - `total_samples`: Total number of samples
    ///     - `gil_held`: Number of samples where thread held GIL
    ///     - `gil_requested`: Number of samples where thread was waiting for GIL
    ///     - `on_cpu`: Number of samples where thread was on CPU
    ///     - `cpu_unknown`: Number of samples where CPU state is unknown
    ///     - `has_exception`: Number of samples with active exception
    ///     - `gc_samples`: Number of samples in GC
    fn runtime_stats(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let mut total = 0u64;
        let mut gil_held = 0u64;
        let mut gil_requested = 0u64;
        let mut on_cpu = 0u64;
        let mut cpu_unknown = 0u64;
        let mut has_exception = 0u64;
        let mut gc_samples = 0u64;

        for sample in &self.samples_data {
            total += 1;
            if sample.has_gil() {
                gil_held += 1;
            }
            if sample.gil_requested() {
                gil_requested += 1;
            }
            if sample.on_cpu() {
                on_cpu += 1;
            }
            if sample.cpu_unknown() {
                cpu_unknown += 1;
            }
            if sample.has_exception() {
                has_exception += 1;
            }
            if sample.in_gc() {
                gc_samples += 1;
            }
        }

        let dict = PyDict::new(py);
        dict.set_item("total_samples", total)?;
        dict.set_item("gil_held", gil_held)?;
        dict.set_item("gil_requested", gil_requested)?;
        dict.set_item("on_cpu", on_cpu)?;
        dict.set_item("cpu_unknown", cpu_unknown)?;
        dict.set_item("has_exception", has_exception)?;
        dict.set_item("gc_samples", gc_samples)?;
        Ok(dict.into())
    }

    /// Generate collapsed stack format for flamegraph in a single pass.
    ///
    /// Returns a dict mapping stack strings to sample counts.
    /// Format: "func1 (file1:line1);func2 (file2:line2)" -> count
    fn collapsed_stacks(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let mut stacks: HashMap<String, u64> = HashMap::new();

        for sample in &self.samples_data {
            if sample.frames_data.is_empty() {
                continue;
            }

            let mut stack_parts = Vec::with_capacity(sample.frames_data.len());
            for frame in sample.frames_data.iter().rev() {
                let func_name = if frame.function.starts_with('<') && frame.function.ends_with('>')
                {
                    &frame.function[1..frame.function.len() - 1]
                } else {
                    &frame.function
                };
                let file_basename = frame.file.rsplit('/').next().unwrap_or(&frame.file);
                stack_parts.push(format!("{} ({}:{})", func_name, file_basename, frame.line));
            }

            let stack_str = stack_parts.join(";");
            *stacks.entry(stack_str).or_insert(0) += 1;
        }

        let dict = PyDict::new(py);
        for (stack, count) in stacks {
            dict.set_item(stack, count)?;
        }
        Ok(dict.into())
    }

    /// Get opcode positions for leaf frames matching a source file.
    ///
    /// Returns a dict: line -> {opcode: {"count": int, "positions": {(col, `end_col)`: count}}}
    /// Only includes leaf frames (self time).
    #[pyo3(signature = (source_file, match_basename=true))]
    fn opcode_positions(
        &self,
        py: Python<'_>,
        source_file: &str,
        match_basename: bool,
    ) -> PyResult<Py<PyAny>> {
        let line_opcodes = self.collect_opcode_stats(source_file, match_basename);
        Self::opcode_stats_to_py(py, line_opcodes)
    }

    fn __repr__(&self) -> String {
        format!(
            "Profile(python={}.{}.{}, samples={}, interval={}us)",
            self.python_version.0,
            self.python_version.1,
            self.python_version.2,
            self.sample_count,
            self.sample_interval_us
        )
    }

    fn __len__(&self) -> usize {
        self.sample_count
    }
}

/// Opcode statistics: line -> opcode -> (`total_count`, `position_counts`).
type OpcodeStats = HashMap<i32, HashMap<u8, (u64, HashMap<(i32, i32), u64>)>>;

impl Profile {
    /// Collect per-line opcode hit counts from leaf frames matching a source file.
    fn collect_opcode_stats(&self, source_file: &str, match_basename: bool) -> OpcodeStats {
        let target_basename = source_file.rsplit('/').next().unwrap_or(source_file);
        let mut stats: OpcodeStats = HashMap::new();

        for sample in &self.samples_data {
            let Some(frame) = sample.frames_data.first() else {
                continue;
            };
            if !frame_matches_source(frame, source_file, target_basename, match_basename) {
                continue;
            }
            let Some(opcode) = frame.opcode else {
                continue;
            };
            if frame.line <= 0 {
                continue;
            }

            let entry = stats
                .entry(frame.line)
                .or_default()
                .entry(opcode)
                .or_insert((0, HashMap::new()));
            entry.0 += 1;

            if let (Some(col), Some(end_col)) = (frame.column, frame.end_column) {
                *entry.1.entry((col, end_col)).or_insert(0) += 1;
            }
        }

        stats
    }

    /// Convert opcode statistics to a nested Python dictionary.
    fn opcode_stats_to_py(py: Python<'_>, stats: OpcodeStats) -> PyResult<Py<PyAny>> {
        let result = PyDict::new(py);
        for (line, opcode_map) in stats {
            let opcode_dict = PyDict::new(py);
            for (opcode, (count, positions)) in opcode_map {
                let pos_dict = PyDict::new(py);
                for ((col, end_col), pos_count) in positions {
                    pos_dict.set_item(format!("{col},{end_col}"), pos_count)?;
                }
                let entry_dict = PyDict::new(py);
                entry_dict.set_item("count", count)?;
                entry_dict.set_item("positions", pos_dict)?;
                opcode_dict.set_item(opcode, entry_dict)?;
            }
            result.set_item(line, opcode_dict)?;
        }
        Ok(result.into())
    }
}

fn frame_matches_source(
    frame: &Frame,
    source_file: &str,
    target_basename: &str,
    match_basename: bool,
) -> bool {
    if match_basename {
        let frame_basename = frame.file.rsplit('/').next().unwrap_or(&frame.file);
        frame_basename == target_basename
    } else {
        frame.file == source_file
    }
}

#[inline]
#[must_use]
fn opt_pos(val: i32) -> Option<i32> {
    if val < 0 {
        None
    } else {
        Some(val)
    }
}

#[inline]
#[must_use]
fn status_bits(flags: chronon_formats::collectors::binary_format::StatusFlags) -> u8 {
    let mut bits = 0u8;
    if flags.contains(chronon_formats::collectors::binary_format::StatusFlags::HAS_GIL) {
        bits |= SAMPLE_HAS_GIL;
    }
    if flags.contains(chronon_formats::collectors::binary_format::StatusFlags::ON_CPU) {
        bits |= SAMPLE_ON_CPU;
    }
    if flags.contains(chronon_formats::collectors::binary_format::StatusFlags::UNKNOWN) {
        bits |= SAMPLE_CPU_UNKNOWN;
    }
    if flags.contains(chronon_formats::collectors::binary_format::StatusFlags::GIL_REQUESTED) {
        bits |= SAMPLE_GIL_REQUESTED;
    }
    if flags.contains(chronon_formats::collectors::binary_format::StatusFlags::HAS_EXCEPTION) {
        bits |= SAMPLE_HAS_EXCEPTION;
    }
    if flags.contains(chronon_formats::collectors::binary_format::StatusFlags::IN_GC) {
        bits |= SAMPLE_IN_GC;
    }
    bits
}

/// Read a profile from a binary file.
///
/// Args:
///     path: Path to the binary profile file.
///
/// Returns:
///     Profile object with all samples and metadata.
///
/// Raises:
///     `IOError`: If the file cannot be read or is invalid.
#[pyfunction]
pub fn read_profile(path: PathBuf) -> PyResult<Profile> {
    let reader = chronon_formats::collectors::binary_format::ProfileReader::open(path)
        .map_err(|e| binary_err_to_py(&e))?;

    let mut samples_data = Vec::new();
    let mut cursor = reader.samples();
    while let Some(result) = cursor.next() {
        let s = result.map_err(|e| binary_err_to_py(&e))?;
        let mut frames_data = Vec::with_capacity(s.frames.len());
        for &idx in s.frames {
            let frame = reader.get_frame(idx).ok_or_else(|| {
                PyIOError::new_err(format!(
                    "Invalid frame index {idx} in sample for thread {}",
                    s.thread_id
                ))
            })?;
            frames_data.push(Frame {
                file: reader
                    .get_string(frame.file_name_idx)
                    .unwrap_or("<?>")
                    .to_owned(),
                function: reader
                    .get_string(frame.func_name_idx)
                    .unwrap_or("<?>")
                    .to_owned(),
                line: frame.lineno,
                end_line: opt_pos(frame.end_lineno),
                column: opt_pos(frame.column),
                end_column: opt_pos(frame.end_column),
                opcode: frame.opcode,
            });
        }
        samples_data.push(Sample {
            thread_id: s.thread_id,
            timestamp_us: s.timestamp_us,
            status_bits: status_bits(s.status),
            frames_data,
        });
    }

    Ok(Profile {
        python_version: reader.python_version(),
        start_timestamp_us: reader.start_timestamp(),
        sample_interval_us: reader.sample_interval(),
        sample_count: samples_data.len(),
        samples_data,
    })
}

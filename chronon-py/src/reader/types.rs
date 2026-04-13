use super::common::{normalize_index, opt_pos, SharedProfileData};
use crate::error::binary_err_to_py;
use crate::profiler_types::impl_thread_flag_getters;
use crate::thread_flags::ThreadFlags;
use chronon_formats::collectors::binary_format::{LendingIterator, ProfileSample, SampleCursor};
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

#[pyclass(module = "chronon.types", frozen, eq, hash)]
#[derive(Clone)]
/// A single frame from a stored sample.
pub struct Frame {
    pub(super) shared: Arc<SharedProfileData>,
    pub(super) file_idx: u32,
    pub(super) function_idx: u32,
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

impl Frame {
    fn resolved_file(&self) -> &str {
        self.shared
            .reader
            .get_string(self.file_idx)
            .unwrap_or("<invalid-file>")
    }

    fn resolved_function(&self) -> &str {
        self.shared
            .reader
            .get_string(self.function_idx)
            .unwrap_or("<invalid-function>")
    }
}

impl PartialEq for Frame {
    fn eq(&self, other: &Self) -> bool {
        self.resolved_file() == other.resolved_file()
            && self.resolved_function() == other.resolved_function()
            && self.line == other.line
            && self.end_line == other.end_line
            && self.column == other.column
            && self.end_column == other.end_column
            && self.opcode == other.opcode
    }
}

impl Eq for Frame {}

impl Hash for Frame {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.resolved_file().hash(state);
        self.resolved_function().hash(state);
        self.line.hash(state);
        self.end_line.hash(state);
        self.column.hash(state);
        self.end_column.hash(state);
        self.opcode.hash(state);
    }
}

#[pymethods]
impl Frame {
    #[getter]
    fn file(&self) -> &str {
        self.resolved_file()
    }

    #[getter]
    fn function(&self) -> &str {
        self.resolved_function()
    }

    fn __repr__(&self) -> String {
        match self.opcode {
            Some(op) => format!(
                "Frame({} at {}:{} op={})",
                self.resolved_function(),
                self.resolved_file(),
                self.line,
                op
            ),
            None => format!(
                "Frame({} at {}:{})",
                self.resolved_function(),
                self.resolved_file(),
                self.line
            ),
        }
    }

    fn __str__(&self) -> String {
        format!(
            "{} ({}:{})",
            self.resolved_function(),
            self.resolved_file(),
            self.line
        )
    }
}

#[pyclass(module = "chronon.types", frozen, eq)]
#[derive(Clone)]
/// A single stored thread sample from a binary profile.
pub struct Sample {
    pub(super) shared: Arc<SharedProfileData>,
    pub(super) sample: ProfileSample,
    pub(super) flags: ThreadFlags,
}

impl PartialEq for Sample {
    fn eq(&self, other: &Self) -> bool {
        self.sample == other.sample && self.flags == other.flags
    }
}

impl Eq for Sample {}

impl Sample {
    fn resolve_frame(&self, frame_idx: u32) -> PyResult<Frame> {
        let frame =
            self.shared.reader.get_frame(frame_idx).ok_or_else(|| {
                PyRuntimeError::new_err(format!("Invalid frame index {frame_idx}"))
            })?;

        Ok(Frame {
            shared: Arc::clone(&self.shared),
            file_idx: frame.file_name_idx,
            function_idx: frame.func_name_idx,
            line: frame.position.lineno,
            end_line: opt_pos(frame.position.end_lineno),
            column: opt_pos(frame.position.column),
            end_column: opt_pos(frame.position.end_column),
            opcode: frame.position.opcode,
        })
    }
}

impl_thread_flag_getters!(Sample);

#[pymethods]
impl Sample {
    #[getter]
    fn thread_id(&self) -> u64 {
        self.sample.thread_id
    }

    #[getter]
    fn timestamp_us(&self) -> u64 {
        self.sample.timestamp_us
    }

    fn __iter__(&self) -> FrameIter {
        FrameIter {
            sample: self.clone(),
            index: 0,
        }
    }

    fn __len__(&self) -> usize {
        self.sample.frames.len()
    }

    fn __getitem__(&self, index: isize) -> PyResult<Frame> {
        let len = self.sample.frames.len();
        let idx = normalize_index(index, len)?;
        self.resolve_frame(self.sample.frames[idx])
    }

    fn __repr__(&self) -> String {
        format!(
            "Sample(thread={}, frames={}, {})",
            self.sample.thread_id,
            self.sample.frames.len(),
            self.flags.repr_fields()
        )
    }
}

#[pyclass(module = "chronon.types")]
#[derive(Clone)]
/// Iterator over the frames in a stored sample.
pub struct FrameIter {
    pub(super) sample: Sample,
    pub(super) index: usize,
}

#[pymethods]
impl FrameIter {
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__(&mut self) -> PyResult<Option<Frame>> {
        let frames = &self.sample.sample.frames;
        if self.index >= frames.len() {
            return Ok(None);
        }
        let frame_idx = frames[self.index];
        self.index += 1;
        self.sample.resolve_frame(frame_idx).map(Some)
    }

    fn __length_hint__(&self) -> usize {
        self.sample.sample.frames.len().saturating_sub(self.index)
    }
}

#[pyclass(module = "chronon.types", frozen, eq, hash)]
#[derive(Clone, PartialEq, Eq, Hash)]
/// Collapsed stack plus aggregated sample count.
pub struct CollapsedStack {
    #[pyo3(get)]
    pub stack: String,
    #[pyo3(get)]
    pub count: u64,
}

#[pyclass(module = "chronon.types", frozen, eq, hash)]
#[derive(Clone, PartialEq, Eq, Hash)]
/// Column-range sample counts for one opcode occurrence.
pub struct OpcodePosition {
    #[pyo3(get)]
    pub column: i32,
    #[pyo3(get)]
    pub end_column: i32,
    #[pyo3(get)]
    pub count: u64,
}

#[pyclass(module = "chronon.types", frozen, eq, hash)]
#[derive(Clone, PartialEq, Eq, Hash)]
/// Aggregated opcode counts for a single source line.
pub struct LineOpcodeStat {
    #[pyo3(get)]
    pub line: i32,
    #[pyo3(get)]
    pub opcode: u8,
    #[pyo3(get)]
    pub count: u64,
    #[pyo3(get)]
    pub positions: Vec<OpcodePosition>,
}

#[pyclass(module = "chronon.types", frozen, eq, hash)]
#[derive(Clone, Default, PartialEq, Eq, Hash)]
/// Counts of runtime state flags across the selected samples.
pub struct RuntimeStats {
    #[pyo3(get)]
    pub total_samples: u64,
    #[pyo3(get)]
    pub gil_held: u64,
    #[pyo3(get)]
    pub gil_requested: u64,
    #[pyo3(get)]
    pub on_cpu: u64,
    #[pyo3(get)]
    pub cpu_unknown: u64,
    #[pyo3(get)]
    pub has_exception: u64,
    #[pyo3(get)]
    pub gc_samples: u64,
}

#[pymethods]
impl CollapsedStack {
    fn __repr__(&self) -> String {
        format!(
            "CollapsedStack(stack='{}', count={})",
            self.stack, self.count
        )
    }
}

#[pymethods]
impl OpcodePosition {
    fn __repr__(&self) -> String {
        format!(
            "OpcodePosition(column={}, end_column={}, count={})",
            self.column, self.end_column, self.count
        )
    }
}

#[pymethods]
impl LineOpcodeStat {
    fn __repr__(&self) -> String {
        format!(
            "LineOpcodeStat(line={}, opcode={}, count={}, positions={})",
            self.line,
            self.opcode,
            self.count,
            self.positions.len()
        )
    }
}

#[pymethods]
impl RuntimeStats {
    fn __repr__(&self) -> String {
        format!(
            "RuntimeStats(total_samples={}, gil_held={}, gil_requested={}, on_cpu={}, cpu_unknown={}, has_exception={}, gc_samples={})",
            self.total_samples,
            self.gil_held,
            self.gil_requested,
            self.on_cpu,
            self.cpu_unknown,
            self.has_exception,
            self.gc_samples
        )
    }
}

#[pyclass(module = "chronon.types", frozen, eq)]
#[derive(Clone, PartialEq, Eq)]
/// Heatmap-ready aggregates for a source file.
pub struct HeatmapData {
    #[pyo3(get)]
    pub cumulative_line_times: HashMap<i32, u64>,
    #[pyo3(get)]
    pub self_line_times: HashMap<i32, u64>,
    #[pyo3(get)]
    pub opcode_stats: Vec<LineOpcodeStat>,
    #[pyo3(get)]
    pub runtime_stats: RuntimeStats,
    #[pyo3(get)]
    pub collapsed_stacks: Vec<CollapsedStack>,
}

#[pymethods]
impl HeatmapData {
    fn __repr__(&self) -> String {
        format!(
            "HeatmapData(cumulative_lines={}, self_lines={}, opcode_stats={}, collapsed_stacks={}, total_samples={})",
            self.cumulative_line_times.len(),
            self.self_line_times.len(),
            self.opcode_stats.len(),
            self.collapsed_stacks.len(),
            self.runtime_stats.total_samples
        )
    }
}

#[pyclass(module = "chronon.types", unsendable)]
/// Iterator over stored samples in a binary profile.
pub struct SampleIter {
    pub(super) shared: Arc<SharedProfileData>,
    pub(super) stream: SampleCursor,
    pub(super) yielded: usize,
}

#[pymethods]
impl SampleIter {
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__(&mut self) -> PyResult<Option<Sample>> {
        let Some(sample_res) = self.stream.next() else {
            return Ok(None);
        };
        let sample = sample_res.map_err(binary_err_to_py)?.to_owned();
        self.yielded = self.yielded.saturating_add(1);
        let flags = ThreadFlags::from_binary(sample.status);
        Ok(Some(Sample {
            shared: Arc::clone(&self.shared),
            sample,
            flags,
        }))
    }

    fn __length_hint__(&self) -> usize {
        usize::try_from(self.shared.sample_count)
            .unwrap_or(usize::MAX)
            .saturating_sub(self.yielded)
    }
}

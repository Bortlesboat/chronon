//! Python objects backed by an open binary profile.

use super::common::{normalize_index, SharedProfileData};
use crate::error::ProfileError;
use crate::thread_flags::{impl_thread_flag_getters, repr_fields};
use chronon::ThreadStatus;
use chronon_formats::collectors::binary_format::{
    ProfileSample, ResolvedFrame, SampleCursor, StatusCounts,
};
use pyo3::exceptions::{PyOverflowError, PyRuntimeError};
use pyo3::prelude::*;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

#[pyclass(module = "chronon.types", frozen, eq, hash, from_py_object)]
#[derive(Clone)]
/// A single frame from a stored sample.
pub(crate) struct Frame {
    pub(super) shared: Arc<SharedProfileData>,
    pub(super) frame_idx: u32,
}

impl Frame {
    fn resolved(
        &self,
    ) -> Result<ResolvedFrame<'_>, chronon_formats::collectors::binary_format::Error> {
        self.shared.reader.resolve(self.frame_idx)
    }

    fn resolved_or_error(&self) -> Result<ResolvedFrame<'_>, ProfileError> {
        Ok(self.resolved()?)
    }
}

impl PartialEq for Frame {
    fn eq(&self, other: &Self) -> bool {
        match (self.resolved(), other.resolved()) {
            (Ok(left), Ok(right)) => left == right,
            (Err(_), Err(_)) => {
                // Failed lookups compare by reader identity and table index.
                // Hash uses the same fallback, which preserves the Eq contract.
                self.frame_idx == other.frame_idx && Arc::ptr_eq(&self.shared, &other.shared)
            }
            _ => false,
        }
    }
}

impl Eq for Frame {}

impl Hash for Frame {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self.resolved() {
            Ok(frame) => frame.hash(state),
            Err(_) => {
                self.frame_idx.hash(state);
                Arc::as_ptr(&self.shared).hash(state);
            }
        }
    }
}

#[pymethods]
impl Frame {
    #[getter]
    fn file(&self) -> Result<&str, ProfileError> {
        Ok(self.resolved_or_error()?.file_name)
    }

    #[getter]
    fn function(&self) -> Result<&str, ProfileError> {
        Ok(self.resolved_or_error()?.func_name)
    }

    #[getter]
    fn line(&self) -> Result<i32, ProfileError> {
        Ok(self.resolved_or_error()?.line)
    }

    #[getter]
    fn end_line(&self) -> Result<Option<i32>, ProfileError> {
        self.resolved_or_error().map(|frame| frame.end_line)
    }

    #[getter]
    fn column(&self) -> Result<Option<i32>, ProfileError> {
        self.resolved_or_error().map(|frame| frame.column)
    }

    #[getter]
    fn end_column(&self) -> Result<Option<i32>, ProfileError> {
        self.resolved_or_error().map(|frame| frame.end_column)
    }

    #[getter]
    fn opcode(&self) -> Result<Option<u8>, ProfileError> {
        self.resolved_or_error().map(|frame| frame.opcode)
    }

    #[getter]
    fn is_native(&self) -> Result<bool, ProfileError> {
        Ok(self.resolved_or_error()?.is_native())
    }

    fn __repr__(&self) -> Result<String, ProfileError> {
        let frame = self.resolved_or_error()?;
        match frame.opcode {
            Some(op) => Ok(format!(
                "Frame({} at {}:{} op={})",
                frame.func_name, frame.file_name, frame.line, op
            )),
            None => Ok(format!(
                "Frame({} at {}:{})",
                frame.func_name, frame.file_name, frame.line
            )),
        }
    }

    fn __str__(&self) -> Result<String, ProfileError> {
        let frame = self.resolved_or_error()?;
        Ok(format!(
            "{} ({}:{})",
            frame.func_name, frame.file_name, frame.line
        ))
    }
}

#[pyclass(module = "chronon.types", frozen, eq, from_py_object)]
#[derive(Clone)]
/// A single stored thread sample from a binary profile.
pub(crate) struct Sample {
    pub(super) shared: Arc<SharedProfileData>,
    pub(super) sample: ProfileSample,
}

impl PartialEq for Sample {
    fn eq(&self, other: &Self) -> bool {
        self.sample == other.sample
    }
}

impl Eq for Sample {}

impl Sample {
    fn resolve_frame(&self, frame_idx: u32) -> Result<Frame, ProfileError> {
        self.shared.reader.resolve(frame_idx)?;

        Ok(Frame {
            shared: Arc::clone(&self.shared),
            frame_idx,
        })
    }
}

impl_thread_flag_getters!(Sample, sample.status;
    #[getter]
    fn thread_id(&self) -> u64 {
        self.sample.thread_id.as_u64()
    }

    #[getter]
    fn timestamp_us(&self) -> u64 {
        self.sample.timestamp_us
    }

    #[getter]
    fn process_id(&self) -> u32 {
        self.sample.process_id.as_u32()
    }

    fn __iter__(slf: Py<Self>) -> FrameIter {
        FrameIter {
            sample: slf,
            index: 0,
        }
    }

    fn __len__(&self) -> usize {
        self.sample.frames.len()
    }

    fn __getitem__(&self, index: isize) -> PyResult<Frame> {
        let len = self.sample.frames.len();
        let idx = normalize_index(index, len)?;
        Ok(self.resolve_frame(self.sample.frames[idx])?)
    }

    fn __repr__(&self) -> String {
        format!(
            "Sample(thread={}, frames={}, {})",
            self.sample.thread_id,
            self.sample.frames.len(),
            repr_fields(self.sample.status)
        )
    }
);

#[pyclass(module = "chronon.types")]
/// Iterator over the frames in a stored sample.
pub(crate) struct FrameIter {
    pub(super) sample: Py<Sample>,
    pub(super) index: usize,
}

#[pymethods]
impl FrameIter {
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__(&mut self) -> Result<Option<Frame>, ProfileError> {
        let sample = self.sample.get();
        let frames = &sample.sample.frames;
        if self.index >= frames.len() {
            return Ok(None);
        }
        let frame_idx = frames[self.index];
        self.index += 1;
        sample.resolve_frame(frame_idx).map(Some)
    }

    fn __length_hint__(&self) -> PyResult<usize> {
        self.sample
            .get()
            .sample
            .frames
            .len()
            .checked_sub(self.index)
            .ok_or_else(|| PyRuntimeError::new_err("frame iterator position exceeds frame count"))
    }
}

#[pyclass(module = "chronon.types", frozen, eq, hash, from_py_object)]
#[derive(Clone, PartialEq, Eq, Hash)]
/// Collapsed stack plus aggregated sample count.
pub(crate) struct CollapsedStack {
    #[pyo3(get)]
    pub(super) stack: String,
    #[pyo3(get)]
    pub(super) count: u64,
}

#[pyclass(module = "chronon.types", frozen, eq, hash, from_py_object)]
#[derive(Clone, PartialEq, Eq, Hash)]
/// Column-range sample counts for one opcode occurrence.
pub(crate) struct OpcodePosition {
    #[pyo3(get)]
    pub(super) column: i32,
    #[pyo3(get)]
    pub(super) end_column: i32,
    #[pyo3(get)]
    pub(super) count: u64,
}

#[pyclass(module = "chronon.types", frozen, eq, hash, from_py_object)]
#[derive(Clone, PartialEq, Eq, Hash)]
/// Aggregated opcode counts for a single source line.
pub(crate) struct LineOpcodeStat {
    #[pyo3(get)]
    pub(super) line: i32,
    #[pyo3(get)]
    pub(super) opcode: u8,
    #[pyo3(get)]
    pub(super) count: u64,
    #[pyo3(get)]
    pub(super) positions: Vec<OpcodePosition>,
}

#[pyclass(module = "chronon.types", frozen, eq, hash, from_py_object)]
#[derive(Clone, Default, PartialEq, Eq, Hash)]
/// Counts of runtime state flags across the selected samples.
pub(crate) struct RuntimeStats {
    #[pyo3(get)]
    pub(super) total_samples: u64,
    #[pyo3(get)]
    pub(super) gil_held: u64,
    #[pyo3(get)]
    pub(super) gil_requested: u64,
    #[pyo3(get)]
    pub(super) on_cpu: u64,
    #[pyo3(get)]
    pub(super) cpu_unknown: u64,
    #[pyo3(get)]
    pub(super) has_exception: u64,
    #[pyo3(get)]
    pub(super) gc_samples: u64,
}

impl From<StatusCounts> for RuntimeStats {
    fn from(counts: StatusCounts) -> Self {
        Self {
            total_samples: counts.total_samples,
            gil_held: counts.gil_held,
            gil_requested: counts.gil_requested,
            on_cpu: counts.on_cpu,
            cpu_unknown: counts.cpu_unknown,
            has_exception: counts.has_exception,
            gc_samples: counts.gc_samples,
        }
    }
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

#[pyclass(module = "chronon.types", frozen, eq, from_py_object)]
#[derive(Clone, PartialEq, Eq)]
/// Heatmap-ready aggregates for a source file.
pub(crate) struct HeatmapData {
    /// Sampled cumulative time by source line, in microseconds.
    #[pyo3(get)]
    pub(super) cumulative_line_times: HashMap<i32, u64>,
    /// Sampled self time by top source line, in microseconds.
    #[pyo3(get)]
    pub(super) self_line_times: HashMap<i32, u64>,
    #[pyo3(get)]
    pub(super) opcode_stats: Vec<LineOpcodeStat>,
    #[pyo3(get)]
    pub(super) runtime_stats: RuntimeStats,
    #[pyo3(get)]
    pub(super) collapsed_stacks: Vec<CollapsedStack>,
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
pub(crate) struct SampleIter {
    shared: Arc<SharedProfileData>,
    stream: SampleCursor,
    yielded: usize,
}

impl SampleIter {
    pub(super) fn new(shared: Arc<SharedProfileData>) -> Result<Self, ProfileError> {
        Ok(Self {
            stream: shared.reader.samples()?,
            shared,
            yielded: 0,
        })
    }
}

impl SampleIter {
    fn next_owned(&mut self) -> Result<Option<ProfileSample>, ProfileError> {
        match self.stream.next_sample() {
            Some(sample) => Ok(Some(sample?.to_owned())),
            None => Ok(None),
        }
    }
}

#[pymethods]
impl SampleIter {
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__(&mut self) -> PyResult<Option<Sample>> {
        let Some(sample) = self.next_owned()? else {
            return Ok(None);
        };
        self.yielded = self
            .yielded
            .checked_add(1)
            .ok_or_else(|| PyOverflowError::new_err("sample iterator count overflowed usize"))?;
        Ok(Some(Sample {
            shared: Arc::clone(&self.shared),
            sample,
        }))
    }

    fn __length_hint__(&self) -> PyResult<usize> {
        let sample_count = usize::try_from(self.shared.reader.sample_count())
            .map_err(|_| PyOverflowError::new_err("profile sample count exceeds platform usize"))?;
        sample_count.checked_sub(self.yielded).ok_or_else(|| {
            PyRuntimeError::new_err("sample iterator position exceeds profile sample count")
        })
    }
}

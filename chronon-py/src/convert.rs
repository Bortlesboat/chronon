use crate::thread_flags::{impl_thread_flag_getters, py_bool, repr_fields};
use chronon_formats::collectors::binary_format::StatusFlags;
use pyo3::prelude::*;
use std::collections::HashSet;
use std::sync::Arc;

const STRING_INTERNER_CAPACITY: usize = 4096;

#[derive(Default)]
pub(crate) struct StreamInterners {
    strings: HashSet<Arc<str>>,
}

impl StreamInterners {
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            strings: HashSet::with_capacity(capacity),
        }
    }

    fn intern(&mut self, value: &str) -> Arc<str> {
        if let Some(existing) = self.strings.get(value) {
            return Arc::clone(existing);
        }
        if self.strings.len() >= STRING_INTERNER_CAPACITY {
            self.strings.clear();
        }
        let interned: Arc<str> = Arc::from(value);
        self.strings.insert(Arc::clone(&interned));
        interned
    }
}

#[pyclass(module = "chronon.types", frozen, eq, hash, from_py_object)]
#[derive(Clone, PartialEq, Eq, Hash)]
/// A frame from a live in-memory sample.
pub struct FrameSnapshot {
    function: Arc<str>,
    file: Arc<str>,
    #[pyo3(get)]
    line: i32,
    #[pyo3(get)]
    is_native: bool,
}

#[pymethods]
impl FrameSnapshot {
    #[getter]
    fn function(&self) -> &str {
        self.function.as_ref()
    }

    #[getter]
    fn file(&self) -> &str {
        self.file.as_ref()
    }

    fn __repr__(&self) -> String {
        format!(
            "FrameSnapshot(function='{}', file='{}', line={}, is_native={})",
            self.function,
            self.file,
            self.line,
            py_bool(self.is_native)
        )
    }

    fn __str__(&self) -> String {
        format!("{} ({}:{})", self.function, self.file, self.line)
    }
}

#[pyclass(module = "chronon.types", frozen, eq, hash, from_py_object)]
#[derive(Clone, PartialEq, Eq, Hash)]
/// A thread snapshot returned by live sampling.
pub struct ThreadSnapshot {
    #[pyo3(get)]
    id: u64,
    flags: StatusFlags,
    #[pyo3(get)]
    frames: Vec<FrameSnapshot>,
}

impl_thread_flag_getters!(ThreadSnapshot, flags;
    fn __repr__(&self) -> String {
        format!(
            "ThreadSnapshot(id={}, frames={}, {})",
            self.id,
            self.frames.len(),
            repr_fields(self.flags)
        )
    }
);

fn snapshot_frame_from(frame: &chronon::Frame, interners: &mut StreamInterners) -> FrameSnapshot {
    FrameSnapshot {
        function: interners.intern(frame.func_name()),
        file: interners.intern(frame.file_name()),
        line: frame.line().unwrap_or(-1),
        is_native: frame.is_native(),
    }
}

pub(crate) fn snapshot_thread_from(
    thread: &chronon::Thread,
    interners: &mut StreamInterners,
) -> ThreadSnapshot {
    let frames = thread
        .frames()
        .iter()
        .map(|frame| snapshot_frame_from(frame, interners))
        .collect();

    ThreadSnapshot {
        id: thread.id(),
        flags: thread.status().into(),
        frames,
    }
}

pub(crate) fn snapshot_threads_from(
    threads: &[chronon::Thread],
    interners: &mut StreamInterners,
) -> Vec<ThreadSnapshot> {
    threads
        .iter()
        .map(|thread| snapshot_thread_from(thread, interners))
        .collect()
}

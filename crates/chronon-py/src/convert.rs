//! Conversion from Rust unwinder results to owned Python objects.

use crate::thread_flags::{impl_thread_flag_getters, py_bool, repr_fields};
use chronon::ThreadStatus;
use pyo3::prelude::*;
use std::collections::HashSet;
use std::sync::Arc;

const STRING_INTERNER_CAPACITY: usize = 4096;

/// Bounded string interning for live samples.
///
/// Python may keep old snapshots after this table is cleared. Each snapshot
/// owns its `Arc`, so clearing the table only stops later snapshots from sharing
/// those strings.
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
            // Keep memory use bounded without invalidating prior snapshots.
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
pub(crate) struct FrameSnapshot {
    function: Arc<str>,
    file: Arc<str>,
    /// Source line, or `-1` when no source line is available.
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
pub(crate) struct ThreadSnapshot {
    /// Native thread ID in the target process.
    #[pyo3(get)]
    id: u64,
    /// Interpreter owning the innermost Python segment of this stack.
    #[pyo3(get)]
    interpreter_id: i64,
    flags: ThreadStatus,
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

fn snapshot_frame_from(
    frame: chronon::FrameRef<'_>,
    interners: &mut StreamInterners,
) -> FrameSnapshot {
    let (file, line) = match &frame {
        chronon::FrameRef::Python(frame) => {
            (frame.file_name.as_ref(), frame.location.lineno.max(-1))
        }
        chronon::FrameRef::Native(native) => (
            frame.module_or_unknown(),
            native
                .symbol()
                .and_then(|symbol| symbol.line())
                .and_then(|line| i32::try_from(line).ok())
                .unwrap_or(-1),
        ),
    };
    FrameSnapshot {
        function: interners.intern(&frame.display_name()),
        file: interners.intern(file),
        line,
        is_native: frame.is_native(),
    }
}

fn snapshot_thread_from(
    thread: &chronon::ThreadInfo,
    interpreter_id: i64,
    interners: &mut StreamInterners,
) -> ThreadSnapshot {
    let frames = thread
        .stack
        .iter_all()
        .map(|frame| snapshot_frame_from(frame, interners))
        .collect();

    ThreadSnapshot {
        id: thread.thread_id.as_u64(),
        interpreter_id,
        flags: ThreadStatus::from_bits_truncate(thread.status.bits()),
        frames,
    }
}

pub(crate) fn snapshot_threads_from(
    interpreters: &[chronon::InterpreterResult],
    interners: &mut StreamInterners,
) -> Vec<ThreadSnapshot> {
    interpreters
        .iter()
        .flat_map(|interpreter| {
            interpreter
                .threads
                .iter()
                .map(move |thread| (interpreter.interpreter_id, thread))
        })
        .map(|(interpreter_id, thread)| snapshot_thread_from(thread, interpreter_id, interners))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronon::{
        FrameInfo, FrameList, InterpreterResult, NativeThreadId, ThreadInfo, ThreadStatus,
    };
    use chronon_process::{HybridFrame, NativeFrame, NativeFrameKind, NativeFrameResolution};

    #[test]
    fn raw_snapshots_preserve_order_empty_threads_and_reuse_strings() {
        let mut python = FrameInfo::synthetic("work");
        python.file_name = "worker.py".into();
        python.location.lineno = 12;
        let thread = |id, stack| ThreadInfo {
            thread_id: NativeThreadId::try_from(id).unwrap(),
            status: ThreadStatus::default(),
            stack,
            incomplete_reason: None,
            python_frame_locals: None,
            trace_context: None,
            #[cfg(target_os = "linux")]
            syscall: None,
        };
        let interpreters = vec![
            InterpreterResult {
                interpreter_id: 1,
                threads: vec![thread(
                    21u64,
                    FrameList::from_hybrid(vec![
                        HybridFrame::Python(python),
                        HybridFrame::Native(NativeFrame {
                            pc: 0x1234,
                            resolution: NativeFrameResolution::Unknown,
                            is_python_runtime: false,
                            kind: NativeFrameKind::Native,
                        }),
                    ]),
                )],
            },
            InterpreterResult {
                interpreter_id: 2,
                threads: vec![thread(22u64, FrameList::owned(vec![]))],
            },
        ];
        let mut interners = StreamInterners::with_capacity(4);
        let first = snapshot_threads_from(&interpreters, &mut interners);
        let second = snapshot_threads_from(&interpreters, &mut interners);
        let [populated, empty] = first.as_slice() else {
            panic!("expected both threads");
        };
        assert_eq!((populated.id, empty.id), (21, 22));
        assert_eq!((populated.interpreter_id, empty.interpreter_id), (1, 2));
        assert_eq!(populated.flags, ThreadStatus::default());
        assert_eq!(empty.flags, ThreadStatus::default());
        assert!(empty.frames.is_empty());
        assert_eq!(populated.frames.len(), 2);
        for (frame, expected) in populated.frames.iter().zip([
            ("work", "worker.py", 12, false),
            ("<0x1234>", "<unknown>", -1, true),
        ]) {
            assert_eq!(
                (frame.function(), frame.file(), frame.line, frame.is_native),
                expected
            );
        }
        assert!(first == second);
        for (left, right) in first[0].frames.iter().zip(&second[0].frames) {
            assert!(Arc::ptr_eq(&left.function, &right.function));
            assert!(Arc::ptr_eq(&left.file, &right.file));
        }
    }
}

//! Output types for the public sampling API.
//!
//! [`Frame`], [`Thread`], and [`StackTrace`] are the data the sampler returns.

use std::rc::Rc;

/// A single stack frame.
#[derive(Debug)]
pub enum Frame {
    /// A Python stack frame.
    Python {
        /// Function name.
        function: Rc<str>,
        /// Source file path.
        file: Rc<str>,
        /// Line number.
        line: i32,
        /// End line number (-1 if not available).
        end_line: i32,
        /// Column offset in UTF-8 bytes (-1 if not available).
        column: i32,
        /// End column offset in UTF-8 bytes (-1 if not available).
        end_column: i32,
        /// Bytecode opcode (if opcode collection enabled).
        opcode: Option<u8>,
    },
    /// A native (C/C++/Rust) stack frame.
    Native {
        /// Function/symbol name.
        function: Rc<str>,
        /// Module/library name.
        module: Rc<str>,
        /// Line number (if debug info available).
        line: Option<i32>,
    },
}

impl Frame {
    /// Check if this is a native frame.
    #[inline]
    #[must_use]
    pub fn is_native(&self) -> bool {
        matches!(self, Frame::Native { .. })
    }

    /// Get the function name.
    #[inline]
    #[must_use]
    pub fn func_name(&self) -> &str {
        match self {
            Frame::Python { function, .. } | Frame::Native { function, .. } => function,
        }
    }

    /// Get the file/module name.
    #[inline]
    #[must_use]
    pub fn file_name(&self) -> &str {
        match self {
            Frame::Python { file, .. } => file,
            Frame::Native { module, .. } => module,
        }
    }

    /// Get the line number.
    #[inline]
    #[must_use]
    pub fn line(&self) -> Option<i32> {
        match self {
            Frame::Python { line, .. } => Some(*line),
            Frame::Native { line, .. } => *line,
        }
    }

    /// Get the opcode (Python frames only).
    #[inline]
    #[must_use]
    pub fn opcode(&self) -> Option<u8> {
        match self {
            Frame::Python { opcode, .. } => *opcode,
            Frame::Native { .. } => None,
        }
    }

    /// Get the end line number (Python frames only, -1 if not available).
    #[inline]
    #[must_use]
    pub fn end_line(&self) -> Option<i32> {
        match self {
            Frame::Python { end_line, .. } => {
                if *end_line >= 0 {
                    Some(*end_line)
                } else {
                    None
                }
            }
            Frame::Native { .. } => None,
        }
    }

    /// Get the column offset (Python frames only, -1 if not available).
    #[inline]
    #[must_use]
    pub fn column(&self) -> Option<i32> {
        match self {
            Frame::Python { column, .. } => {
                if *column >= 0 {
                    Some(*column)
                } else {
                    None
                }
            }
            Frame::Native { .. } => None,
        }
    }

    /// Get the end column offset (Python frames only, -1 if not available).
    #[inline]
    #[must_use]
    pub fn end_column(&self) -> Option<i32> {
        match self {
            Frame::Python { end_column, .. } => {
                if *end_column >= 0 {
                    Some(*end_column)
                } else {
                    None
                }
            }
            Frame::Native { .. } => None,
        }
    }
}

/// A thread with its stack trace.
#[derive(Debug)]
pub struct Thread {
    /// Native thread ID.
    pub(super) id: u64,
    /// Thread status (GIL, CPU).
    pub(super) status: chronon_unwind::ThreadStatus,
    /// Stack frames (innermost first).
    pub(super) frames: Vec<Frame>,
}

impl Thread {
    /// Get thread ID.
    #[inline]
    #[must_use]
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Get thread status.
    #[inline]
    #[must_use]
    pub fn status(&self) -> chronon_unwind::ThreadStatus {
        self.status
    }

    /// Get stack frames (innermost first).
    #[inline]
    #[must_use]
    pub fn frames(&self) -> &[Frame] {
        &self.frames
    }
}

/// A point-in-time snapshot of all thread stacks.
///
/// This is borrowed from `Sampler` - valid until the next `sample()` call.
#[derive(Debug, Default)]
pub struct StackTrace {
    /// Threads (pre-allocated, capacity reused).
    threads: Vec<Thread>,
}

impl StackTrace {
    /// Get threads as slice.
    #[inline]
    #[must_use]
    pub fn threads(&self) -> &[Thread] {
        &self.threads
    }

    /// Clear for reuse (keeps capacity).
    #[inline]
    pub(super) fn clear(&mut self) {
        self.threads.clear();
    }

    /// Add a thread (internal).
    #[inline]
    pub(super) fn push_thread(&mut self, thread: Thread) {
        self.threads.push(thread);
    }
}

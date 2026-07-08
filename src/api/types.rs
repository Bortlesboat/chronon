//! Output types for the public sampling API.
//!
//! [`SamplingMode`] selects which threads are sampled; [`Frame`], [`Thread`],
//! and [`StackTrace`] are the data the sampler returns. All strings are
//! interned `Rc<str>` to keep repeated samples allocation-free.

use std::fmt;
use std::rc::Rc;

use chronon_formats::collectors::binary_format::StatusFlags;

use crate::ProfilingMode;

/// Which threads to sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum SamplingMode {
    /// Sample all threads (wall-clock profiling).
    #[default]
    All = 0,
    /// Only sample threads currently on CPU.
    CpuOnly = 1,
    /// Only sample the thread holding the GIL.
    GilOnly = 2,
    /// Only sample threads with active exceptions.
    Exception = 3,
}

impl From<SamplingMode> for ProfilingMode {
    #[inline]
    fn from(mode: SamplingMode) -> Self {
        match mode {
            SamplingMode::All => ProfilingMode::Wall,
            SamplingMode::CpuOnly => ProfilingMode::Cpu,
            SamplingMode::GilOnly => ProfilingMode::Gil,
            SamplingMode::Exception => ProfilingMode::Exception,
        }
    }
}

impl From<ProfilingMode> for SamplingMode {
    fn from(mode: ProfilingMode) -> Self {
        match mode {
            ProfilingMode::Cpu => Self::CpuOnly,
            ProfilingMode::Gil => Self::GilOnly,
            ProfilingMode::Exception => Self::Exception,
            ProfilingMode::Wall | ProfilingMode::All => Self::All,
        }
    }
}

/// Thread execution status flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(transparent)]
pub struct ThreadStatus(u8);

impl ThreadStatus {
    /// Thread holds the GIL.
    pub const HAS_GIL: u8 = StatusFlags::HAS_GIL.bits();
    /// Thread is currently executing on a CPU.
    pub const ON_CPU: u8 = StatusFlags::ON_CPU.bits();
    /// Thread state could not be determined.
    pub const UNKNOWN: u8 = StatusFlags::UNKNOWN.bits();
    /// Thread is waiting to acquire the GIL.
    pub const GIL_REQUESTED: u8 = StatusFlags::GIL_REQUESTED.bits();
    /// Thread has an active exception.
    pub const HAS_EXCEPTION: u8 = StatusFlags::HAS_EXCEPTION.bits();
    /// Interpreter is in garbage collection.
    pub const IN_GC: u8 = StatusFlags::IN_GC.bits();

    const ALL_BITS: u8 = Self::HAS_GIL
        | Self::ON_CPU
        | Self::UNKNOWN
        | Self::GIL_REQUESTED
        | Self::HAS_EXCEPTION
        | Self::IN_GC;

    /// Create from raw flags.
    #[inline]
    #[must_use]
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    /// Check if thread is on CPU.
    #[inline]
    #[must_use]
    pub const fn is_on_cpu(&self) -> bool {
        self.0 & Self::ON_CPU != 0
    }

    /// Check if thread state could not be determined.
    #[inline]
    #[must_use]
    pub const fn is_unknown(&self) -> bool {
        self.0 & Self::UNKNOWN != 0
    }

    /// Check if thread has the GIL.
    #[inline]
    #[must_use]
    pub const fn has_gil(&self) -> bool {
        self.0 & Self::HAS_GIL != 0
    }

    /// Check if thread is waiting to acquire the GIL.
    #[inline]
    #[must_use]
    pub const fn gil_requested(&self) -> bool {
        self.0 & Self::GIL_REQUESTED != 0
    }

    /// Check if thread has an active exception.
    #[inline]
    #[must_use]
    pub const fn has_exception(&self) -> bool {
        self.0 & Self::HAS_EXCEPTION != 0
    }

    /// Check if interpreter is in garbage collection.
    #[inline]
    #[must_use]
    pub const fn in_gc(&self) -> bool {
        self.0 & Self::IN_GC != 0
    }

    /// Get raw bits.
    #[inline]
    #[must_use]
    pub const fn bits(&self) -> u8 {
        self.0
    }
}

const _: () = assert!(ThreadStatus::ALL_BITS == StatusFlags::all().bits());

impl From<crate::python::stack::threads::ThreadStatus> for ThreadStatus {
    #[inline]
    fn from(status: crate::python::stack::threads::ThreadStatus) -> Self {
        StatusFlags::from(status).into()
    }
}

impl From<StatusFlags> for ThreadStatus {
    #[inline]
    fn from(flags: StatusFlags) -> Self {
        Self::from_bits(flags.bits())
    }
}

impl From<ThreadStatus> for StatusFlags {
    #[inline]
    fn from(status: ThreadStatus) -> Self {
        StatusFlags::from_bits_truncate(status.bits())
    }
}

impl fmt::Display for ThreadStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        write!(f, "[")?;
        if self.has_gil() {
            write!(f, "GIL")?;
            first = false;
        }
        if self.is_on_cpu() {
            if !first {
                write!(f, ", ")?;
            }
            write!(f, "CPU")?;
            first = false;
        }
        if self.in_gc() {
            if !first {
                write!(f, ", ")?;
            }
            write!(f, "GC")?;
            first = false;
        }
        if first {
            write!(f, "IDLE")?;
        }
        write!(f, "]")
    }
}

/// A single stack frame.
///
/// All strings are interned `Rc<str>`.
#[derive(Debug, Clone)]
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
    /// Check if this is a Python frame.
    #[inline]
    #[must_use]
    pub fn is_python(&self) -> bool {
        matches!(self, Frame::Python { .. })
    }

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

    /// Format for collapsed stack format (flamegraph input).
    #[inline]
    #[must_use]
    pub fn to_collapsed(&self) -> String {
        use chronon_formats::output::formatting::{
            extract_basename, write_native_frame_collapsed, write_python_frame_collapsed,
        };
        let mut buf = String::with_capacity(128);
        match self {
            Frame::Python {
                function,
                file,
                line,
                ..
            } => {
                let basename = extract_basename(file);
                write_python_frame_collapsed(function, basename, *line, false, &mut buf);
            }
            Frame::Native {
                function,
                module,
                line,
            } => {
                let modname = extract_basename(module);
                write_native_frame_collapsed(function, modname, *line, &mut buf);
            }
        }
        buf
    }
}

impl fmt::Display for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use chronon_formats::output::formatting::extract_basename;
        match self {
            Frame::Python {
                function,
                file,
                line,
                ..
            } => {
                let filename = extract_basename(file);
                write!(f, "{function} ({filename}:{line})")
            }
            Frame::Native {
                function,
                module,
                line,
            } => {
                let modname = extract_basename(module);
                if let Some(line) = line {
                    write!(f, "{function} [{modname}:{line}]")
                } else {
                    write!(f, "{function} [{modname}]")
                }
            }
        }
    }
}

/// A thread with its stack trace.
#[derive(Debug, Clone)]
pub struct Thread {
    /// Native thread ID.
    pub(super) id: u64,
    /// Thread status (GIL, CPU).
    pub(super) status: ThreadStatus,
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
    pub fn status(&self) -> ThreadStatus {
        self.status
    }

    /// Get stack frames (innermost first).
    #[inline]
    #[must_use]
    pub fn frames(&self) -> &[Frame] {
        &self.frames
    }

    /// Number of frames.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// Check if stack is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Format for collapsed stack format (flamegraph input).
    pub fn to_collapsed(&self) -> String {
        self.frames
            .iter()
            .rev()
            .map(Frame::to_collapsed)
            .collect::<Vec<_>>()
            .join(";")
    }
}

impl fmt::Display for Thread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Thread {} {}", self.id, self.status)?;
        for frame in &self.frames {
            writeln!(f, "  {frame}")?;
        }
        Ok(())
    }
}

/// A point-in-time snapshot of all thread stacks.
///
/// This is borrowed from `Sampler` - valid until the next `sample()` call.
#[derive(Debug, Clone, Default)]
pub struct StackTrace {
    /// Threads (pre-allocated, capacity reused).
    threads: Vec<Thread>,
}

impl StackTrace {
    /// Create empty stack trace.
    #[must_use]
    pub fn new() -> Self {
        Self {
            threads: Vec::new(),
        }
    }

    /// Number of threads.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.threads.len()
    }

    /// Check if empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.threads.is_empty()
    }

    /// Get threads as slice.
    #[inline]
    #[must_use]
    pub fn threads(&self) -> &[Thread] {
        &self.threads
    }

    /// Format for collapsed stack format (flamegraph input).
    pub fn to_collapsed(&self) -> String {
        self.threads
            .iter()
            .map(Thread::to_collapsed)
            .collect::<Vec<_>>()
            .join("\n")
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

impl fmt::Display for StackTrace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "StackTrace ({} threads)", self.threads.len())?;
        writeln!(f, "{}", "─".repeat(40))?;
        for thread in &self.threads {
            write!(f, "{thread}")?;
            writeln!(f)?;
        }
        Ok(())
    }
}

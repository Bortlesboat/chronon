//! Public API for low-allocation stack sampling.
//!
//! This module provides a simple, ergonomic API for sampling live Python
//! processes, optionally with native C/C++/Rust frames.
//! After warmup, repeated `sample()` calls reuse internal buffers and avoid
//! repeated allocations.

use std::fmt;
use std::rc::Rc;

use chronon_formats::collectors::binary_format::StatusFlags;

use crate::{
    HybridUnwinder, InitializedHybridUnwinder, InitializedPythonUnwinder, ProfilingMode,
    PythonUnwinder, ThreadSelection, UnwinderConfig,
};

/// Errors that can occur during sampling.
#[derive(Debug)]
pub enum Error {
    /// Failed to attach to the process.
    Attach(String),
    /// Target process is not a Python process.
    NotPython,
    /// Sampling failed.
    Sample {
        message: String,
        kind: Option<SampleFailureKind>,
    },
    /// Permission denied (with details about what failed).
    PermissionDenied(String),
    /// Internal error (wraps the detailed error).
    Internal(chronon_unwind::Error),
}

impl Error {
    /// Check if this error indicates a permission problem.
    #[must_use]
    pub fn is_permission_denied(&self) -> bool {
        matches!(self, Error::PermissionDenied(_))
    }

    /// Return the structured sample failure kind, if this was a sample error.
    #[must_use]
    pub fn sample_failure_kind(&self) -> Option<SampleFailureKind> {
        match self {
            Error::Sample { kind, .. } => *kind,
            _ => None,
        }
    }

    /// Check if this sample failure is transient enough to retry immediately.
    #[must_use]
    pub fn is_retryable_live_sample_failure(&self) -> bool {
        matches!(
            self.sample_failure_kind(),
            Some(SampleFailureKind::NativePythonMergeAlignment)
        )
    }
}

/// Structured sample failure kinds preserved across the public API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFailureKind {
    /// Native and Python stacks could not be aligned for a single sample.
    NativePythonMergeAlignment,
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Internal(e) => Some(e),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Attach(msg) => write!(f, "failed to attach to target process: {msg}"),
            Error::NotPython => f.write_str(crate::error_messages::not_python_message()),
            Error::Sample { message, .. } => write!(f, "failed to collect sample: {message}"),
            Error::PermissionDenied(msg) => write!(f, "permission denied: {msg}"),
            Error::Internal(e) => write!(f, "{e}"),
        }
    }
}

impl From<chronon_unwind::Error> for Error {
    fn from(e: chronon_unwind::Error) -> Self {
        if e.is_not_python() {
            return Error::NotPython;
        }
        if e.is_permission_denied() {
            return Error::PermissionDenied(e.to_string());
        }
        Error::Internal(e)
    }
}

/// Map a low-level unwind error to an API error, routing permission-denied
/// errors to their dedicated variant and everything else to `fallback`.
#[inline]
fn map_unwind_error(err: chronon_unwind::Error, fallback: fn(String) -> Error) -> Error {
    if err.is_permission_denied() {
        return Error::PermissionDenied(err.to_string());
    }
    fallback(err.to_string())
}

#[inline]
fn map_attach_error(err: chronon_unwind::Error) -> Error {
    map_unwind_error(err, Error::Attach)
}

#[inline]
fn map_sample_error(err: chronon_unwind::Error) -> Error {
    if err.is_permission_denied() {
        return Error::PermissionDenied(err.to_string());
    }

    let kind = if err.is_native_python_merge_alignment_failed() {
        Some(SampleFailureKind::NativePythonMergeAlignment)
    } else {
        None
    };

    Error::Sample {
        message: err.to_string(),
        kind,
    }
}

/// Result type for sampling operations.
pub type Result<T> = std::result::Result<T, Error>;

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

impl SamplingMode {
    #[inline]
    fn thread_selection(self) -> ThreadSelection {
        match self {
            SamplingMode::GilOnly => ThreadSelection::OnlyActive,
            SamplingMode::All | SamplingMode::CpuOnly | SamplingMode::Exception => {
                ThreadSelection::AllThreads
            }
        }
    }
}

/// Thread execution status flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(transparent)]
pub struct ThreadStatus(u8);

impl ThreadStatus {
    /// Thread holds the GIL.
    pub const HAS_GIL: u8 = 0x01;
    /// Thread is currently executing on a CPU.
    pub const ON_CPU: u8 = 0x02;
    /// Thread state could not be determined.
    pub const UNKNOWN: u8 = 0x04;
    /// Thread is waiting to acquire the GIL.
    pub const GIL_REQUESTED: u8 = 0x08;
    /// Thread has an active exception.
    pub const HAS_EXCEPTION: u8 = 0x10;
    /// Interpreter is in garbage collection.
    pub const IN_GC: u8 = 0x20;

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
    id: u64,
    /// Thread status (GIL, CPU).
    status: ThreadStatus,
    /// Stack frames (innermost first).
    frames: Vec<Frame>,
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

    /// Iterate over threads.
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = &Thread> {
        self.threads.iter()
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
    pub(crate) fn clear(&mut self) {
        self.threads.clear();
    }

    /// Add a thread (internal).
    #[inline]
    pub(crate) fn push_thread(&mut self, thread: Thread) {
        self.threads.push(thread);
    }
}

impl<'a> IntoIterator for &'a StackTrace {
    type Item = &'a Thread;
    type IntoIter = std::slice::Iter<'a, Thread>;

    fn into_iter(self) -> Self::IntoIter {
        self.threads.iter()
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

/// Profiling feature toggles for a `SamplerBuilder`.
///
/// Groups the boolean profiling options (native unwinding, blocking mode,
/// opcode collection) into a single sub-struct to keep `SamplerBuilder` flat.
#[derive(Debug, Clone, Copy, Default)]
pub struct SamplerFeatures {
    /// Enable native (C/C++/Rust) stack unwinding.
    pub native: bool,
    /// Include pure native threads when native unwinding is enabled.
    pub include_native_threads: bool,
    /// Enable blocking mode: suspend all threads during sampling.
    pub blocking: bool,
    /// Enable bytecode opcode collection.
    pub opcodes: bool,
}

/// Builder for configuring a `Sampler`.
#[derive(Debug, Clone, Copy)]
pub struct SamplerBuilder {
    features: SamplerFeatures,
    mode: SamplingMode,
    cache: bool,
}

impl Default for SamplerBuilder {
    fn default() -> Self {
        Self {
            features: SamplerFeatures::default(),
            mode: SamplingMode::All,
            cache: true, // Cache enabled by default
        }
    }
}

impl SamplerBuilder {
    #[inline]
    fn thread_selection(self) -> ThreadSelection {
        self.mode.thread_selection()
    }

    fn unwinder_config(self) -> UnwinderConfig {
        use crate::{DebugConfig, NativeUnwindConfig, ProfilingConfig, PythonUnwindConfig};

        let should_filter = !matches!(self.mode, SamplingMode::All);

        UnwinderConfig {
            profiling: ProfilingConfig {
                mode: self.mode.into(),
                blocking: self.features.blocking,
                skip_non_matching_threads: should_filter,
                ..Default::default()
            },
            native: NativeUnwindConfig {
                enabled: self.features.native,
                include_native_threads: self.features.include_native_threads,
                ..Default::default()
            },
            python: PythonUnwindConfig {
                cache_frames: self.cache,
                opcodes: self.features.opcodes,
                ..Default::default()
            },
            debug: DebugConfig::default(),
        }
    }

    /// Enable native (C/C++/Rust) stack unwinding.
    #[must_use]
    pub fn native(mut self) -> Self {
        self.features.native = true;
        self
    }

    /// Include pure native threads when native unwinding is enabled.
    ///
    /// This extends sampling to threads created outside Python that never
    /// registered a Python thread state, such as `std::thread` workers parked
    /// in Rust or C/C++ code.
    #[must_use]
    pub fn include_native_threads(mut self) -> Self {
        self.features.include_native_threads = true;
        self
    }

    /// Set sampling mode.
    #[must_use]
    pub fn mode(mut self, mode: SamplingMode) -> Self {
        self.mode = mode;
        self
    }

    /// Disable frame caching.
    #[must_use]
    pub fn no_cache(mut self) -> Self {
        self.cache = false;
        self
    }

    /// Enable blocking mode: suspend all threads during each sample.
    ///
    /// This prevents "torn stacks" - inconsistent stack traces caused by threads
    /// moving while being sampled. Python stores call stacks as linked lists
    /// (`f_back` pointers), and reading requires multiple syscalls. Without
    /// suspension, the program continues executing between reads, causing data
    /// races that corrupt frame pointers mid-read.
    ///
    /// # Platform Behavior
    ///
    /// - **macOS**: Uses `task_suspend()` for atomic all-thread suspension
    /// - **Linux**: Uses batched ptrace SEIZE+INTERRUPT for all threads
    ///
    /// # Performance
    ///
    /// Blocking mode adds ~100μs overhead per sample on Linux, ~10μs on macOS.
    /// The target process is completely paused during sampling.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// use chronon::Sampler;
    ///
    /// let pid = 1234;
    /// let mut sampler = Sampler::builder()
    ///     .blocking()  // Enable blocking mode
    ///     .attach(pid)?;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn blocking(mut self) -> Self {
        self.features.blocking = true;
        self
    }

    /// Enable bytecode opcode collection.
    ///
    /// When enabled, the sampler captures the bytecode opcode being executed
    /// at each sample point. This enables instruction-level profiling.
    ///
    /// The API exposes raw opcode numbers. CLI output can resolve names for
    /// supported CPython versions using hardcoded per-version tables.
    #[must_use]
    pub fn opcodes(mut self) -> Self {
        self.features.opcodes = true;
        self
    }

    /// Attach to a process.
    ///
    /// # Errors
    ///
    /// Returns an error if attachment fails or the configuration is invalid.
    pub fn attach(self, pid: i32) -> Result<Sampler> {
        Sampler::attach_with_config(pid, self)
    }
}

enum SamplerUnwinder {
    Python(InitializedPythonUnwinder),
    Hybrid(InitializedHybridUnwinder),
}

impl SamplerUnwinder {
    fn get_stack_trace(
        &mut self,
    ) -> std::result::Result<Vec<crate::InterpreterResult>, chronon_unwind::Error> {
        match self {
            Self::Python(unwinder) => unwinder.get_stack_trace(),
            Self::Hybrid(unwinder) => unwinder.get_stack_trace(),
        }
    }

    fn python_version(&self) -> (u8, u8, u8) {
        let offsets = match self {
            Self::Python(unwinder) => unwinder.debug_offsets(),
            Self::Hybrid(unwinder) => unwinder.debug_offsets(),
        };

        (
            offsets.major_version() as u8,
            offsets.minor_version() as u8,
            offsets.micro_version() as u8,
        )
    }
}

/// Main entry point for stack sampling.
///
/// Owns all buffers and reuses them across samples for zero allocation.
pub struct Sampler {
    /// Internal unwinder selected from the builder's native mode.
    unwinder: SamplerUnwinder,
    /// Pre-allocated result buffer.
    result: StackTrace,
}

impl Sampler {
    /// Attach to a process with default settings.
    ///
    /// Defaults: cache enabled, all threads, Python-only stacks.
    ///
    /// # Errors
    ///
    /// Returns an error if attachment fails.
    pub fn attach(pid: i32) -> Result<Self> {
        Self::attach_with_config(pid, SamplerBuilder::default())
    }

    /// Create a builder for custom configuration.
    #[must_use]
    pub fn builder() -> SamplerBuilder {
        SamplerBuilder::default()
    }

    /// Attach with custom configuration.
    fn attach_with_config(pid: i32, config: SamplerBuilder) -> Result<Self> {
        // --native and --blocking are mutually exclusive
        if config.features.native && config.features.blocking {
            return Err(Error::Attach(
                "--native and --blocking cannot be used together. \
                 Native mode already includes thread suspension."
                    .to_string(),
            ));
        }

        let unwinder_config = config.unwinder_config();
        let thread_selection = config.thread_selection();

        let unwinder = if unwinder_config.native_enabled() {
            let unwinder = HybridUnwinder::attach_with_config(pid, unwinder_config)
                .map_err(map_attach_error)?;
            SamplerUnwinder::Hybrid(unwinder.init(thread_selection).map_err(Error::from)?)
        } else {
            let unwinder =
                PythonUnwinder::with_config(pid, unwinder_config).map_err(map_attach_error)?;
            SamplerUnwinder::Python(unwinder.init(thread_selection).map_err(Error::from)?)
        };

        Ok(Self {
            unwinder,
            result: StackTrace::new(),
        })
    }

    fn fill_stack_trace(&mut self, out: &mut StackTrace) -> Result<()> {
        out.clear();
        let results = self.unwinder.get_stack_trace().map_err(map_sample_error)?;

        for interp in &results {
            for thread_info in &interp.threads {
                out.push_thread(Self::convert_thread_info(thread_info));
            }
        }

        Ok(())
    }

    /// Sample all threads once.
    ///
    /// Returns a reference to the internal buffer - valid until next `sample()`.
    /// **Zero allocation** after warmup.
    ///
    /// # Errors
    ///
    /// Returns an error if the sampling operation fails.
    #[inline]
    pub fn sample(&mut self) -> Result<&StackTrace> {
        let mut result = std::mem::take(&mut self.result);
        let fill_result = self.fill_stack_trace(&mut result);
        self.result = result;
        fill_result?;
        Ok(&self.result)
    }

    /// Get the Python version of the attached process.
    ///
    /// Returns (major, minor, micro) version tuple.
    #[inline]
    pub fn python_version(&self) -> (u8, u8, u8) {
        self.unwinder.python_version()
    }

    /// Sample into user-provided buffer.
    ///
    /// # Errors
    ///
    /// Returns an error if the sampling operation fails.
    #[inline]
    pub fn sample_into(&mut self, out: &mut StackTrace) -> Result<()> {
        self.fill_stack_trace(out)
    }

    /// Convert internal `ThreadInfo` to public Thread.
    #[inline]
    fn convert_thread_info(info: &crate::python::stack::threads::ThreadInfo) -> Thread {
        let mut frames = Vec::with_capacity(info.stack.len());

        for stack_frame_ref in &info.stack {
            let frame = match stack_frame_ref {
                crate::stack::StackFrameRef::Hybrid(sf) => match sf {
                    crate::stack::StackFrame::Python(pf) => Frame::Python {
                        function: pf.func_name.clone(),
                        file: pf.file_name.clone(),
                        line: pf.location.lineno,
                        end_line: pf.location.end_lineno,
                        column: pf.location.column,
                        end_column: pf.location.end_column,
                        opcode: pf.opcode,
                    },
                    crate::stack::StackFrame::Native(nf) => Frame::Native {
                        function: nf.func_name.clone(),
                        module: nf.module.clone(),
                        // Native line numbers (u32 from DWARF/MachO) won't exceed i32::MAX
                        line: nf.line.map(|l| l as i32),
                    },
                },
                crate::stack::StackFrameRef::Python(pf) => Frame::Python {
                    function: pf.func_name.clone(),
                    file: pf.file_name.clone(),
                    line: pf.location.lineno,
                    end_line: pf.location.end_lineno,
                    column: pf.location.column,
                    end_column: pf.location.end_column,
                    opcode: pf.opcode,
                },
            };
            frames.push(frame);
        }

        Thread {
            id: info.thread_id.as_u64(),
            status: info.status.into(),
            frames,
        }
    }
}

/// Sample a process once with default settings.
///
/// # Errors
///
/// Returns an error if attachment or sampling fails.
pub fn sample(pid: i32) -> Result<StackTrace> {
    sample_with(pid, std::convert::identity)
}

/// Sample a process once with custom settings.
///
/// # Errors
///
/// Returns an error if attachment or sampling fails.
pub fn sample_with<F>(pid: i32, configure: F) -> Result<StackTrace>
where
    F: FnOnce(SamplerBuilder) -> SamplerBuilder,
{
    let mut sampler = configure(Sampler::builder()).attach(pid)?;
    let trace = sampler.sample()?;
    Ok(trace.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampler_builder_defaults_to_python_only_config() {
        let config = SamplerBuilder::default().unwinder_config();

        assert!(!config.native.enabled);
        assert!(config.python.cache_frames);
        assert!(!config.profiling.skip_non_matching_threads);
    }

    #[test]
    fn sampler_builder_native_and_cpu_mode_map_into_unwinder_config() {
        let config = SamplerBuilder::default()
            .native()
            .mode(SamplingMode::CpuOnly)
            .opcodes()
            .no_cache()
            .unwinder_config();

        assert!(config.native.enabled);
        assert!(config.profiling.skip_non_matching_threads);
        assert_eq!(config.profiling.mode, ProfilingMode::Cpu);
        assert!(config.python.opcodes);
        assert!(!config.python.cache_frames);
    }

    #[test]
    fn test_thread_status_display() {
        let status = ThreadStatus::from_bits(ThreadStatus::ON_CPU | ThreadStatus::HAS_GIL);
        assert_eq!(format!("{status}"), "[GIL, CPU]");

        let status = ThreadStatus::from_bits(ThreadStatus::ON_CPU);
        assert_eq!(format!("{status}"), "[CPU]");

        let status = ThreadStatus::from_bits(0);
        assert_eq!(format!("{status}"), "[IDLE]");
    }

    #[test]
    fn test_frame_display() {
        let frame = Frame::Python {
            function: "foo".into(),
            file: "/path/to/test.py".into(),
            line: 42,
            end_line: 42,
            column: 0,
            end_column: 10,
            opcode: None,
        };
        assert_eq!(format!("{frame}"), "foo (test.py:42)");

        let frame = Frame::Native {
            function: "malloc".into(),
            module: "/lib/libc.so.6".into(),
            line: None,
        };
        assert_eq!(format!("{frame}"), "malloc [libc.so.6]");
    }

    #[test]
    fn test_map_attach_error_preserves_permission_denied() {
        let err = chronon_unwind::Error::PermissionDenied("ptrace denied".to_string());
        match map_attach_error(err) {
            Error::PermissionDenied(msg) => assert!(msg.contains("ptrace denied")),
            other => panic!("expected PermissionDenied, got {other:?}"),
        }
    }

    #[test]
    fn test_map_attach_error_keeps_not_python_detail_on_attach() {
        let err = chronon_unwind::Error::NotPython(
            "Failed to find PyRuntime section in process 1234".to_string(),
        );
        match map_attach_error(err) {
            Error::Attach(message) => {
                assert!(message.contains("Not a Python process"));
                assert!(message.contains("Failed to find PyRuntime section"));
            }
            other => panic!("expected Attach, got {other:?}"),
        }
    }

    #[test]
    fn test_map_sample_error_preserves_permission_denied() {
        let err = chronon_unwind::Error::PermissionDenied("ptrace denied".to_string());
        match map_sample_error(err) {
            Error::PermissionDenied(msg) => assert!(msg.contains("ptrace denied")),
            other => panic!("expected PermissionDenied, got {other:?}"),
        }
    }

    #[test]
    fn test_map_sample_error_non_permission_stays_sample() {
        let err = chronon_unwind::Error::RuntimeError("something broke".to_string());
        match map_sample_error(err) {
            Error::Sample { message, kind } => {
                assert!(message.contains("something broke"));
                assert!(kind.is_none());
            }
            other => panic!("expected Sample, got {other:?}"),
        }
    }

    #[test]
    fn test_map_sample_error_preserves_merge_alignment_kind() {
        let err = chronon_unwind::Error::native_python_merge_alignment_failed(
            chronon_process::MergeAlignmentCause::TooFewPythonFrames {
                python_groups: 1,
                eval_frames: 2,
            },
        );
        match map_sample_error(err) {
            Error::Sample { message, kind } => {
                assert!(message.contains("Native/Python stack merge alignment failed"));
                assert!(message
                    .contains("caused by: Too few Python frame groups (1) for eval frames (2)"));
                assert_eq!(kind, Some(SampleFailureKind::NativePythonMergeAlignment));
            }
            other => panic!("expected Sample, got {other:?}"),
        }
    }

    #[test]
    fn test_not_python_display_uses_user_facing_message() {
        let rendered = format!("{}", Error::NotPython);
        assert!(rendered.contains("not a Python interpreter"));
    }

    #[test]
    fn test_permission_denied_display_includes_guidance() {
        let rendered = format!(
            "{}",
            Error::PermissionDenied("ptrace seize failed: Operation not permitted".to_string())
        );
        assert!(rendered.contains("permission denied"));
        assert!(rendered.contains("ptrace seize failed"));
    }
}

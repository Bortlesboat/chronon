//! Remote process unwinder implementation.

use super::config::ThreadSelection;
use crate::cache::{
    CodeTableStats, FrameCache, FrameCacheStats, PythonCaches, TLBCCache, TLBCCacheStats,
};
use crate::python::stack::bookmark::BookmarkOffsets;
use crate::stats::{SampleErrorKind, SampleErrorStats};
use crate::ProcessMemory;
use crate::{Error, ErrorContext, Result};
use chronon_native_engine::capture_contract::ThreadCapture;
use chronon_process::state::ProcessExitWatcher;
use chronon_process::NativeThreadId;
use chronon_process::{Process, RemoteAddress};
use chronon_python_engine::objects::remote::RemoteThreadStateReadSpec;
use chronon_python_engine::offsets::{CookieVariant, PyDebugOffsets};
use chronon_python_engine::PythonRuntime;
use chronon_python_engine::{
    read_interpreters_head, InterpreterStateAddr, InterpreterStateWalk, ThreadStateAddr,
    ThreadStateWalk,
};
use rustc_hash::FxHashSet;
use std::marker::PhantomData;

use super::config::{UnwinderConfig, UnwinderStats};
use super::NoNativeCapture;

/// Typestate marker for uninitialized unwinder.
pub enum Uninitialized {}

/// Typestate marker for initialized unwinder.
///
/// An unwinder in this state has had `init()` called and is ready
/// for stack trace collection via `get_stack_trace()` and related methods.
pub enum Initialized {}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy)]
pub(super) struct MacThreadSnapshot {
    pub(super) port: u32,
    pub(super) id: chronon_process::NativeThreadId,
    pub(super) libproc_handle: chronon_process::LibprocThreadHandle,
}

/// Shared process state, caches, and scratch buffers for one remote unwinder.
pub(crate) struct RemoteUnwinderState<P: ProcessMemory> {
    pub(crate) handle: P,
    pub(crate) runtime_start_address: RemoteAddress,
    pub(crate) debug_offsets: PyDebugOffsets,
    pub(crate) thread_state_read_spec: RemoteThreadStateReadSpec,
    pub(crate) interpreter_addr: InterpreterStateAddr,
    pub(crate) tstate_addr: ThreadStateAddr,
    pub(crate) caches: PythonCaches,
    pub(crate) locals_budget: chronon_python_engine::CaptureBudget,
    #[cfg(target_os = "linux")]
    pub(crate) quiet_reads: super::process_impl::quiet::QuietThreads,

    pub(crate) seen_interpreters: FxHashSet<InterpreterStateAddr>,
    pub(crate) seen_threads: FxHashSet<NativeThreadId>,
    #[cfg(target_os = "linux")]
    pub(super) namespace_tids: Option<NamespaceThreadIds>,
    #[cfg(target_os = "linux")]
    pub(crate) otel_context: Option<chronon_process::otel_context::ThreadContextReader>,
    pub(crate) interpreter_walk: InterpreterStateWalk,
    pub(crate) thread_walk: ThreadStateWalk,
    pub(crate) interpreter_threads:
        Option<Box<super::process_impl::interpreter_threads::InterpreterScratch>>,
    pub(crate) stack_chunk_scratch: chronon_python_engine::StackChunkList,

    pub(crate) runtime: PythonRuntime,

    pub(crate) profiling_config: super::config::ProfilingConfig,
    pub(crate) thread_selection: ThreadSelection,
    pub(crate) include_native_threads: bool,
    pub(crate) python_config: PythonRuntimeConfig,
    pub(crate) collect_stats: bool,

    pub(crate) stats: UnwinderStats,
    /// While a walk may be retried, errors go here so that only the final
    /// attempt's errors reach `stats`. The retry policy also reads them.
    pub(crate) defer_sample_errors: bool,
    pub(crate) deferred_sample_errors: SampleErrorStats,

    #[cfg(target_os = "macos")]
    pub(crate) python_to_libproc_offset: Option<u64>,

    /// Whether the owning unwinder has a native unwinder. Python frame walks
    /// use it to mark entry frames for the hybrid merge.
    ///
    /// Always equals `RemoteUnwinder::native_unwinder.is_some()`: only
    /// `RemoteUnwinder::from_parts` sets it, so it stays private.
    native_enabled: bool,

    /// Reusable scratch buffer for the interpreter-state read on each sample.
    /// Callers take ownership via `std::mem::take`, use it, then return it.
    pub(crate) interpreter_scratch: Vec<u8>,

    /// Reusable frame-walk buffer. Successful frames move into the sample;
    /// address, parent, and depth allocations return when the walker drops.
    pub(crate) frame_walk_buffer: crate::cache::FrameWalkBuffer,
    pub(crate) gc_synthetic_frame: chronon_python_engine::FrameInfo,

    #[cfg(target_os = "macos")]
    native_sample_count: u64,

    #[cfg(target_os = "macos")]
    pub(super) mac_threads: Vec<MacThreadSnapshot>,

    #[cfg(target_os = "macos")]
    pub(super) mac_threads_scratch: Vec<MacThreadSnapshot>,

    /// Process controller for seize-once thread management
    pub(crate) process_controller: Option<chronon_suspend::ProcessController>,

    /// Best-effort authoritative process-exit watcher for live targets.
    pub(crate) process_exit_watcher: Option<ProcessExitWatcher>,

    #[cfg(target_os = "linux")]
    pub(crate) syscall_sampler: Option<chronon_process::syscall::SyscallSampler>,

    /// `r_debug` reader for library change detection (Linux only)
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    r_debug_reader:
        Option<crate::native::RDebugReader<chronon_process::process::linux::LinuxProcess>>,
}

#[derive(Clone, Copy)]
/// Runtime features that affect Python frame and object reads.
pub(crate) struct PythonRuntimeConfig {
    pub(crate) subinterpreters: bool,
    pub(crate) gc: bool,
    pub(crate) opcodes: bool,
    pub(crate) locals: Option<chronon_python_engine::LocalRenderMode>,
    pub(crate) track_imports: bool,
}

impl From<super::config::PythonUnwindConfig> for PythonRuntimeConfig {
    fn from(config: super::config::PythonUnwindConfig) -> Self {
        let super::config::PythonUnwindConfig {
            subinterpreters,
            gc,
            opcodes,
            frame_cache: _,
            locals,
            track_imports,
        } = config;
        Self {
            subinterpreters,
            gc,
            opcodes,
            locals,
            track_imports,
        }
    }
}

#[cfg(target_os = "linux")]
mod namespace_lifetimes;
#[cfg(target_os = "linux")]
use namespace_lifetimes::NamespaceLifetimes;

#[cfg(target_os = "linux")]
#[derive(Default)]
pub(super) struct NamespaceThreadIds {
    ids: rustc_hash::FxHashMap<NativeThreadId, (NativeThreadId, u64, bool)>,
    scanned: bool,
    lifetimes: NamespaceLifetimes,
}

#[cfg(target_os = "linux")]
impl NamespaceThreadIds {
    fn refresh(&mut self) {
        for (_, _, validated) in self.ids.values_mut() {
            *validated = false;
        }
        self.lifetimes.validate_mappings(&mut self.ids);
        self.scanned = false;
    }

    fn resolve(
        &mut self,
        pid: chronon_process::Pid,
        target: NativeThreadId,
    ) -> Result<Option<NativeThreadId>> {
        let Some((reader, inode)) = self.lookup(pid, target)? else {
            return Ok(None);
        };
        if !self.lifetimes.track(pid, target, reader, inode) {
            self.ids.remove(&target);
            return Ok(None);
        }
        Ok(Some(reader))
    }

    fn lookup(
        &mut self,
        pid: chronon_process::Pid,
        target: NativeThreadId,
    ) -> Result<Option<(NativeThreadId, u64)>> {
        use std::io::Read;
        use std::os::unix::fs::MetadataExt;

        if let Some((reader, inode, validated)) = self.ids.get_mut(&target) {
            // Check each cached identity once per capture.
            // A live pidfd avoids another procfs inode check.
            if *validated
                || std::fs::metadata(format!("/proc/{pid}/task/{reader}/status"))
                    .is_ok_and(|metadata| metadata.ino() == *inode)
            {
                *validated = true;
                return Ok(Some((*reader, *inode)));
            }
            self.ids.remove(&target);
        }
        // Several missing or retiring Python states must not trigger repeated scans.
        if !self.scanned {
            let mut ids = std::mem::take(&mut self.ids);
            ids.clear();
            for entry in std::fs::read_dir(format!("/proc/{pid}/task"))? {
                let entry = entry?;
                let read = || -> std::io::Result<_> {
                    let mut file = std::fs::File::open(entry.path().join("status"))?;
                    let inode = file.metadata()?.ino();
                    let mut status = Vec::new();
                    file.read_to_end(&mut status)?;
                    Ok(namespace_thread_ids(&status)
                        .map(|(reader, target)| (reader, target, inode)))
                };
                match read() {
                    Ok(Some((reader, target, inode))) => {
                        ids.insert(target, (reader, inode, true));
                    }
                    Ok(None) => {}
                    Err(error)
                        if error.kind() == std::io::ErrorKind::NotFound
                            || error.raw_os_error() == Some(libc::ESRCH) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            self.lifetimes.clear();
            self.ids = ids;
            self.scanned = true;
        }
        Ok(self
            .ids
            .get(&target)
            .map(|&(reader, inode, _)| (reader, inode)))
    }
}

#[cfg(target_os = "linux")]
pub(super) fn namespace_thread_ids(status: &[u8]) -> Option<(NativeThreadId, NativeThreadId)> {
    let status = String::from_utf8_lossy(status);
    let mut ids = status
        .lines()
        .find_map(|line| line.strip_prefix("NSpid:"))?
        .split_whitespace();
    let reader = ids.next()?.parse::<u64>().ok()?;
    let target = ids.last()?.parse::<u64>().ok()?;
    Some((
        NativeThreadId::try_from(reader).ok()?,
        NativeThreadId::try_from(target).ok()?,
    ))
}

impl<P: ProcessMemory> RemoteUnwinderState<P> {
    pub(crate) fn native_thread_id(
        &mut self,
        state: &chronon_python_engine::RemoteThreadState,
    ) -> Result<Option<NativeThreadId>> {
        let tid = state.native_thread_id()?;
        #[cfg(target_os = "linux")]
        if let (Some(ids), Some(tid)) = (&mut self.namespace_tids, tid) {
            return ids.resolve(self.handle.pid(), tid);
        }
        Ok(tid)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn refresh_namespace_thread_ids(&mut self) {
        if let Some(ids) = &mut self.namespace_tids {
            ids.refresh();
        }
    }

    /// Whether the owning unwinder has a native unwinder.
    pub(crate) fn native_enabled(&self) -> bool {
        self.native_enabled
    }

    fn new(
        handle: P,
        runtime_start_address: RemoteAddress,
        debug_offsets: PyDebugOffsets,
        interpreter_addr: InterpreterStateAddr,
        runtime: PythonRuntime,
        config: UnwinderConfig,
    ) -> Result<Self> {
        let frame_cache_config = config.python.frame_cache.filter(|_| {
            debug_offsets.thread_state.last_profiled_frame.is_some()
                && debug_offsets.thread_state.last_profiled_frame_seq.is_some()
        });
        let link_capacity = frame_cache_config.map_or(0, |_| 256);
        let caches = PythonCaches::new(runtime, frame_cache_config);
        let gc_synthetic_frame = chronon_python_engine::FrameInfo::synthetic("<GC>");
        #[cfg(target_os = "linux")]
        let syscall_sampler = config
            .profiling
            .capture_syscalls
            .then_some(handle.pid())
            .and_then(chronon_process::syscall::SyscallSampler::new);
        Ok(Self {
            handle,
            runtime_start_address,
            debug_offsets,
            thread_state_read_spec: RemoteThreadStateReadSpec::new(&debug_offsets)?,
            interpreter_addr,
            tstate_addr: ThreadStateAddr::NULL,
            caches,
            locals_budget: chronon_python_engine::CaptureBudget::new(
                chronon_python_engine::CaptureLimits::ZERO,
            ),
            seen_interpreters: FxHashSet::default(),
            seen_threads: FxHashSet::default(),
            #[cfg(target_os = "linux")]
            namespace_tids: None,
            #[cfg(target_os = "linux")]
            otel_context: config.profiling.otel_thread_context.then(Default::default),
            interpreter_walk: InterpreterStateWalk::default(),
            thread_walk: ThreadStateWalk::default(),
            interpreter_threads: None,
            stack_chunk_scratch: Vec::new(),
            runtime,
            profiling_config: config.profiling,
            thread_selection: ThreadSelection::AllThreads,
            include_native_threads: config.native.include_native_threads,
            python_config: config.python.into(),
            collect_stats: config.collect_stats,
            stats: UnwinderStats::default(),
            defer_sample_errors: false,
            deferred_sample_errors: SampleErrorStats::default(),
            #[cfg(target_os = "macos")]
            python_to_libproc_offset: None,
            native_enabled: false,
            interpreter_scratch: Vec::with_capacity(
                chronon_python_engine::constants::INTERP_STATE_BUFFER_SIZE,
            ),
            frame_walk_buffer: crate::cache::FrameWalkBuffer::with_link_capacity(link_capacity),
            gc_synthetic_frame,
            #[cfg(target_os = "macos")]
            native_sample_count: 0,
            #[cfg(target_os = "macos")]
            mac_threads: Vec::new(),
            #[cfg(target_os = "macos")]
            mac_threads_scratch: Vec::new(),
            process_controller: None,
            #[cfg(target_os = "linux")]
            quiet_reads: Default::default(),
            process_exit_watcher: None,
            #[cfg(target_os = "linux")]
            syscall_sampler,
            #[cfg(all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            r_debug_reader: None,
        })
    }

    pub(crate) fn should_skip_python_thread(&self, status: crate::ThreadStatus) -> bool {
        (self.thread_selection == ThreadSelection::OnlyActive
            && !status.contains(crate::ThreadStatus::HAS_GIL))
            || (self.profiling_config.skip_non_matching_threads
                && status.should_skip(self.profiling_config.mode))
    }

    #[inline]
    pub(crate) fn record_sample_error(&self, kind: SampleErrorKind) {
        if self.defer_sample_errors {
            self.deferred_sample_errors.record(kind);
        } else if self.collect_stats {
            self.stats.error_stats.record(kind);
        }
    }

    #[inline]
    pub(crate) fn record_memory_reads(&mut self, reads: u64, bytes: u64) {
        if self.collect_stats {
            self.stats.memory_reads += reads;
            self.stats.memory_bytes_read += bytes;
        }
    }

    fn bookmark_offsets(&self) -> Option<BookmarkOffsets> {
        Some(BookmarkOffsets {
            frame: self.debug_offsets.thread_state.last_profiled_frame?,
            sequence: self.debug_offsets.thread_state.last_profiled_frame_seq?,
        })
    }

    /// Bookmark offsets when the frame cache is enabled for this runtime.
    pub(crate) fn frame_cache_offsets(&self) -> Option<BookmarkOffsets> {
        self.caches.frame_cache()?;
        self.bookmark_offsets()
    }
}

/// Remote process unwinder, generic over memory access and thread capture.
///
/// - `P: ProcessMemory` - How to read/write process memory (live process, core file, mock)
/// - `C: ThreadCapture` - How to capture thread state for native unwinding
/// - `S` - Whether the process controller is initialized
pub struct RemoteUnwinder<P: ProcessMemory, C: ThreadCapture, S = Uninitialized> {
    pub(crate) state: RemoteUnwinderState<P>,
    pub(super) native_capture: C,
    native_unwinder: Option<crate::native::NativeUnwinder>,

    _initialization: PhantomData<S>,
}

impl<P: ProcessMemory, C: ThreadCapture> RemoteUnwinder<P, C, Uninitialized> {
    /// Assemble an unwinder, deriving `state.native_enabled` from `native_unwinder`.
    fn from_parts(
        mut state: RemoteUnwinderState<P>,
        native_capture: C,
        native_unwinder: Option<crate::native::NativeUnwinder>,
    ) -> Self {
        state.native_enabled = native_unwinder.is_some();
        Self {
            state,
            native_capture,
            native_unwinder,
            _initialization: PhantomData,
        }
    }
}

struct UnwinderBuilder {
    handle: Process,
    runtime_start_address: RemoteAddress,
    #[cfg(target_os = "macos")]
    runtime_image_base: RemoteAddress,
    debug_offsets: PyDebugOffsets,
    interpreter_addr: InterpreterStateAddr,
    runtime: PythonRuntime,
}

/// Number of early samples during which macOS eagerly refreshes modules
/// (unconditional refresh) before switching to dyld timestamp polling.
#[cfg(target_os = "macos")]
pub const MACOS_EAGER_MODULE_REFRESH_SAMPLES: u64 = 8;

/// Attach to `pid` and locate its `PyRuntime`, returning both.
///
/// Linux attaches first so the runtime search can reuse the same handle, and
/// with it the configured memory reader.
#[cfg(target_os = "linux")]
fn attach_and_locate_runtime(
    pid: libc::pid_t,
    config: &UnwinderConfig,
) -> Result<(Process, usize)> {
    use chronon_python_engine::runtime::get_py_runtime_address_with_process;

    let process =
        chronon_process::LinuxProcess::without_liveness_check_with_options(pid, config.attach);
    let runtime_address = get_py_runtime_address_with_process(&process)?;
    Ok((Process::Linux(process), runtime_address))
}

impl UnwinderBuilder {
    fn build(
        self,
        config: UnwinderConfig,
    ) -> Result<RemoteUnwinder<Process, NoNativeCapture, Uninitialized>> {
        Ok(RemoteUnwinder::from_parts(
            self.build_state(config)?,
            NoNativeCapture,
            None,
        ))
    }

    fn build_state(self, config: UnwinderConfig) -> Result<RemoteUnwinderState<Process>> {
        RemoteUnwinderState::new(
            self.handle,
            self.runtime_start_address,
            self.debug_offsets,
            self.interpreter_addr,
            self.runtime,
            config,
        )
    }

    /// Build with native unwinding enabled.
    fn build_with_native<C: ThreadCapture>(
        self,
        capture: C,
        native_unwinder: crate::native::NativeUnwinder,
        config: UnwinderConfig,
    ) -> Result<RemoteUnwinder<Process, C, Uninitialized>> {
        Ok(RemoteUnwinder::from_parts(
            self.build_state(config)?,
            capture,
            Some(native_unwinder),
        ))
    }

    fn from_pid_with_config(pid: libc::pid_t, config: &UnwinderConfig) -> Result<Self> {
        #[cfg(target_os = "macos")]
        let _ = config;
        #[cfg(target_os = "macos")]
        use chronon_python_engine::runtime::locate_py_runtime;
        // Trace, not debug: callers retry from_pid() in a tight loop while
        // waiting for Python readiness; higher layers own debug-level cadence.
        #[cfg(target_os = "linux")]
        let (process, runtime_start_address_raw) = attach_and_locate_runtime(pid, config)?;
        #[cfg(target_os = "linux")]
        let runtime_start_address = RemoteAddress::new(runtime_start_address_raw);
        #[cfg(target_os = "macos")]
        let runtime_location = locate_py_runtime(pid)?;
        #[cfg(target_os = "macos")]
        let runtime_start_address = runtime_location.address();
        #[cfg(target_os = "macos")]
        let process = chronon_process::attach(chronon_process::Pid::from_raw(pid))?;
        tracing::trace!(
            target: "chronon::unwinder::attach",
            pid = pid,
            runtime_addr = %runtime_start_address,
            "PyRuntime address found"
        );

        tracing::trace!(
            target: "chronon::unwinder::attach",
            pid = pid,
            "Process attached, discovering debug offsets"
        );

        let (debug_offsets, cookie_variant) =
            discover_debug_offsets(&process, runtime_start_address)
                .context("while discovering Python runtime layout information")?;
        tracing::trace!(
            target: "chronon::unwinder::attach",
            major = debug_offsets.major_version(),
            minor = debug_offsets.minor_version(),
            "Debug offsets discovered successfully"
        );

        let interpreter_addr =
            read_interpreters_head(&process, runtime_start_address, &debug_offsets)?;

        if interpreter_addr.is_null() {
            return Err(no_interpreter_state_error(
                &process,
                runtime_start_address,
                cookie_variant,
                "",
            ));
        }

        let runtime = PythonRuntime::from_debug_offsets(&debug_offsets);

        Ok(UnwinderBuilder {
            handle: process,
            runtime_start_address,
            #[cfg(target_os = "macos")]
            runtime_image_base: runtime_location.image_base(),
            debug_offsets,
            interpreter_addr,
            runtime,
        })
    }

    #[cfg(target_os = "linux")]
    fn from_core_file(core: chronon_process::process::corefile::CoreFileProcess) -> Result<Self> {
        let runtime_start_address = RemoteAddress::new(
            chronon_python_engine::runtime::get_py_runtime_address_from_core(&core)?,
        );
        let process = Process::CoreFile(core);
        let (debug_offsets, cookie_variant) =
            discover_debug_offsets(&process, runtime_start_address)
                .context("while discovering Python runtime layout information in the core file")?;
        let interpreter_addr =
            read_interpreters_head(&process, runtime_start_address, &debug_offsets)?;
        if interpreter_addr.is_null() {
            return Err(no_interpreter_state_error(
                &process,
                runtime_start_address,
                cookie_variant,
                " in core file",
            ));
        }
        let runtime = PythonRuntime::from_debug_offsets(&debug_offsets);
        Ok(Self {
            handle: process,
            runtime_start_address,
            debug_offsets,
            interpreter_addr,
            runtime,
        })
    }
}

/// Discover debug offsets from a process and validate they fit our buffers.
///
/// The read/parse is shared with the runtime search via `probe_debug_offsets`;
/// here we additionally run `validate_buffer_sizes` (an unwinder-only concern).
fn discover_debug_offsets<P: crate::ProcessMemory>(
    process: &P,
    runtime_start_address: RemoteAddress,
) -> Result<(
    chronon_python_engine::offsets::PyDebugOffsets,
    CookieVariant,
)> {
    use chronon_python_engine::offsets::{
        probe_debug_offsets, validate_buffer_sizes, DebugOffsetsError,
    };

    let (offsets, cookie_variant) =
        probe_debug_offsets(process, runtime_start_address).map_err(|e| match e {
            DebugOffsetsError::Read(err) => err.into(),
            DebugOffsetsError::UnsupportedVersion { major, minor } => {
                Error::UnsupportedPythonVersion { major, minor }
            }
            DebugOffsetsError::Unparseable { major, minor } => Error::NotPython(format!(
                "Failed to parse debug offsets for Python {major}.{minor}"
            )),
            DebugOffsetsError::NoCookie => Error::NotPython(
                "Invalid debug offsets cookie - target may not be a Python process".to_string(),
            ),
        })?;

    validate_buffer_sizes(&offsets).map_err(|source| Error::InvalidPythonStructure {
        structure: "debug-offset buffer sizes",
        source: Box::new(source),
    })?;
    Ok((offsets, cookie_variant))
}

/// Build an enriched error for the "we found `_PyRuntime` and a valid
/// cookie, but `interpreters_head` is null" case. Includes the runtime address
/// and, for the patched 3.12 fork (where the prefix layout is statically
/// known), the relevant fields from `PyRuntimePrefix312`: three init flags
/// (`inner_initialized`, `core_initialized`, `initialized`) plus the
/// `finalizing` thread-state pointer. All four being zero usually means that
/// `Py_Initialize` has not run yet or the interpreter is mid-finalize.
///
/// `context_suffix` is appended after the headline so the live-PID and
/// core-file callers can disambiguate without each duplicating the body.
fn no_interpreter_state_error<P: crate::ProcessMemory>(
    process: &P,
    runtime_start_address: RemoteAddress,
    cookie_variant: CookieVariant,
    context_suffix: &str,
) -> Error {
    use chronon_python_engine::offsets::{v312::PyRuntimePrefix312, PY312_DEBUG_OFFSETS_OFFSET};

    let addr = runtime_start_address.as_usize();
    match cookie_variant {
        CookieVariant::Standard => Error::NotPython(format!(
            "No interpreter state found{context_suffix} at _PyRuntime=0x{addr:x} \
             (cookie matched at offset 0, standard 3.13+ layout). The runtime is \
             mapped but `interpreters_head` is null. Most likely `Py_Initialize` \
             has not run yet in this process, or the interpreter is mid-finalize."
        )),
        CookieVariant::Patched312Fork => {
            match process.read_value::<PyRuntimePrefix312>(runtime_start_address) {
                Ok(prefix) => {
                    let all_zero = prefix.inner_initialized == 0
                        && prefix.core_initialized == 0
                        && prefix.initialized == 0
                        && prefix.finalizing == 0;
                    let suffix = if all_zero {
                        ". All four fields are zero: libpython is mapped but \
                         `Py_Initialize` has not run in this process."
                    } else {
                        ""
                    };
                    Error::NotPython(format!(
                        "No interpreter state found{context_suffix} at \
                         _PyRuntime=0x{addr:x} (cookie matched at +{}, patched-3.12 \
                         layout; inner_initialized={}, core_initialized={}, \
                         initialized={}, finalizing=0x{:x}){suffix}",
                        PY312_DEBUG_OFFSETS_OFFSET,
                        prefix.inner_initialized,
                        prefix.core_initialized,
                        prefix.initialized,
                        prefix.finalizing,
                    ))
                }
                Err(prefix_err) => Error::from(prefix_err).with_context(format!(
                    "No interpreter state found{context_suffix} at \
                     _PyRuntime=0x{addr:x} (cookie matched at +{}, patched-3.12 \
                     layout); could not read the runtime prefix to report init flags",
                    PY312_DEBUG_OFFSETS_OFFSET,
                )),
            }
        }
    }
}

impl RemoteUnwinder<Process, NoNativeCapture, Uninitialized> {
    /// Create a new unwinder with configuration for Python-only stack traces.
    ///
    /// For native stack unwinding, use [`HybridUnwinder::attach_with_config`] instead.
    ///
    /// # Errors
    /// Returns an error if the process cannot be attached to or the Python runtime cannot be found.
    pub fn with_config(pid: libc::pid_t, config: UnwinderConfig) -> Result<Self> {
        if config.native.enabled {
            return Err(Error::NativeUnwinderUnavailable);
        }
        let builder = UnwinderBuilder::from_pid_with_config(pid, &config)?;
        builder.build(config)
    }

    /// Create an unwinder from a core file with Python-only configuration.
    ///
    /// # Errors
    /// Returns an error if the core file cannot be opened or the Python runtime cannot be found.
    #[cfg(target_os = "linux")]
    pub fn from_core_file_with_config(
        path: &std::path::Path,
        lib_method: chronon_process::process::corefile::LibDiscoveryMethod,
        config: UnwinderConfig,
    ) -> Result<Self> {
        use chronon_process::process::corefile::CoreFileProcess;
        if config.native.enabled {
            return Err(Error::NativeUnwinderUnavailable);
        }

        let core = CoreFileProcess::open(path, lib_method)?;
        UnwinderBuilder::from_core_file(core)?.build(config)
    }
}

#[cfg(target_os = "linux")]
/// Uninitialized Python-only unwinder backed by a Linux core file.
pub type CoreFileUnwinder =
    RemoteUnwinder<Process, crate::native::CoreFileCapture<Process>, Uninitialized>;

#[cfg(target_os = "linux")]
impl CoreFileUnwinder {
    /// Create an unwinder from a core file with native frame support.
    ///
    /// # Errors
    /// Returns an error if the core file cannot be opened or the Python runtime cannot be found.
    pub fn from_core_file_with_config(
        path: &std::path::Path,
        lib_method: chronon_process::process::corefile::LibDiscoveryMethod,
        config: UnwinderConfig,
    ) -> Result<Self> {
        use crate::native::CoreFileCapture;
        use crate::native::NativeUnwinder;
        use chronon_process::process::corefile::CoreFileProcess;
        if !config.native.enabled {
            return Err(Error::NativeCaptureDisabled);
        }

        let core = CoreFileProcess::open(path, lib_method)?;

        let thread_states = match core.parse_thread_states() {
            Ok(states) => {
                chronon_process::debug_log!(
                    "Core thread states parsed",
                    "from_core_file_with_native: Parsed {} thread states from NT_PRSTATUS",
                    states.len()
                );
                states
            }
            Err(e) => {
                chronon_process::debug_log!(
                    "Core thread parse failed",
                    "from_core_file_with_native: Failed to parse thread states: {}",
                    e
                );
                Vec::new()
            }
        };

        let builder = UnwinderBuilder::from_core_file(core)?;
        let capture = CoreFileCapture::new(thread_states, builder.handle.clone());
        let core_file = match &builder.handle {
            Process::CoreFile(core) => core,
            _ => return Err(Error::CoreFileRequired),
        };
        let native_unwinder = NativeUnwinder::for_core_file(core_file, config.native.engine)?;
        builder.build_with_native(capture, native_unwinder, config)
    }
}

#[cfg(target_os = "linux")]
/// Uninitialized live unwinder with native stack support on Linux.
pub type HybridUnwinder = RemoteUnwinder<Process, crate::native::LinuxLiveCapture, Uninitialized>;

#[cfg(target_os = "macos")]
/// Uninitialized live unwinder with native stack support on macOS.
pub type HybridUnwinder = RemoteUnwinder<Process, crate::native::MacOSLiveCapture, Uninitialized>;

/// Initialized live unwinder with native stack support (Linux).
#[cfg(target_os = "linux")]
pub type InitializedHybridUnwinder =
    RemoteUnwinder<Process, crate::native::LinuxLiveCapture, Initialized>;

/// Initialized live unwinder with native stack support (macOS).
#[cfg(target_os = "macos")]
pub type InitializedHybridUnwinder =
    RemoteUnwinder<Process, crate::native::MacOSLiveCapture, Initialized>;

/// Initialized Python-only unwinder (no native frames).
pub type InitializedPythonUnwinder = RemoteUnwinder<Process, NoNativeCapture, Initialized>;

impl HybridUnwinder {
    /// Attach to a process with configuration.
    ///
    /// # Errors
    /// Returns an error if the process cannot be attached to or the Python runtime cannot be found.
    pub fn attach_with_config(pid: libc::pid_t, config: UnwinderConfig) -> Result<Self> {
        Self::attach_with_processing(pid, config, crate::native::NativeProcessing::Immediate)
    }

    #[doc(hidden)]
    pub fn attach_deferred_with_config(pid: libc::pid_t, config: UnwinderConfig) -> Result<Self> {
        Self::attach_with_processing(pid, config, crate::native::NativeProcessing::Deferred)
    }

    fn attach_with_processing(
        pid: libc::pid_t,
        config: UnwinderConfig,
        processing: crate::native::NativeProcessing,
    ) -> Result<Self> {
        use crate::native::NativeUnwinder;

        if !config.native.enabled {
            return Err(Error::NativeCaptureDisabled);
        }

        let builder = UnwinderBuilder::from_pid_with_config(pid, &config)?;

        #[cfg(target_os = "linux")]
        let process = match &builder.handle {
            Process::Linux(process) => process.clone(),
            _ => {
                return Err(Error::InvalidData(
                    "native live capture requires a live Linux process".into(),
                ))
            }
        };

        #[cfg(target_os = "linux")]
        let capture = crate::native::LinuxLiveCapture::with_process(
            process.clone(),
            config.native.stack_size.get(),
        )
        .with_syscall_capture(config.profiling.capture_syscalls);

        #[cfg(target_os = "macos")]
        let capture = crate::native::MacOSLiveCapture::new(
            builder.handle.task(),
            config.native.stack_size.get(),
        );

        #[cfg(target_os = "linux")]
        let mut native_unwinder = NativeUnwinder::with_process(
            process,
            Some(builder.runtime_start_address.as_usize() as u64),
            config.native.engine,
            processing,
        )?;

        #[cfg(target_os = "macos")]
        let mut native_unwinder = NativeUnwinder::with_task(
            pid,
            builder.handle.task(),
            Some(builder.runtime_image_base.as_usize() as u64),
            config.native.engine,
            processing,
        )?;

        native_unwinder.refresh_modules()?;
        builder.build_with_native(capture, native_unwinder, config)
    }
}

impl<P: ProcessMemory, C: ThreadCapture, S> RemoteUnwinder<P, C, S> {
    pub(crate) fn native_enabled(&self) -> bool {
        self.state.native_enabled()
    }

    /// Native statistics, or `None` for a Python-only unwinder.
    pub fn native_unwinder_stats(&self) -> Option<&crate::native::NativeUnwinderStats> {
        self.native_unwinder
            .as_ref()
            .map(crate::native::NativeUnwinder::stats)
    }

    #[must_use]
    #[doc(hidden)]
    pub fn deferred_native_setup(&self) -> Option<crate::native::DeferredNativeSetup> {
        self.native_unwinder.as_ref().map(|unwinder| {
            crate::native::deferred_native_setup(unwinder, self.state.collect_stats)
        })
    }

    pub(super) fn update_deferred_batch(
        &self,
        state: &mut crate::native::DeferredCaptureState,
        batch: &mut crate::native::CapturedSampleBatch,
    ) {
        if let Some(unwinder) = &self.native_unwinder {
            crate::native::update_deferred_batch(unwinder, state, batch);
        }
    }

    #[doc(hidden)]
    pub fn record_deferred_symbolization(&mut self, stats: crate::NativeProcessorStats) {
        if let Some(unwinder) = &mut self.native_unwinder {
            unwinder.record_deferred_symbolization(&stats.native);
        }
        if self.state.collect_stats {
            stats.record_processing_stats(&mut self.state.stats);
        }
    }

    /// Get a mutable reference to the native unwinder, if available.
    pub(super) fn native_unwinder_opt_mut(&mut self) -> Option<&mut crate::native::NativeUnwinder> {
        self.native_unwinder.as_mut()
    }

    /// Refresh native modules if needed.
    ///
    /// Linux relies on steady-state `r_debug` polling after attach. macOS gets
    /// a few eager refreshes during early startup because dyld can expose a
    /// runnable process before its image list is fully populated. After those
    /// initial samples, the code falls back to normal dyld timestamp polling.
    pub(super) fn maybe_refresh_native_modules(&mut self) -> Result<()> {
        #[cfg(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        {
            if let Some(unwinder) = self.native_unwinder.as_mut() {
                unwinder.check_and_refresh_modules(self.state.r_debug_reader.as_ref())?;
            }
        }

        #[cfg(target_os = "macos")]
        if let Some(unwinder) = self.native_unwinder.as_mut() {
            self.state.native_sample_count = self.state.native_sample_count.saturating_add(1);

            if self.state.native_sample_count <= MACOS_EAGER_MODULE_REFRESH_SAMPLES {
                unwinder.refresh_modules()?;
            } else if unwinder.check_and_refresh_modules()? {
                tracing::debug!(
                    target: "chronon::unwinder::native",
                    "Library change detected via dyld timestamp polling"
                );
            }
        }
        Ok(())
    }

    pub(super) fn process_controller_mut(
        &mut self,
    ) -> Option<&mut chronon_suspend::ProcessController> {
        self.state.process_controller.as_mut()
    }

    #[cfg(target_os = "linux")]
    pub(super) fn init_process_exit_watcher(&mut self, pid: i32) {
        if self.state.process_exit_watcher.is_none() {
            self.state.process_exit_watcher =
                ProcessExitWatcher::try_new_or_log(chronon_process::Pid::from_raw(pid));
        }
    }

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    pub(super) fn init_r_debug_reader(
        &mut self,
        pid: i32,
        process: Option<chronon_process::LinuxProcess>,
    ) {
        if !self.native_enabled() || self.state.r_debug_reader.is_some() {
            return;
        }
        let Some(process) = process else {
            return;
        };
        self.state.r_debug_reader = match crate::native::RDebugReader::new(pid, process) {
            Ok(reader) => Some(reader),
            Err(error) => {
                tracing::debug!(
                    target: "chronon::unwinder::native",
                    pid,
                    error = %error,
                    "r_debug polling unavailable"
                );
                None
            }
        };
        if self.state.r_debug_reader.is_some() {
            tracing::debug!(
                target: "chronon::unwinder::native",
                "r_debug reader initialized for library change detection"
            );
        }
    }

    /// Initialize process controller (Linux only).
    ///
    /// # Errors
    /// Returns an error if thread seizing fails (e.g. self-profiling with native mode).
    #[cfg(target_os = "linux")]
    pub(super) fn init_process_controller(
        &mut self,
        pid: i32,
        process: Option<chronon_process::LinuxProcess>,
    ) -> Result<()> {
        use chronon_suspend::ProcessController;

        tracing::debug!(
            target: "chronon::ptrace::attach",
            pid,
            "initializing ptrace process controller"
        );
        let mut controller = ProcessController::new(pid);

        controller.seize_all_threads()?;

        self.init_process_exit_watcher(pid);
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        self.init_r_debug_reader(pid, process);

        self.state.process_controller = Some(controller);
        tracing::debug!(
            target: "chronon::ptrace::attach",
            pid,
            "ptrace process controller initialized"
        );
        Ok(())
    }

    /// Initialize process controller (macOS only).
    ///
    /// # Errors
    /// Returns an error if thread seizing fails.
    #[cfg(target_os = "macos")]
    pub(super) fn init_process_controller(
        &mut self,
        pid: i32,
        task: mach2::port::mach_port_t,
    ) -> Result<()> {
        tracing::debug!(
            target: "chronon::unwinder::attach",
            pid,
            "initializing process controller"
        );
        let mut controller = chronon_suspend::ProcessController::new(pid, task);

        controller.seize_all_threads()?;

        self.state.process_exit_watcher =
            ProcessExitWatcher::try_new_or_log(chronon_process::Pid::from_raw(pid));

        self.state.process_controller = Some(controller);
        tracing::debug!(
            target: "chronon::unwinder::attach",
            pid,
            "process controller initialized"
        );
        Ok(())
    }

    #[must_use]
    /// Whether the runtime exports both fields needed for frame bookmarks.
    ///
    /// This does not mean that the cache is enabled in the current config.
    pub fn supports_frame_cache(&self) -> bool {
        self.state.bookmark_offsets().is_some()
    }

    /// Statistics for an enabled frame cache.
    pub fn frame_cache_stats(&self) -> Option<&FrameCacheStats> {
        self.state.caches.frame_cache().map(FrameCache::stats)
    }

    #[must_use]
    pub(super) fn predicted_tstate_for_interpreter(
        &self,
        interp_addr: InterpreterStateAddr,
    ) -> Option<ThreadStateAddr> {
        self.state.caches.predicted_tstate(interp_addr)
    }

    /// Record the starting `tstate` for an interpreter so the next sample can
    /// batch the interpreter and thread-state reads into a single vectored call.
    pub(super) fn remember_tstate_for_interpreter(
        &mut self,
        interp_addr: InterpreterStateAddr,
        tstate_addr: ThreadStateAddr,
    ) {
        self.state.caches.remember_tstate(interp_addr, tstate_addr);
    }

    /// Drop the cached prediction for `interp_addr` (e.g. when the interpreter
    /// has no active GIL holder and the next sample cannot benefit from a guess).
    pub(super) fn forget_tstate_for_interpreter(&mut self, interp_addr: InterpreterStateAddr) {
        self.state.caches.forget_tstate(interp_addr);
    }

    pub fn code_table_stats(&self) -> &CodeTableStats {
        self.state.caches.code_table().stats()
    }

    pub fn interner_stats(&self) -> &chronon_python_engine::intern::InternerStats {
        self.state.caches.interner().stats()
    }

    #[must_use]
    pub fn debug_offsets(&self) -> &PyDebugOffsets {
        &self.state.debug_offsets
    }

    #[must_use]
    pub fn pid(&self) -> i32 {
        self.state.handle.pid().as_raw()
    }

    /// Get the Python version of the attached process.
    ///
    /// Returns (major, minor, micro) version tuple.
    #[inline]
    pub fn python_version(&self) -> (u32, u32, u32) {
        (
            self.state.debug_offsets.major_version(),
            self.state.debug_offsets.minor_version(),
            self.state.debug_offsets.micro_version(),
        )
    }

    /// TLBC statistics for a free-threaded runtime.
    pub fn tlbc_cache_stats(&self) -> Option<&TLBCCacheStats> {
        self.state.caches.tlbc().map(TLBCCache::stats)
    }
}

impl<P: ProcessMemory, C: ThreadCapture> RemoteUnwinder<P, C, Uninitialized> {
    pub(super) fn into_initialized(self) -> RemoteUnwinder<P, C, Initialized> {
        RemoteUnwinder {
            state: self.state,
            native_capture: self.native_capture,
            native_unwinder: self.native_unwinder,
            _initialization: PhantomData,
        }
    }
}

#[cfg(test)]
impl<P: ProcessMemory> RemoteUnwinder<P, NoNativeCapture, Uninitialized> {
    pub(crate) fn new_for_test(handle: P, debug_offsets: PyDebugOffsets) -> Result<Self> {
        let runtime = PythonRuntime::from_debug_offsets(&debug_offsets);
        let mut state = RemoteUnwinderState::new(
            handle,
            RemoteAddress::new(0x1000),
            debug_offsets,
            InterpreterStateAddr::new(0x2000),
            runtime,
            UnwinderConfig::default(),
        )?;
        state.interpreter_scratch = Vec::new();

        Ok(Self::from_parts(state, NoNativeCapture, None))
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn namespace_tid_cache_checks_identity_and_retries_failed_scans() {
    use std::os::unix::fs::MetadataExt;

    let pid = chronon_process::Pid::this();
    let reader = NativeThreadId::try_from(pid.as_raw()).unwrap();
    let target = NativeThreadId::try_from(u64::MAX).unwrap();
    let inode = std::fs::metadata(format!("/proc/{pid}/task/{pid}/status"))
        .unwrap()
        .ino();
    let mut ids = NamespaceThreadIds::default();
    ids.ids.insert(target, (reader, inode, false));
    assert_eq!(ids.resolve(pid, target).unwrap(), Some(reader));
    assert!(!ids.scanned);

    ids.ids
        .insert(target, (reader, inode.wrapping_add(1), false));
    assert_eq!(ids.resolve(pid, target).unwrap(), None);
    assert!(ids.scanned);

    ids.scanned = false;
    assert!(ids
        .resolve(chronon_process::Pid::from_raw(-1), target)
        .is_err());
    assert!(!ids.scanned);
}

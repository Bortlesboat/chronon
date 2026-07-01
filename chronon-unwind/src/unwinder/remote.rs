//! Remote process unwinder implementation.

use crate::cache::{CodeObjectCache, FrameCache, FrameCacheConfig, TLBCCache};
use crate::{Process, ProcessMemory};
use chronon_process::capture::ThreadCapture;
use chronon_process::{Error, ErrorContext, RemoteAddress, Result};
use chronon_python_engine::objects::remote::{RemoteThreadState, RemoteThreadStateReadSpec};
use chronon_python_engine::offsets::PyDebugOffsets;
use chronon_python_engine::ProfilingMode;
use chronon_python_engine::PythonRuntime;
use chronon_python_engine::{InterpreterStateAddr, ThreadStateAddr};
use rustc_hash::{FxHashMap, FxHashSet};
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

/// Marker trait for typestates that represent controller lifecycle.
pub trait ControllerState {}

impl ControllerState for Uninitialized {}
impl ControllerState for Initialized {}

/// Typestate markers for native unwinder availability.
pub enum NativeDisabled {}
pub enum NativeEnabled {}

/// Marker trait for native unwinder state.
pub trait NativeState {
    type Storage;

    fn as_ref(storage: &Self::Storage) -> Option<&crate::native::NativeUnwinder>;
    fn as_mut(storage: &mut Self::Storage) -> Option<&mut crate::native::NativeUnwinder>;
}

impl NativeState for NativeDisabled {
    type Storage = Option<crate::native::NativeUnwinder>;

    fn as_ref(storage: &Self::Storage) -> Option<&crate::native::NativeUnwinder> {
        storage.as_ref()
    }

    fn as_mut(storage: &mut Self::Storage) -> Option<&mut crate::native::NativeUnwinder> {
        storage.as_mut()
    }
}

impl NativeState for NativeEnabled {
    type Storage = crate::native::NativeUnwinder;

    fn as_ref(storage: &Self::Storage) -> Option<&crate::native::NativeUnwinder> {
        Some(storage)
    }

    fn as_mut(storage: &mut Self::Storage) -> Option<&mut crate::native::NativeUnwinder> {
        Some(storage)
    }
}

/// Remote process unwinder, generic over memory access and thread capture.
///
/// - `P: ProcessMemory` - How to read/write process memory (live process, core file, mock)
/// - `C: ThreadCapture` - How to capture thread state for native unwinding
/// - `S: ControllerState` - Whether the process controller is initialized
/// - `N: NativeState` - Whether the native unwinder is available
pub struct RemoteUnwinder<
    P: ProcessMemory,
    C: ThreadCapture,
    S: ControllerState = Uninitialized,
    N: NativeState = NativeDisabled,
> {
    pub(crate) handle: P,
    pub(crate) runtime_start_address: RemoteAddress,
    pub(crate) debug_offsets: PyDebugOffsets,
    pub(crate) thread_state_read_spec: RemoteThreadStateReadSpec,
    pub(crate) interpreter_addr: InterpreterStateAddr,
    pub(crate) tstate_addr: ThreadStateAddr,
    cached_tstates_by_interpreter: FxHashMap<InterpreterStateAddr, ThreadStateAddr>,

    frame_cache: Option<FrameCache>,
    code_object_cache: CodeObjectCache,

    pub(crate) seen_thread_ids: FxHashSet<u64>,
    pub(crate) seen_interpreters: FxHashSet<InterpreterStateAddr>,

    pub(crate) runtime: PythonRuntime,

    pub(crate) tlbc_generation: u32,
    tlbc_cache: Option<TLBCCache>,

    pub(crate) profiling_config: super::config::ProfilingConfig,
    pub(crate) native_config: super::config::NativeUnwindConfig,
    pub(crate) python_config: super::config::PythonUnwindConfig,
    pub(crate) debug_config: super::config::DebugConfig,

    pub(crate) stats: UnwinderStats,

    #[cfg(target_os = "macos")]
    pub(crate) thread_id_offset: u64,

    pub(crate) native_capture: Option<C>,

    native_unwinder: N::Storage,
    pub(crate) hybrid_buf: Vec<crate::native::HybridFrame>,

    /// Reusable scratch buffer for the interpreter-state read on each sample.
    /// Callers take ownership via `std::mem::take`, use it, then return it.
    pub(crate) interpreter_scratch: Vec<u8>,

    pub(crate) native_sample_count: u64,

    /// Process controller for seize-once thread management
    pub(crate) process_controller: Option<chronon_suspend::ProcessController>,

    /// Best-effort authoritative process-exit watcher for live targets.
    pub(crate) process_exit_watcher: Option<chronon_process::state::ProcessExitWatcher>,

    /// `r_debug` reader for library change detection (Linux only)
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    r_debug_reader:
        Option<crate::native::r_debug::RDebugReader<chronon_process::process::linux::LinuxProcess>>,

    _state: PhantomData<(S, N)>,
}

pub(crate) struct UnwinderBuilder {
    handle: Process,
    runtime_start_address: RemoteAddress,
    debug_offsets: PyDebugOffsets,
    interpreter_addr: InterpreterStateAddr,
    runtime: PythonRuntime,
    mode: ProfilingMode,
}

pub trait NativeCaptureConfigExt {
    fn apply_native_config(&mut self, _config: super::config::NativeUnwindConfig) {}
}

impl NativeCaptureConfigExt for super::NoNativeCapture {}

#[cfg(target_os = "linux")]
impl NativeCaptureConfigExt for crate::native::LinuxLiveCapture {
    fn apply_native_config(&mut self, config: super::config::NativeUnwindConfig) {
        self.set_stack_size(config.capture_stack_size());
    }
}

#[cfg(target_os = "macos")]
impl NativeCaptureConfigExt for crate::native::MacOSLiveCapture {
    fn apply_native_config(&mut self, config: super::config::NativeUnwindConfig) {
        self.set_stack_size(config.capture_stack_size());
    }
}

#[cfg(target_os = "linux")]
impl<P: ProcessMemory + Clone + Send> NativeCaptureConfigExt for crate::native::CoreFileCapture<P> {}

/// Number of early samples during which macOS eagerly refreshes modules
/// (unconditional refresh) before switching to dyld timestamp polling.
#[cfg(target_os = "macos")]
pub const MACOS_EAGER_MODULE_REFRESH_SAMPLES: u64 = 8;

impl UnwinderBuilder {
    pub fn build(self) -> RemoteUnwinder<Process, NoNativeCapture, Uninitialized, NativeDisabled> {
        self.build_with_capture(None)
    }

    pub fn build_with_capture<C: ThreadCapture>(
        self,
        capture: Option<C>,
    ) -> RemoteUnwinder<Process, C, Uninitialized, NativeDisabled> {
        let native_enabled = capture.is_some();
        RemoteUnwinder {
            handle: self.handle,
            runtime_start_address: self.runtime_start_address,
            debug_offsets: self.debug_offsets,
            thread_state_read_spec: RemoteThreadState::read_spec(&self.debug_offsets),
            interpreter_addr: self.interpreter_addr,
            tstate_addr: ThreadStateAddr::NULL,
            cached_tstates_by_interpreter: FxHashMap::default(),
            frame_cache: None,
            code_object_cache: CodeObjectCache::new(),
            seen_thread_ids: FxHashSet::default(),
            seen_interpreters: FxHashSet::default(),
            runtime: self.runtime,
            tlbc_generation: 0,
            tlbc_cache: if self.runtime.is_free_threaded() {
                Some(TLBCCache::new())
            } else {
                None
            },
            profiling_config: super::config::ProfilingConfig {
                mode: self.mode,
                ..Default::default()
            },
            native_config: super::config::NativeUnwindConfig {
                enabled: native_enabled,
                ..Default::default()
            },
            python_config: super::config::PythonUnwindConfig::default(),
            debug_config: super::config::DebugConfig::default(),
            stats: UnwinderStats::default(),
            #[cfg(target_os = "macos")]
            thread_id_offset: 0,
            native_capture: capture,
            native_unwinder: None,
            hybrid_buf: if native_enabled {
                Vec::with_capacity(128)
            } else {
                Vec::new()
            },
            interpreter_scratch: Vec::with_capacity(
                chronon_python_engine::constants::INTERP_STATE_BUFFER_SIZE,
            ),
            native_sample_count: 0,
            process_controller: None,
            process_exit_watcher: None,
            #[cfg(all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            r_debug_reader: None,
            _state: PhantomData,
        }
    }

    /// Build with native unwinding enabled.
    pub fn build_with_native<C: ThreadCapture>(
        self,
        capture: C,
        native_unwinder: crate::native::NativeUnwinder,
    ) -> RemoteUnwinder<Process, C, Uninitialized, NativeEnabled> {
        RemoteUnwinder {
            handle: self.handle,
            runtime_start_address: self.runtime_start_address,
            debug_offsets: self.debug_offsets,
            thread_state_read_spec: RemoteThreadState::read_spec(&self.debug_offsets),
            interpreter_addr: self.interpreter_addr,
            tstate_addr: ThreadStateAddr::NULL,
            cached_tstates_by_interpreter: FxHashMap::default(),
            frame_cache: None,
            code_object_cache: CodeObjectCache::new(),
            seen_thread_ids: FxHashSet::default(),
            seen_interpreters: FxHashSet::default(),
            runtime: self.runtime,
            tlbc_generation: 0,
            tlbc_cache: if self.runtime.is_free_threaded() {
                Some(TLBCCache::new())
            } else {
                None
            },
            profiling_config: super::config::ProfilingConfig {
                mode: self.mode,
                ..Default::default()
            },
            native_config: super::config::NativeUnwindConfig {
                enabled: true,
                ..Default::default()
            },
            python_config: super::config::PythonUnwindConfig::default(),
            debug_config: super::config::DebugConfig::default(),
            stats: UnwinderStats::default(),
            #[cfg(target_os = "macos")]
            thread_id_offset: 0,
            native_capture: Some(capture),
            native_unwinder,
            hybrid_buf: Vec::with_capacity(128),
            interpreter_scratch: Vec::with_capacity(
                chronon_python_engine::constants::INTERP_STATE_BUFFER_SIZE,
            ),
            native_sample_count: 0,
            process_controller: None,
            process_exit_watcher: None,
            #[cfg(all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            r_debug_reader: None,
            _state: PhantomData,
        }
    }

    pub fn from_pid(pid: libc::pid_t) -> Result<Self> {
        use crate::python::runtime::search::get_py_runtime_address;

        // Trace, not debug: callers retry from_pid() in a tight loop while
        // waiting for Python readiness; higher layers own debug-level cadence.
        let runtime_start_address_raw = get_py_runtime_address(pid)?;
        tracing::trace!(
            target: "chronon::unwinder::attach",
            pid = pid,
            runtime_addr = %format!("0x{:x}", runtime_start_address_raw),
            "PyRuntime address found"
        );
        if runtime_start_address_raw == 0 {
            return Err(Error::NotPython(format!(
                "Failed to locate PyRuntime address for PID {pid}"
            )));
        }
        let runtime_start_address = RemoteAddress::new(runtime_start_address_raw);

        let process = crate::attach(pid)?;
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

        // CPython offset values fit in usize on 64-bit platforms
        let interpreter_addr_raw = process.read_ptr(
            runtime_start_address + debug_offsets.runtime_state.interpreters_head as usize,
        )?;

        if interpreter_addr_raw.is_null() {
            return Err(no_interpreter_state_error(
                &process,
                runtime_start_address,
                cookie_variant,
                "",
            ));
        }

        let interpreter_addr = InterpreterStateAddr::new(interpreter_addr_raw.as_usize());
        let runtime = PythonRuntime::from_debug_offsets(&debug_offsets);

        Ok(UnwinderBuilder {
            handle: process,
            runtime_start_address,
            debug_offsets,
            interpreter_addr,
            runtime,
            mode: ProfilingMode::Wall,
        })
    }
}

/// Where the `b"xdebugpy"` cookie was found inside `_PyRuntime`. Drives the
/// "no interpreter state" diagnostics: the patched 3.12 fork has a known
/// fixed prefix layout (`PyRuntimePrefix312`) before the cookie, so we can
/// surface its init flags in the error message. The standard 3.13+ layout
/// puts `_Py_DebugOffsets` at offset 0, so no such prefix is available.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CookieVariant {
    Standard,
    Patched312Fork,
}

/// Try to discover debug offsets from a process.
/// First tries offset 0 (standard 3.13+), then offset 72 (patched 3.12 fork).
/// Validates that buffer sizes are sufficient after parsing.
fn discover_debug_offsets<P: crate::ProcessMemory>(
    process: &P,
    runtime_start_address: RemoteAddress,
) -> Result<(
    chronon_python_engine::offsets::PyDebugOffsets,
    CookieVariant,
)> {
    use chronon_python_engine::offsets::{
        v312::PyDebugOffsets312, validate_buffer_sizes, PyDebugOffsetsHeader,
        PY312_DEBUG_OFFSETS_OFFSET,
    };

    // Try standard location (offset 0)
    let header_size = std::mem::size_of::<PyDebugOffsetsHeader>();
    let header_data = process
        .read_memory(runtime_start_address, header_size)
        .with_context(|| {
            format!(
                "while reading the Python debug-offset header from PyRuntime at 0x{:x}",
                runtime_start_address.as_usize()
            )
        })?;
    let header: &PyDebugOffsetsHeader = bytemuck::from_bytes(&header_data);

    if header.validate_cookie() {
        // Standard Python 3.13+
        let major = header.major_version();
        let minor = header.minor_version();
        let full_size =
            chronon_python_engine::offsets::debug_offsets_size_for_version(major, minor)
                .ok_or_else(|| {
                    Error::NotPython(format!(
                        "Unsupported CPython {major}.{minor} debug-offset layout"
                    ))
                })?;
        let data = process
            .read_memory(runtime_start_address, full_size)
            .with_context(|| {
                format!(
                    "while reading the full CPython {major}.{minor} debug-offset table from PyRuntime at 0x{:x}",
                    runtime_start_address.as_usize()
                )
            })?;
        let offsets =
            chronon_python_engine::offsets::parse_debug_offsets(&data).ok_or_else(|| {
                Error::NotPython(format!(
                    "Failed to parse debug offsets for Python {major}.{minor}"
                ))
            })?;

        // Validate buffer sizes fit the actual Python object sizes
        validate_buffer_sizes(&offsets).map_err(|e| Error::InvalidData(e.to_string()))?;

        return Ok((offsets, CookieVariant::Standard));
    }

    // Try patched 3.12 fork (debug_offsets at offset 72)
    let adjusted_address = runtime_start_address + PY312_DEBUG_OFFSETS_OFFSET;
    let data = process
        .read_memory(adjusted_address, std::mem::size_of::<PyDebugOffsets312>())
        .with_context(|| {
            format!(
                "while checking for Chronon's patched CPython 3.12 debug-offset table at 0x{:x}",
                adjusted_address.as_usize()
            )
        })?;

    let offsets =
        chronon_python_engine::offsets::parse_debug_offsets_312(&data).ok_or_else(|| {
            Error::NotPython(
                "Invalid debug offsets cookie - target may not be a Python process".to_string(),
            )
        })?;

    // Validate buffer sizes fit the actual Python object sizes
    validate_buffer_sizes(&offsets).map_err(|e| Error::InvalidData(e.to_string()))?;

    Ok((offsets, CookieVariant::Patched312Fork))
}

/// Build an enriched `RuntimeError` for the "we found `_PyRuntime` and a valid
/// cookie, but `interpreters_head` is null" case. Includes the runtime address
/// and, for the patched 3.12 fork (where the prefix layout is statically
/// known), the relevant fields from `PyRuntimePrefix312`: three init flags
/// (`inner_initialized`, `core_initialized`, `initialized`) plus the
/// `finalizing` thread-state pointer. All four being zero is the smoking gun
/// for "libpython is mapped but `Py_Initialize` has not run", which is
/// otherwise indistinguishable from a chronon bug.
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
        CookieVariant::Standard => Error::RuntimeError(format!(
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
                    Error::RuntimeError(format!(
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
                Err(prefix_err) => Error::RuntimeError(format!(
                    "No interpreter state found{context_suffix} at \
                     _PyRuntime=0x{addr:x} (cookie matched at +{}, patched-3.12 \
                     layout). Could not read the runtime prefix to report init \
                     flags: {prefix_err}",
                    PY312_DEBUG_OFFSETS_OFFSET,
                )),
            }
        }
    }
}

impl RemoteUnwinder<Process, NoNativeCapture, Uninitialized, NativeDisabled> {
    /// Create a new unwinder for Python-only stack traces (no native frames).
    ///
    /// For native stack unwinding, use [`HybridUnwinder::attach`] instead.
    ///
    /// # Errors
    /// Returns an error if the process cannot be attached to or the Python runtime cannot be found.
    pub fn new(pid: libc::pid_t) -> Result<Self> {
        Ok(UnwinderBuilder::from_pid(pid)?.build())
    }

    /// Create a new unwinder with configuration for Python-only stack traces.
    ///
    /// For native stack unwinding, use [`HybridUnwinder::attach_with_config`] instead.
    ///
    /// # Errors
    /// Returns an error if the process cannot be attached to or the Python runtime cannot be found.
    pub fn with_config(pid: libc::pid_t, config: UnwinderConfig) -> Result<Self> {
        let mut unwinder = Self::new(pid)?;
        unwinder.apply_config(config);
        Ok(unwinder)
    }

    /// Create an unwinder from a core file (Python-only, no native frames).
    ///
    /// # Errors
    /// Returns an error if the core file cannot be opened or the Python runtime cannot be found.
    #[cfg(target_os = "linux")]
    pub fn from_core_file(
        path: &std::path::Path,
        lib_method: chronon_process::process::corefile::LibDiscoveryMethod,
    ) -> Result<Self> {
        use crate::python::runtime::search::get_py_runtime_address_from_core;
        use chronon_process::process::corefile::CoreFileProcess;

        let core = CoreFileProcess::open(path, lib_method)?;

        let runtime_start_address_raw = get_py_runtime_address_from_core(&core)?;
        let runtime_start_address = RemoteAddress::new(runtime_start_address_raw);

        let process = Process::CoreFile(core);

        let (debug_offsets, cookie_variant) =
            discover_debug_offsets(&process, runtime_start_address)
                .context("while discovering Python runtime layout information in the core file")?;

        // CPython offset values fit in usize on 64-bit platforms
        let interpreter_addr_raw = process.read_ptr(
            runtime_start_address + debug_offsets.runtime_state.interpreters_head as usize,
        )?;

        if interpreter_addr_raw.is_null() {
            return Err(no_interpreter_state_error(
                &process,
                runtime_start_address,
                cookie_variant,
                " in core file",
            ));
        }

        let interpreter_addr = InterpreterStateAddr::new(interpreter_addr_raw.as_usize());
        let runtime = PythonRuntime::from_debug_offsets(&debug_offsets);

        Ok(UnwinderBuilder {
            handle: process,
            runtime_start_address,
            debug_offsets,
            interpreter_addr,
            runtime,
            mode: ProfilingMode::All,
        }
        .build())
    }
}

#[cfg(target_os = "linux")]
pub type CoreFileUnwinder =
    RemoteUnwinder<Process, crate::native::CoreFileCapture<Process>, Uninitialized, NativeDisabled>;

/// Core file unwinder with native unwinding enabled.
#[cfg(target_os = "linux")]
pub type HybridCoreFileUnwinder =
    RemoteUnwinder<Process, crate::native::CoreFileCapture<Process>, Uninitialized, NativeEnabled>;

#[cfg(target_os = "linux")]
impl CoreFileUnwinder {
    /// Create an unwinder from a core file with native frame support.
    ///
    /// # Errors
    /// Returns an error if the core file cannot be opened or the Python runtime cannot be found.
    pub fn from_core_file_with_native(
        path: &std::path::Path,
        lib_method: chronon_process::process::corefile::LibDiscoveryMethod,
    ) -> Result<Self> {
        use crate::native::CoreFileCapture;
        use crate::python::runtime::search::get_py_runtime_address_from_core;
        use chronon_process::process::corefile::CoreFileProcess;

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

        let runtime_start_address_raw = get_py_runtime_address_from_core(&core)?;
        let runtime_start_address = RemoteAddress::new(runtime_start_address_raw);

        let process = Process::CoreFile(core);

        let (debug_offsets, cookie_variant) =
            discover_debug_offsets(&process, runtime_start_address)
                .context("while discovering Python runtime layout information in the core file")?;

        // CPython offset values fit in usize on 64-bit platforms
        let interpreter_addr_raw = process.read_ptr(
            runtime_start_address + debug_offsets.runtime_state.interpreters_head as usize,
        )?;

        if interpreter_addr_raw.is_null() {
            return Err(no_interpreter_state_error(
                &process,
                runtime_start_address,
                cookie_variant,
                " in core file",
            ));
        }

        let interpreter_addr = InterpreterStateAddr::new(interpreter_addr_raw.as_usize());
        let runtime = PythonRuntime::from_debug_offsets(&debug_offsets);

        let capture = CoreFileCapture::new(thread_states, process.clone());

        Ok(RemoteUnwinder {
            handle: process,
            runtime_start_address,
            debug_offsets,
            thread_state_read_spec: RemoteThreadState::read_spec(&debug_offsets),
            interpreter_addr,
            tstate_addr: ThreadStateAddr::NULL,
            cached_tstates_by_interpreter: FxHashMap::default(),
            frame_cache: None,
            code_object_cache: CodeObjectCache::new(),
            seen_thread_ids: FxHashSet::default(),
            seen_interpreters: FxHashSet::default(),
            runtime,
            tlbc_generation: 0,
            tlbc_cache: if runtime.is_free_threaded() {
                Some(TLBCCache::new())
            } else {
                None
            },
            profiling_config: super::config::ProfilingConfig {
                mode: ProfilingMode::All,
                ..Default::default()
            },
            native_config: super::config::NativeUnwindConfig {
                enabled: true,
                ..Default::default()
            },
            python_config: super::config::PythonUnwindConfig::default(),
            debug_config: super::config::DebugConfig::default(),
            stats: UnwinderStats::default(),
            native_capture: Some(capture),
            native_unwinder: None,
            hybrid_buf: Vec::with_capacity(128),
            interpreter_scratch: Vec::with_capacity(
                chronon_python_engine::constants::INTERP_STATE_BUFFER_SIZE,
            ),
            native_sample_count: 0,
            #[cfg(target_os = "linux")]
            process_controller: None,
            #[cfg(target_os = "linux")]
            process_exit_watcher: None,
            #[cfg(all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            r_debug_reader: None,
            _state: PhantomData,
        })
    }

    /// Initialize the native unwinder for core file analysis.
    ///
    /// Consumes self and returns an unwinder with native support enabled.
    ///
    /// # Errors
    /// Returns an error if the native unwinder cannot be created from the core file's shared libraries.
    pub fn into_native(
        self,
    ) -> Result<
        RemoteUnwinder<
            Process,
            crate::native::CoreFileCapture<Process>,
            Uninitialized,
            NativeEnabled,
        >,
    > {
        use crate::native::NativeUnwinder;

        let shared_libs = match &self.handle {
            Process::CoreFile(core) => core.shared_libs(),
            _ => return Err(Error::RuntimeError("Not a core file process".to_string())),
        };

        let native_config = self.native_config.native_engine_config();
        let native_unwinder = NativeUnwinder::for_core_file(shared_libs, native_config)?;

        Ok(RemoteUnwinder {
            handle: self.handle,
            runtime_start_address: self.runtime_start_address,
            debug_offsets: self.debug_offsets,
            thread_state_read_spec: self.thread_state_read_spec,
            interpreter_addr: self.interpreter_addr,
            tstate_addr: self.tstate_addr,
            cached_tstates_by_interpreter: self.cached_tstates_by_interpreter,
            frame_cache: self.frame_cache,
            code_object_cache: self.code_object_cache,
            seen_thread_ids: self.seen_thread_ids,
            seen_interpreters: self.seen_interpreters,
            runtime: self.runtime,
            tlbc_generation: self.tlbc_generation,
            tlbc_cache: self.tlbc_cache,
            profiling_config: self.profiling_config,
            native_config: self.native_config,
            python_config: self.python_config,
            debug_config: self.debug_config,
            stats: self.stats,
            native_capture: self.native_capture,
            native_unwinder,
            hybrid_buf: if self.hybrid_buf.is_empty() {
                Vec::with_capacity(128)
            } else {
                self.hybrid_buf
            },
            interpreter_scratch: self.interpreter_scratch,
            native_sample_count: self.native_sample_count,
            #[cfg(target_os = "linux")]
            process_controller: self.process_controller,
            #[cfg(target_os = "linux")]
            process_exit_watcher: self.process_exit_watcher,
            #[cfg(all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            r_debug_reader: self.r_debug_reader,
            _state: PhantomData,
        })
    }
}

#[cfg(target_os = "linux")]
pub type HybridUnwinder =
    RemoteUnwinder<Process, crate::native::LinuxLiveCapture, Uninitialized, NativeEnabled>;

#[cfg(target_os = "macos")]
pub type HybridUnwinder =
    RemoteUnwinder<Process, crate::native::MacOSLiveCapture, Uninitialized, NativeEnabled>;

/// Initialized live unwinder with native stack support (Linux).
#[cfg(target_os = "linux")]
pub type InitializedHybridUnwinder =
    RemoteUnwinder<Process, crate::native::LinuxLiveCapture, Initialized, NativeEnabled>;

/// Initialized live unwinder with native stack support (macOS).
#[cfg(target_os = "macos")]
pub type InitializedHybridUnwinder =
    RemoteUnwinder<Process, crate::native::MacOSLiveCapture, Initialized, NativeEnabled>;

/// Initialized Python-only unwinder (no native frames).
pub type InitializedPythonUnwinder =
    RemoteUnwinder<Process, NoNativeCapture, Initialized, NativeDisabled>;

/// Initialized core file unwinder (no native frames).
#[cfg(target_os = "linux")]
pub type InitializedCoreFileUnwinder =
    RemoteUnwinder<Process, crate::native::CoreFileCapture<Process>, Initialized, NativeDisabled>;

/// Initialized core file unwinder with native unwinding enabled.
#[cfg(target_os = "linux")]
pub type InitializedHybridCoreFileUnwinder =
    RemoteUnwinder<Process, crate::native::CoreFileCapture<Process>, Initialized, NativeEnabled>;

impl<C: ThreadCapture + NativeCaptureConfigExt>
    RemoteUnwinder<Process, C, Uninitialized, NativeEnabled>
{
    /// Attach with native frame support using a caller-supplied thread-capture
    /// backend.
    ///
    /// Like [`HybridUnwinder::attach_with_config`], but takes an arbitrary
    /// [`ThreadCapture`] so callers can override how thread state is captured
    /// (e.g. crashflare substitutes signal-time registers and stack for the
    /// crashing thread).
    ///
    /// # Errors
    /// Returns an error if the process cannot be attached to or the Python runtime cannot be found.
    pub fn attach_with_native_capture(
        pid: libc::pid_t,
        capture: C,
        config: UnwinderConfig,
    ) -> Result<Self> {
        use crate::native::NativeUnwinder;

        let builder = UnwinderBuilder::from_pid(pid)?;

        #[cfg(target_os = "linux")]
        let mut native_unwinder = NativeUnwinder::new(pid, config.native.native_engine_config())?;

        #[cfg(target_os = "macos")]
        let mut native_unwinder = NativeUnwinder::new(
            pid,
            builder.handle.task(),
            config.native.native_engine_config(),
        )?;

        let _ = native_unwinder.refresh_modules();
        let mut unwinder = builder.build_with_native(capture, native_unwinder);
        unwinder.apply_config(config);
        Ok(unwinder)
    }
}

impl HybridUnwinder {
    /// Attach to a process for unwinding with native frame support.
    ///
    /// # Errors
    /// Returns an error if the process cannot be attached to or the Python runtime cannot be found.
    #[cfg(target_os = "linux")]
    pub fn attach(pid: libc::pid_t) -> Result<Self> {
        Self::attach_with_config(
            pid,
            UnwinderConfig {
                native: super::config::NativeUnwindConfig {
                    enabled: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
    }

    /// Attach to a process for unwinding with native frame support.
    ///
    /// # Errors
    /// Returns an error if the process cannot be attached to or the Python runtime cannot be found.
    #[cfg(target_os = "macos")]
    pub fn attach(pid: libc::pid_t) -> Result<Self> {
        Self::attach_with_config(
            pid,
            UnwinderConfig {
                native: super::config::NativeUnwindConfig {
                    enabled: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
    }

    /// Attach to a process with configuration.
    ///
    /// # Errors
    /// Returns an error if the process cannot be attached to or the Python runtime cannot be found.
    pub fn attach_with_config(pid: libc::pid_t, config: UnwinderConfig) -> Result<Self> {
        use crate::native::NativeUnwinder;

        let builder = UnwinderBuilder::from_pid(pid)?;

        #[cfg(target_os = "linux")]
        let capture = crate::native::LinuxLiveCapture::new(pid, config.native.capture_stack_size());

        #[cfg(target_os = "macos")]
        let capture = crate::native::MacOSLiveCapture::new(
            builder.handle.task(),
            config.native.capture_stack_size(),
        );

        #[cfg(target_os = "linux")]
        let mut native_unwinder = NativeUnwinder::new(pid, config.native.native_engine_config())?;

        #[cfg(target_os = "macos")]
        let mut native_unwinder = NativeUnwinder::new(
            pid,
            builder.handle.task(),
            config.native.native_engine_config(),
        )?;

        let _ = native_unwinder.refresh_modules();
        let mut unwinder = builder.build_with_native(capture, native_unwinder);
        unwinder.apply_config(config);
        Ok(unwinder)
    }
}

impl<P: ProcessMemory, C: ThreadCapture, S: ControllerState, N: NativeState>
    RemoteUnwinder<P, C, S, N>
{
    /// Get a reference to the native unwinder, if available.
    pub fn native_unwinder_opt(&self) -> Option<&crate::native::NativeUnwinder> {
        N::as_ref(&self.native_unwinder)
    }

    /// Get a mutable reference to the native unwinder, if available.
    pub fn native_unwinder_opt_mut(&mut self) -> Option<&mut crate::native::NativeUnwinder> {
        N::as_mut(&mut self.native_unwinder)
    }

    /// Get the names of all loaded native modules.
    #[must_use]
    pub fn loaded_module_names_opt(&self) -> Option<Vec<String>> {
        N::as_ref(&self.native_unwinder).map(crate::native::NativeUnwinder::loaded_module_names)
    }

    /// Apply a new configuration to the unwinder.
    ///
    /// Requires `C: NativeCaptureConfigExt` so that native capture backends
    /// can receive updated config (e.g. stack size). Implementations that
    /// do not capture native stacks can use the default no-op impl.
    pub fn apply_config(&mut self, config: UnwinderConfig)
    where
        C: NativeCaptureConfigExt,
    {
        self.profiling_config = config.profiling;
        self.native_config = config.native;
        self.python_config = config.python;
        self.debug_config = config.debug;

        if let Some(capture) = self.native_capture.as_mut() {
            capture.apply_native_config(config.native);
        }

        if let Some(native_unwinder) = N::as_mut(&mut self.native_unwinder) {
            native_unwinder.set_config(config.native.native_engine_config());
        }

        // Warn if native mode is enabled but no capture mechanism is available.
        // This typically means the user should use HybridUnwinder instead of RemoteUnwinder.
        if config.native.enabled && self.native_capture.is_none() {
            tracing::warn!(
                name: "Thread unwind failed",
                "Native mode enabled but no thread capture mechanism available. \
                 Native stack unwinding will not work. Use HybridUnwinder::attach() \
                 instead of RemoteUnwinder::new() for native mode support."
            );
        }

        if config.python.cache_frames && self.frame_cache.is_none() {
            self.frame_cache = Some(FrameCache::new(FrameCacheConfig::default()));
        } else if !config.python.cache_frames {
            self.frame_cache = None;
        }
    }

    /// Refresh native modules if needed.
    ///
    /// Linux relies on steady-state `r_debug` polling after attach. macOS gets
    /// a few eager refreshes during early startup because dyld can expose a
    /// runnable process before its image list is fully populated. After those
    /// initial samples, the code falls back to normal dyld timestamp polling.
    pub fn maybe_refresh_native_modules(&mut self) {
        #[cfg(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        {
            if let Some(unwinder) = N::as_mut(&mut self.native_unwinder) {
                unwinder.check_and_refresh_modules(self.r_debug_reader.as_ref());
            }
        }

        #[cfg(target_os = "macos")]
        if let Some(unwinder) = N::as_mut(&mut self.native_unwinder) {
            self.native_sample_count = self.native_sample_count.saturating_add(1);

            if self.native_sample_count <= MACOS_EAGER_MODULE_REFRESH_SAMPLES {
                if let Err(e) = unwinder.refresh_modules() {
                    tracing::trace!(
                        target: "chronon::unwinder::native",
                        sample = self.native_sample_count,
                        error = %e,
                        "eager macOS native module refresh failed"
                    );
                }
            } else if unwinder.check_and_refresh_modules() {
                tracing::debug!(
                    target: "chronon::unwinder::native",
                    "Library change detected via dyld timestamp polling"
                );
            }
        }
    }

    pub(crate) fn process_controller_mut(
        &mut self,
    ) -> Option<&mut chronon_suspend::ProcessController> {
        self.process_controller.as_mut()
    }

    /// Initialize process controller (Linux only).
    ///
    /// # Errors
    /// Returns an error if thread seizing fails (e.g. self-profiling with native mode).
    #[cfg(target_os = "linux")]
    pub(super) fn init_process_controller(&mut self, pid: i32) -> chronon_process::Result<()> {
        use chronon_suspend::ProcessController;

        tracing::debug!(
            target: "chronon::ptrace::attach",
            pid,
            "initializing ptrace process controller"
        );
        let mut controller = ProcessController::new(pid);

        controller.seize_all_threads()?;

        // Create r_debug reader for polling-based library change detection
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        {
            if let Ok(process) = chronon_process::process::linux::LinuxProcess::new(pid) {
                self.r_debug_reader = crate::native::r_debug::RDebugReader::new(pid, process);
                if self.r_debug_reader.is_some() {
                    tracing::debug!(
                        target: "chronon::unwinder::native",
                        "r_debug reader initialized for library change detection"
                    );
                }
            }
        }

        self.process_exit_watcher = chronon_process::state::try_new_exit_watcher(pid);

        self.process_controller = Some(controller);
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
    ) -> chronon_process::Result<()> {
        tracing::debug!(
            target: "chronon::unwinder::attach",
            pid,
            "initializing process controller"
        );
        let mut controller = chronon_suspend::ProcessController::new(pid, task);

        controller.seize_all_threads()?;

        self.process_exit_watcher = chronon_process::state::try_new_exit_watcher(pid);

        self.process_controller = Some(controller);
        tracing::debug!(
            target: "chronon::unwinder::attach",
            pid,
            "process controller initialized"
        );
        Ok(())
    }

    pub fn is_frame_cache_enabled(&self) -> bool {
        // Frame cache requires last_profiled_frame offset (only available in 3.15+)
        self.frame_cache.is_some() && self.debug_offsets.thread_state.last_profiled_frame != 0
    }

    pub fn enable_frame_cache(&mut self) {
        if self.frame_cache.is_none() {
            self.frame_cache = Some(FrameCache::new(FrameCacheConfig::default()));
        }
    }

    pub fn enable_frame_cache_with_config(&mut self, config: FrameCacheConfig) {
        self.frame_cache = Some(FrameCache::new(config));
    }

    pub fn disable_frame_cache(&mut self) {
        self.frame_cache = None;
        self.cached_tstates_by_interpreter.clear();
    }

    pub fn frame_cache(&self) -> Option<&FrameCache> {
        self.frame_cache.as_ref()
    }

    pub fn frame_cache_mut(&mut self) -> Option<&mut FrameCache> {
        self.frame_cache.as_mut()
    }

    #[must_use]
    pub(crate) fn predicted_tstate_for_interpreter(
        &self,
        interp_addr: InterpreterStateAddr,
    ) -> Option<ThreadStateAddr> {
        self.cached_tstates_by_interpreter
            .get(&interp_addr)
            .copied()
            .filter(|tstate_addr| !tstate_addr.is_null())
    }

    /// Record the starting `tstate` for an interpreter so the next sample can
    /// batch the interpreter and thread-state reads into a single vectored call.
    pub(crate) fn remember_tstate_for_interpreter(
        &mut self,
        interp_addr: InterpreterStateAddr,
        tstate_addr: ThreadStateAddr,
    ) {
        if self.cached_tstates_by_interpreter.get(&interp_addr) == Some(&tstate_addr) {
            return;
        }

        self.cached_tstates_by_interpreter
            .insert(interp_addr, tstate_addr);
    }

    /// Drop the cached prediction for `interp_addr` (e.g. when the interpreter
    /// has no active GIL holder and the next sample cannot benefit from a guess).
    pub(crate) fn forget_tstate_for_interpreter(&mut self, interp_addr: InterpreterStateAddr) {
        self.cached_tstates_by_interpreter.remove(&interp_addr);
    }

    /// Remove cached predictions for interpreters not observed in the most
    /// recent full traversal. Bounds map growth when subinterpreters are
    /// repeatedly created and destroyed. Caller must have populated
    /// `seen_interpreters` during the traversal.
    pub(crate) fn prune_stale_interpreter_tstates(&mut self) {
        self.cached_tstates_by_interpreter
            .retain(|addr, _| self.seen_interpreters.contains(addr));
    }

    pub fn code_object_cache(&self) -> &CodeObjectCache {
        &self.code_object_cache
    }

    #[must_use]
    pub fn debug_offsets(&self) -> &PyDebugOffsets {
        &self.debug_offsets
    }

    #[must_use]
    pub fn pid(&self) -> i32 {
        self.handle.pid()
    }

    /// Get the Python version of the attached process.
    ///
    /// Returns (major, minor, micro) version tuple.
    // Python version numbers fit in u8
    #[inline]
    pub fn python_version(&self) -> (u8, u8, u8) {
        (
            self.debug_offsets.major_version() as u8,
            self.debug_offsets.minor_version() as u8,
            self.debug_offsets.micro_version() as u8,
        )
    }

    pub fn code_object_cache_mut(&mut self) -> &mut CodeObjectCache {
        &mut self.code_object_cache
    }

    pub fn is_free_threaded(&self) -> bool {
        self.runtime.is_free_threaded()
    }

    pub fn tlbc_cache(&self) -> Option<&TLBCCache> {
        self.tlbc_cache.as_ref()
    }

    /// Convert this unwinder to a different controller state.
    ///
    /// This is an internal helper for state transitions (e.g., `init()`).
    pub(super) fn into_state<S2: ControllerState>(self) -> RemoteUnwinder<P, C, S2, N> {
        RemoteUnwinder {
            handle: self.handle,
            runtime_start_address: self.runtime_start_address,
            debug_offsets: self.debug_offsets,
            thread_state_read_spec: self.thread_state_read_spec,
            interpreter_addr: self.interpreter_addr,
            tstate_addr: self.tstate_addr,
            cached_tstates_by_interpreter: self.cached_tstates_by_interpreter,
            frame_cache: self.frame_cache,
            code_object_cache: self.code_object_cache,
            seen_thread_ids: self.seen_thread_ids,
            seen_interpreters: self.seen_interpreters,
            runtime: self.runtime,
            tlbc_generation: self.tlbc_generation,
            tlbc_cache: self.tlbc_cache,
            profiling_config: self.profiling_config,
            native_config: self.native_config,
            python_config: self.python_config,
            debug_config: self.debug_config,
            stats: self.stats,
            #[cfg(target_os = "macos")]
            thread_id_offset: self.thread_id_offset,
            native_capture: self.native_capture,
            native_unwinder: self.native_unwinder,
            hybrid_buf: self.hybrid_buf,
            interpreter_scratch: self.interpreter_scratch,
            native_sample_count: self.native_sample_count,
            process_controller: self.process_controller,
            process_exit_watcher: self.process_exit_watcher,
            #[cfg(all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            r_debug_reader: self.r_debug_reader,
            _state: PhantomData,
        }
    }

    pub fn tlbc_cache_mut(&mut self) -> Option<&mut TLBCCache> {
        self.tlbc_cache.as_mut()
    }

    pub fn clear_all_caches(&mut self) {
        if let Some(cache) = self.frame_cache.as_mut() {
            cache.clear();
        }
        self.cached_tstates_by_interpreter.clear();
        self.code_object_cache.clear();
        if let Some(cache) = self.tlbc_cache.as_mut() {
            cache.clear();
        }
    }

    pub fn check_tlbc_generation(&mut self, new_generation: u32) -> bool {
        if let Some(cache) = self.tlbc_cache.as_mut() {
            if cache.check_generation(new_generation) {
                self.tlbc_generation = new_generation;
                return true;
            }
        }
        false
    }

    #[inline]
    pub fn stats_inc(&mut self, f: impl FnOnce(&mut UnwinderStats)) {
        if self.debug_config.collect_stats {
            f(&mut self.stats);
        }
    }

    #[inline]
    pub fn stats_add(&mut self, f: impl FnOnce(&mut UnwinderStats, u64), val: u64) {
        if self.debug_config.collect_stats {
            f(&mut self.stats, val);
        }
    }

    pub fn check_code_object_generation(&mut self, new_generation: u64) {
        self.code_object_cache.check_generation(new_generation);
    }
}

impl<P: ProcessMemory, C: ThreadCapture> RemoteUnwinder<P, C, Uninitialized, NativeDisabled> {
    #[cfg(test)]
    pub fn new_for_test(handle: P, debug_offsets: PyDebugOffsets) -> Self {
        let runtime = PythonRuntime::from_debug_offsets(&debug_offsets);
        Self {
            handle,
            runtime_start_address: RemoteAddress::new(0x1000),
            debug_offsets,
            thread_state_read_spec: RemoteThreadState::read_spec(&debug_offsets),
            interpreter_addr: InterpreterStateAddr::new(0x2000),
            tstate_addr: ThreadStateAddr::NULL,
            cached_tstates_by_interpreter: FxHashMap::default(),
            frame_cache: None,
            code_object_cache: CodeObjectCache::new(),
            seen_thread_ids: FxHashSet::default(),
            seen_interpreters: FxHashSet::default(),
            runtime,
            tlbc_generation: 0,
            tlbc_cache: None,
            profiling_config: super::config::ProfilingConfig::default(),
            native_config: super::config::NativeUnwindConfig::default(),
            python_config: super::config::PythonUnwindConfig::default(),
            debug_config: super::config::DebugConfig::default(),
            stats: UnwinderStats::default(),
            #[cfg(target_os = "macos")]
            thread_id_offset: 0,
            native_capture: None,
            native_unwinder: None,
            hybrid_buf: Vec::new(),
            interpreter_scratch: Vec::new(),
            native_sample_count: 0,
            process_controller: None,
            process_exit_watcher: None,
            #[cfg(all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            r_debug_reader: None,
            _state: PhantomData,
        }
    }
}

/// Methods available only when native unwinder is available.
impl<P: ProcessMemory, C: ThreadCapture, S: ControllerState>
    RemoteUnwinder<P, C, S, NativeEnabled>
{
    #[must_use]
    pub fn native_unwinder(&self) -> &crate::native::NativeUnwinder {
        &self.native_unwinder
    }

    pub fn native_unwinder_mut(&mut self) -> &mut crate::native::NativeUnwinder {
        &mut self.native_unwinder
    }

    /// Get the names of all loaded native modules.
    #[must_use]
    pub fn loaded_module_names(&self) -> Vec<String> {
        self.native_unwinder().loaded_module_names()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unwinder::NoNativeCapture;
    use chronon_process::MockProcess;

    #[test]
    fn disabling_frame_cache_clears_tstate_predictions() {
        let process = MockProcess::new(1);
        let mut unwinder = RemoteUnwinder::<MockProcess, NoNativeCapture>::new_for_test(
            process,
            PyDebugOffsets::default(),
        );
        unwinder.enable_frame_cache();

        let interp_a = InterpreterStateAddr::new(0x1000);
        let interp_b = InterpreterStateAddr::new(0x2000);
        let tstate_a = ThreadStateAddr::new(0xA000);
        let tstate_b = ThreadStateAddr::new(0xB000);

        unwinder.remember_tstate_for_interpreter(interp_a, tstate_a);
        unwinder.remember_tstate_for_interpreter(interp_b, tstate_b);

        assert_eq!(
            unwinder.predicted_tstate_for_interpreter(interp_a),
            Some(tstate_a)
        );
        assert_eq!(
            unwinder.predicted_tstate_for_interpreter(interp_b),
            Some(tstate_b)
        );

        unwinder.disable_frame_cache();

        assert_eq!(unwinder.predicted_tstate_for_interpreter(interp_a), None);
        assert_eq!(unwinder.predicted_tstate_for_interpreter(interp_b), None);
    }
}

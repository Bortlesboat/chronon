//! Unified unwinder abstraction for executable workflows.

use crate::profiler::PythonVersion;
use chronon::{
    HybridUnwinder, InitializedHybridUnwinder, InitializedPythonUnwinder, PythonUnwinder, Result,
    ThreadSample, ThreadSelection, UnwinderConfig, UnwinderStats,
};
use chronon_native_engine::ThreadCapture;
use chronon_process::Process;
#[cfg(target_os = "linux")]
use chronon_unwind::CoreNativeOnlyUnwinder;
use chronon_unwind::NativeOnlyUnwinder;
use chronon_unwind::{Initialized, RemoteUnwinder};

/// Trait for initialized unwinders that can perform stack trace collection.
pub trait InitUnwinder {
    /// Collect thread stacks and native stop issues for one dump attempt.
    fn get_dump_stack_trace(&mut self) -> Result<Vec<chronon_unwind::DumpInterpreterResult>>;
    /// Visit each thread sample while its borrowed frame storage remains valid.
    fn for_each_thread_sample<F>(&mut self, callback: F) -> Result<()>
    where
        F: FnMut(ThreadSample<'_>) -> Result<()>;
    /// Native-only unwinders return `0.0.0`.
    fn python_version(&self) -> std::result::Result<PythonVersion, chronon::Error>;
    /// Get the target process ID.
    fn pid(&self) -> i32;
}

/// Uninitialized unwinder enum - can be Python-only, Live (with native), or native-only.
pub enum AnyUnwinder {
    Python(Box<PythonUnwinder>),
    Hybrid(Box<HybridUnwinder>),
    NativeOnly(Box<NativeOnlyUnwinder>),
}

/// Initialized unwinder enum - result of calling `init()` on `AnyUnwinder`.
pub enum InitializedAnyUnwinder {
    Python(Box<InitializedPythonUnwinder>),
    Hybrid(Box<InitializedHybridUnwinder>),
    NativeOnly(Box<NativeOnlyUnwinder>),
}

macro_rules! dispatch {
    ($target:expr, |$unwinder:ident| $call:expr) => {
        match $target {
            InitializedAnyUnwinder::Python($unwinder) => $call,
            InitializedAnyUnwinder::Hybrid($unwinder) => $call,
            InitializedAnyUnwinder::NativeOnly($unwinder) => $call,
        }
    };
}

impl InitializedAnyUnwinder {
    pub fn get_stack_trace(&mut self) -> Result<Vec<chronon::InterpreterResult>> {
        match self {
            Self::Python(u) => u.get_stack_trace(),
            Self::Hybrid(u) => u.get_stack_trace(),
            Self::NativeOnly(_) => Err(chronon::Error::NativeCaptureDisabled),
        }
    }
    pub fn sampling_python_version(&self) -> (u32, u32, u32) {
        let offsets = match self {
            Self::Python(u) => u.debug_offsets(),
            Self::Hybrid(u) => u.debug_offsets(),
            Self::NativeOnly(_) => return (0, 0, 0),
        };
        (
            offsets.major_version(),
            offsets.minor_version(),
            offsets.micro_version(),
        )
    }

    pub fn frame_cache_stats(&self) -> Option<&chronon::FrameCacheStats> {
        match self {
            InitializedAnyUnwinder::Python(u) => u.frame_cache_stats(),
            InitializedAnyUnwinder::Hybrid(u) => u.frame_cache_stats(),
            InitializedAnyUnwinder::NativeOnly(_) => None,
        }
    }

    pub fn get_stats(&self) -> Result<&UnwinderStats> {
        dispatch!(self, |u| u.get_stats())
    }

    pub fn supports_exception_detection(&self) -> bool {
        match self {
            InitializedAnyUnwinder::Python(u) => u.debug_offsets().supports_exception_detection(),
            InitializedAnyUnwinder::Hybrid(u) => u.debug_offsets().supports_exception_detection(),
            InitializedAnyUnwinder::NativeOnly(_) => false,
        }
    }

    pub fn deferred_native_setup(&self) -> Option<chronon_unwind::DeferredNativeSetup> {
        match self {
            InitializedAnyUnwinder::Hybrid(unwinder) => unwinder.deferred_native_setup(),
            InitializedAnyUnwinder::NativeOnly(unwinder) => Some(unwinder.deferred_native_setup()),
            InitializedAnyUnwinder::Python(_) => None,
        }
    }

    /// Capture reusable raw native inputs for processing on another thread.
    pub fn capture_deferred_batch(
        &mut self,
        state: &mut chronon_unwind::DeferredCaptureState,
        reuse: chronon_unwind::CapturedSampleBatch,
    ) -> (chronon_unwind::CapturedSampleBatch, u32, Result<()>) {
        match self {
            InitializedAnyUnwinder::Hybrid(unwinder) => {
                unwinder.capture_deferred_batch(state, reuse)
            }
            InitializedAnyUnwinder::NativeOnly(unwinder) => {
                unwinder.capture_deferred_batch(state, reuse)
            }
            InitializedAnyUnwinder::Python(_) => {
                (reuse, 0, Err(chronon::Error::NativeCaptureDisabled))
            }
        }
    }

    /// Merge worker-side native processing counters into unwinder statistics.
    pub fn record_deferred_symbolization(&mut self, stats: chronon_unwind::NativeProcessorStats) {
        match self {
            Self::Hybrid(unwinder) => unwinder.record_deferred_symbolization(stats),
            Self::NativeOnly(unwinder) => unwinder.record_deferred_symbolization(stats),
            Self::Python(_) => {}
        }
    }

    #[must_use]
    pub fn allows_exec_transitions(&self) -> bool {
        matches!(self, InitializedAnyUnwinder::NativeOnly(_))
    }

    /// Reset native-only state after the target changes executable image.
    pub fn handle_exec_transition(&mut self) -> Result<()> {
        if let InitializedAnyUnwinder::NativeOnly(unwinder) = self {
            unwinder.handle_exec_transition()?;
        }
        Ok(())
    }

    pub fn detach_and_take_root_process_exit(
        &mut self,
    ) -> Result<Option<chronon_suspend::ProcessExit>> {
        dispatch!(self, |u| u.detach_and_take_root_process_exit())
    }

    #[cfg(target_os = "linux")]
    pub fn detach(&mut self) -> Result<()> {
        dispatch!(self, |u| u.detach())
    }

    #[cfg(target_os = "linux")]
    pub fn release_outstanding_stops(&mut self) -> Result<()> {
        dispatch!(self, |u| u.release_outstanding_stops())
    }

    #[cfg(target_os = "linux")]
    pub fn drain_and_release_outstanding_stops(&mut self) -> Result<()> {
        dispatch!(self, |u| u.drain_and_release_outstanding_stops())
    }

    /// Code-table statistics, when Python unwinding is active.
    pub fn code_table_stats(&self) -> Option<&chronon::CodeTableStats> {
        match self {
            InitializedAnyUnwinder::Python(u) => Some(u.code_table_stats()),
            InitializedAnyUnwinder::Hybrid(u) => Some(u.code_table_stats()),
            InitializedAnyUnwinder::NativeOnly(_) => None,
        }
    }

    pub fn interner_stats(&self) -> Option<&chronon::InternerStats> {
        match self {
            InitializedAnyUnwinder::Python(u) => Some(u.interner_stats()),
            InitializedAnyUnwinder::Hybrid(u) => Some(u.interner_stats()),
            InitializedAnyUnwinder::NativeOnly(_) => None,
        }
    }

    /// TLBC cache statistics, present only for free-threaded Python runtimes.
    pub fn tlbc_cache_stats(&self) -> Option<&chronon::TLBCCacheStats> {
        match self {
            InitializedAnyUnwinder::Python(u) => u.tlbc_cache_stats(),
            InitializedAnyUnwinder::Hybrid(u) => u.tlbc_cache_stats(),
            InitializedAnyUnwinder::NativeOnly(_) => None,
        }
    }

    /// Native unwinder statistics, when native unwinding is active.
    pub fn native_unwinder_stats(&self) -> Option<&chronon::NativeUnwinderStats> {
        match self {
            InitializedAnyUnwinder::Python(_) => None,
            InitializedAnyUnwinder::Hybrid(u) => u.native_unwinder_stats(),
            InitializedAnyUnwinder::NativeOnly(u) => Some(u.native_unwinder_stats()),
        }
    }
}

impl AnyUnwinder {
    pub fn create(pid: i32, config: UnwinderConfig) -> Result<Self> {
        Self::create_with_hybrid(pid, config, HybridUnwinder::attach_with_config)
    }

    pub fn create_deferred(pid: i32, config: UnwinderConfig) -> Result<Self> {
        Self::create_with_hybrid(pid, config, HybridUnwinder::attach_deferred_with_config)
    }

    fn create_with_hybrid(
        pid: i32,
        config: UnwinderConfig,
        attach: fn(i32, UnwinderConfig) -> Result<HybridUnwinder>,
    ) -> Result<Self> {
        if config.native.enabled {
            #[cfg(all(target_os = "linux", feature = "cli"))]
            crate::profiler::gsym_cache::start_for(config.native.engine.symbolization_mode, false);
            Ok(AnyUnwinder::Hybrid(Box::new(attach(pid, config)?)))
        } else {
            Ok(AnyUnwinder::Python(Box::new(PythonUnwinder::with_config(
                pid, config,
            )?)))
        }
    }

    /// Create a native-only unwinder for non-Python processes.
    ///
    /// # Errors
    /// Returns an error if attaching or creating the native unwinder fails.
    pub fn create_native_only(pid: i32, config: UnwinderConfig) -> Result<Self> {
        Self::create_with_native_only(pid, config, NativeOnlyUnwinder::new)
    }

    pub fn create_native_only_deferred(pid: i32, config: UnwinderConfig) -> Result<Self> {
        Self::create_with_native_only(pid, config, NativeOnlyUnwinder::new_deferred)
    }

    fn create_with_native_only(
        pid: i32,
        config: UnwinderConfig,
        create: fn(i32, UnwinderConfig) -> Result<NativeOnlyUnwinder>,
    ) -> Result<Self> {
        #[cfg(all(target_os = "linux", feature = "cli"))]
        crate::profiler::gsym_cache::start_for(config.native.engine.symbolization_mode, false);
        Ok(AnyUnwinder::NativeOnly(Box::new(create(pid, config)?)))
    }

    pub fn init(self, selection: ThreadSelection) -> Result<InitializedAnyUnwinder> {
        match self {
            AnyUnwinder::Python(u) => {
                Ok(InitializedAnyUnwinder::Python(Box::new(u.init(selection)?)))
            }
            AnyUnwinder::Hybrid(u) => {
                Ok(InitializedAnyUnwinder::Hybrid(Box::new(u.init(selection)?)))
            }
            AnyUnwinder::NativeOnly(mut u) => {
                u.init()?;
                Ok(InitializedAnyUnwinder::NativeOnly(u))
            }
        }
    }
}

impl InitUnwinder for InitializedAnyUnwinder {
    fn get_dump_stack_trace(&mut self) -> Result<Vec<chronon_unwind::DumpInterpreterResult>> {
        dispatch!(self, |u| InitUnwinder::get_dump_stack_trace(u.as_mut()))
    }

    fn for_each_thread_sample<F>(&mut self, callback: F) -> Result<()>
    where
        F: FnMut(ThreadSample<'_>) -> Result<()>,
    {
        dispatch!(self, |u| u.for_each_thread_sample(callback))
    }

    fn python_version(&self) -> std::result::Result<PythonVersion, chronon::Error> {
        dispatch!(self, |u| InitUnwinder::python_version(u.as_ref()))
    }

    fn pid(&self) -> i32 {
        dispatch!(self, |u| InitUnwinder::pid(u.as_ref()))
    }
}

impl<C: ThreadCapture> InitUnwinder for RemoteUnwinder<Process, C, Initialized> {
    fn get_dump_stack_trace(&mut self) -> Result<Vec<chronon_unwind::DumpInterpreterResult>> {
        RemoteUnwinder::get_dump_stack_trace(self)
    }

    fn for_each_thread_sample<F>(&mut self, callback: F) -> Result<()>
    where
        F: FnMut(ThreadSample<'_>) -> Result<()>,
    {
        RemoteUnwinder::for_each_thread_sample(self, callback)
    }

    fn python_version(&self) -> std::result::Result<PythonVersion, chronon::Error> {
        PythonVersion::try_from(RemoteUnwinder::python_version(self))
    }

    fn pid(&self) -> i32 {
        RemoteUnwinder::pid(self)
    }
}

macro_rules! impl_native_only_init_unwinder {
    ($unwinder:ty, $pid:expr) => {
        impl InitUnwinder for $unwinder {
            fn get_dump_stack_trace(
                &mut self,
            ) -> Result<Vec<chronon_unwind::DumpInterpreterResult>> {
                Ok(Vec::new())
            }

            fn for_each_thread_sample<F>(&mut self, callback: F) -> Result<()>
            where
                F: FnMut(ThreadSample<'_>) -> Result<()>,
            {
                self.sample_all_threads(callback)
            }

            fn python_version(&self) -> std::result::Result<PythonVersion, chronon::Error> {
                Ok(PythonVersion::default())
            }

            fn pid(&self) -> i32 {
                ($pid)(self)
            }
        }
    };
}

impl_native_only_init_unwinder!(NativeOnlyUnwinder, |unwinder: &NativeOnlyUnwinder| {
    unwinder.pid
});

#[cfg(target_os = "linux")]
impl_native_only_init_unwinder!(
    CoreNativeOnlyUnwinder,
    |_unwinder: &CoreNativeOnlyUnwinder| 0
);

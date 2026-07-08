//! Unified unwinder abstraction for CLI commands.

use chronon::ProfilingMode;
use chronon::{
    FrameCache, HybridUnwinder, InitializedHybridUnwinder, InitializedPythonUnwinder,
    InterpreterResult, PythonUnwinder, Result, ThreadSample, ThreadSelection, UnwinderConfig,
    UnwinderStats,
};
use chronon_process::ThreadCapture;
use chronon_unwind::unwinder::{Initialized, NativeState, RemoteUnwinder, Uninitialized};
use chronon_unwind::Process;

#[cfg(target_os = "linux")]
use super::native_unwinder::CoreNativeOnlyUnwinder;
use super::native_unwinder::NativeOnlyUnwinder;

/// Trait for uninitialized unwinders that can be initialized.
pub trait UninitUnwinder: Sized {
    /// The initialized version of this unwinder.
    type Initialized: InitUnwinder;

    /// Initialize the unwinder and return an initialized version.
    ///
    /// # Errors
    /// Returns an error if initialization fails.
    fn init(self, selection: ThreadSelection) -> Result<Self::Initialized>;
}

/// Trait for initialized unwinders that can perform stack trace collection.
pub trait InitUnwinder {
    fn get_stack_trace(&mut self) -> Result<Vec<InterpreterResult>>;
    fn for_each_thread_sample<F>(&mut self, callback: F) -> Result<()>
    where
        F: FnMut(ThreadSample<'_>) -> Result<()>;
    fn frame_cache(&self) -> Option<&FrameCache>;
    fn get_stats(&self) -> Result<&UnwinderStats>;
    /// Sample-error counters, always available (independent of `collect_stats`).
    fn error_stats(&self) -> &chronon::SampleErrorStats;
    fn python_version(&self) -> Result<super::PythonVersion>;
    fn supports_exception_detection(&self) -> bool;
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

impl InitializedAnyUnwinder {
    #[must_use]
    pub(crate) fn allows_exec_transitions(&self) -> bool {
        matches!(self, InitializedAnyUnwinder::NativeOnly(_))
    }

    pub(crate) fn detach_and_take_root_process_exit(
        &mut self,
    ) -> Result<Option<chronon_suspend::ProcessExit>> {
        match self {
            InitializedAnyUnwinder::Python(u) => u.detach_and_take_root_process_exit(),
            InitializedAnyUnwinder::Hybrid(u) => u.detach_and_take_root_process_exit(),
            InitializedAnyUnwinder::NativeOnly(u) => u.detach_and_take_root_process_exit(),
        }
    }

    /// Code-object cache statistics, when Python unwinding is active.
    pub(crate) fn code_object_cache_stats(&self) -> Option<&chronon::CodeObjectCacheStats> {
        match self {
            InitializedAnyUnwinder::Python(u) => Some(u.code_object_cache().stats()),
            InitializedAnyUnwinder::Hybrid(u) => Some(u.code_object_cache().stats()),
            InitializedAnyUnwinder::NativeOnly(_) => None,
        }
    }

    /// TLBC cache statistics, present only for free-threaded Python runtimes.
    pub(crate) fn tlbc_cache_stats(&self) -> Option<&chronon::TLBCCacheStats> {
        match self {
            InitializedAnyUnwinder::Python(u) => u.tlbc_cache().map(|c| c.stats()),
            InitializedAnyUnwinder::Hybrid(u) => u.tlbc_cache().map(|c| c.stats()),
            InitializedAnyUnwinder::NativeOnly(_) => None,
        }
    }

    /// Native unwinder statistics, when native unwinding is active.
    pub(crate) fn native_unwinder_stats(&self) -> Option<&chronon::NativeUnwinderStats> {
        match self {
            InitializedAnyUnwinder::Python(_) => None,
            InitializedAnyUnwinder::Hybrid(u) => {
                u.native_unwinder_opt().map(chronon::NativeUnwinder::stats)
            }
            InitializedAnyUnwinder::NativeOnly(u) => Some(u.native_unwinder_stats()),
        }
    }
}

impl AnyUnwinder {
    pub fn create(pid: i32, config: UnwinderConfig) -> Result<Self> {
        if config.native.enabled {
            Ok(AnyUnwinder::Hybrid(Box::new(
                HybridUnwinder::attach_with_config(pid, config)?,
            )))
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
    pub fn create_native_only(
        pid: i32,
        mode: ProfilingMode,
        native_config: chronon::NativeUnwindConfig,
        collect_stats: bool,
    ) -> Result<Self> {
        Ok(AnyUnwinder::NativeOnly(Box::new(NativeOnlyUnwinder::new(
            pid,
            mode,
            native_config,
            collect_stats,
        )?)))
    }
}

impl UninitUnwinder for AnyUnwinder {
    type Initialized = InitializedAnyUnwinder;

    fn init(self, selection: ThreadSelection) -> Result<Self::Initialized> {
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
    fn get_stack_trace(&mut self) -> Result<Vec<InterpreterResult>> {
        match self {
            InitializedAnyUnwinder::Python(u) => u.get_stack_trace(),
            InitializedAnyUnwinder::Hybrid(u) => u.get_stack_trace(),
            InitializedAnyUnwinder::NativeOnly(u) => InitUnwinder::get_stack_trace(u.as_mut()),
        }
    }

    fn for_each_thread_sample<F>(&mut self, callback: F) -> Result<()>
    where
        F: FnMut(ThreadSample<'_>) -> Result<()>,
    {
        match self {
            InitializedAnyUnwinder::Python(u) => u.for_each_thread_sample(callback),
            InitializedAnyUnwinder::Hybrid(u) => u.for_each_thread_sample(callback),
            InitializedAnyUnwinder::NativeOnly(u) => u.for_each_thread_sample(callback),
        }
    }

    fn frame_cache(&self) -> Option<&FrameCache> {
        match self {
            InitializedAnyUnwinder::Python(u) => u.frame_cache(),
            InitializedAnyUnwinder::Hybrid(u) => u.frame_cache(),
            InitializedAnyUnwinder::NativeOnly(u) => u.frame_cache(),
        }
    }

    fn get_stats(&self) -> Result<&UnwinderStats> {
        match self {
            InitializedAnyUnwinder::Python(u) => u.get_stats(),
            InitializedAnyUnwinder::Hybrid(u) => u.get_stats(),
            InitializedAnyUnwinder::NativeOnly(u) => u.get_stats(),
        }
    }

    fn error_stats(&self) -> &chronon::SampleErrorStats {
        match self {
            InitializedAnyUnwinder::Python(u) => u.error_stats(),
            InitializedAnyUnwinder::Hybrid(u) => u.error_stats(),
            InitializedAnyUnwinder::NativeOnly(u) => InitUnwinder::error_stats(u.as_ref()),
        }
    }

    fn python_version(&self) -> Result<super::PythonVersion> {
        match self {
            InitializedAnyUnwinder::Python(u) => InitUnwinder::python_version(u.as_ref()),
            InitializedAnyUnwinder::Hybrid(u) => InitUnwinder::python_version(u.as_ref()),
            InitializedAnyUnwinder::NativeOnly(u) => InitUnwinder::python_version(u.as_ref()),
        }
    }

    fn supports_exception_detection(&self) -> bool {
        match self {
            InitializedAnyUnwinder::Python(u) => u.debug_offsets().supports_exception_detection(),
            InitializedAnyUnwinder::Hybrid(u) => u.debug_offsets().supports_exception_detection(),
            InitializedAnyUnwinder::NativeOnly(_) => false,
        }
    }

    fn pid(&self) -> i32 {
        match self {
            InitializedAnyUnwinder::Python(u) => u.pid(),
            InitializedAnyUnwinder::Hybrid(u) => u.pid(),
            InitializedAnyUnwinder::NativeOnly(u) => InitUnwinder::pid(u.as_ref()),
        }
    }
}

impl<C: ThreadCapture, N: NativeState> UninitUnwinder
    for RemoteUnwinder<Process, C, Uninitialized, N>
{
    type Initialized = RemoteUnwinder<Process, C, Initialized, N>;

    fn init(self, selection: ThreadSelection) -> Result<Self::Initialized> {
        RemoteUnwinder::init(self, selection)
    }
}

impl<C: ThreadCapture, N: NativeState> InitUnwinder for RemoteUnwinder<Process, C, Initialized, N> {
    fn get_stack_trace(&mut self) -> Result<Vec<InterpreterResult>> {
        RemoteUnwinder::get_stack_trace(self)
    }

    fn for_each_thread_sample<F>(&mut self, callback: F) -> Result<()>
    where
        F: FnMut(ThreadSample<'_>) -> Result<()>,
    {
        RemoteUnwinder::for_each_thread_sample(self, callback)
    }

    fn frame_cache(&self) -> Option<&FrameCache> {
        RemoteUnwinder::frame_cache(self)
    }

    fn get_stats(&self) -> Result<&UnwinderStats> {
        RemoteUnwinder::get_stats(self)
    }

    fn error_stats(&self) -> &chronon::SampleErrorStats {
        RemoteUnwinder::error_stats(self)
    }

    fn python_version(&self) -> Result<super::PythonVersion> {
        super::PythonVersion::try_from(RemoteUnwinder::python_version(self))
    }

    fn supports_exception_detection(&self) -> bool {
        self.debug_offsets().supports_exception_detection()
    }

    fn pid(&self) -> i32 {
        RemoteUnwinder::pid(self)
    }
}

macro_rules! impl_native_only_init_unwinder {
    ($unwinder:ty, $pid:expr) => {
        impl InitUnwinder for $unwinder {
            fn get_stack_trace(&mut self) -> Result<Vec<InterpreterResult>> {
                Ok(Vec::new())
            }

            fn for_each_thread_sample<F>(&mut self, mut callback: F) -> Result<()>
            where
                F: FnMut(ThreadSample<'_>) -> Result<()>,
            {
                self.sample_all_threads(|thread_id, frames, status| {
                    callback(ThreadSample {
                        interpreter_id: None,
                        thread_id,
                        status,
                        frames,
                        incomplete_reason: None,
                    })
                })
            }

            fn frame_cache(&self) -> Option<&FrameCache> {
                None
            }

            fn get_stats(&self) -> Result<&UnwinderStats> {
                <$unwinder>::get_stats(self)
            }

            fn error_stats(&self) -> &chronon::SampleErrorStats {
                &self.stats.error_stats
            }

            fn python_version(&self) -> Result<super::PythonVersion> {
                Ok(super::PythonVersion::default())
            }

            fn supports_exception_detection(&self) -> bool {
                false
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

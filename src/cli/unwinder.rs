//! Unified unwinder abstraction for CLI commands.

use chronon::{
    HybridUnwinder, InitializedHybridUnwinder, InitializedPythonUnwinder, InterpreterResult,
    PythonUnwinder, Result, ThreadSample, ThreadSelection, UnwinderConfig, UnwinderStats,
};
use chronon_process::{Process, ThreadCapture};
use chronon_unwind::{Initialized, RemoteUnwinder};
use colored::Colorize;

#[cfg(target_os = "linux")]
use super::native_unwinder::CoreNativeOnlyUnwinder;
use super::native_unwinder::NativeOnlyUnwinder;
use super::output::{internal_subprocess_profiler_active, symbols, write_status_line};

/// Trait for initialized unwinders that can perform stack trace collection.
pub(super) trait InitUnwinder {
    fn get_stack_trace(&mut self) -> Result<Vec<InterpreterResult>>;
    fn for_each_thread_sample<F>(&mut self, callback: F) -> Result<()>
    where
        F: FnMut(ThreadSample<'_>) -> Result<()>;
    fn frame_cache_stats(&self) -> Option<&chronon::FrameCacheStats>;
    fn get_stats(&self) -> Result<&UnwinderStats>;
    fn python_version(&self) -> Result<super::PythonVersion>;
    fn supports_exception_detection(&self) -> bool;
    /// Get the target process ID.
    fn pid(&self) -> i32;
}

/// Uninitialized unwinder enum - can be Python-only, Live (with native), or native-only.
pub(super) enum AnyUnwinder {
    Python(Box<PythonUnwinder>),
    Hybrid(Box<HybridUnwinder>),
    NativeOnly(Box<NativeOnlyUnwinder>),
}

/// Initialized unwinder enum - result of calling `init()` on `AnyUnwinder`.
pub(super) enum InitializedAnyUnwinder {
    Python(Box<InitializedPythonUnwinder>),
    Hybrid(Box<InitializedHybridUnwinder>),
    NativeOnly(Box<NativeOnlyUnwinder>),
}

/// Run the same expression against whichever unwinder is held, for the calls
/// that read the same on all three. The methods that still match by hand below
/// are the ones where native-only genuinely answers differently.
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
    #[must_use]
    pub(super) fn allows_exec_transitions(&self) -> bool {
        matches!(self, InitializedAnyUnwinder::NativeOnly(_))
    }

    pub(super) fn handle_exec_transition(&mut self) -> Result<()> {
        if let InitializedAnyUnwinder::NativeOnly(unwinder) = self {
            unwinder.handle_exec_transition()?;
        }
        Ok(())
    }

    pub(super) fn detach_and_take_root_process_exit(
        &mut self,
    ) -> Result<Option<chronon_suspend::ProcessExit>> {
        dispatch!(self, |u| u.detach_and_take_root_process_exit())
    }

    #[cfg(target_os = "linux")]
    pub(super) fn release_outstanding_stops(&mut self) -> Result<()> {
        dispatch!(self, |u| u.release_outstanding_stops())
    }

    /// Code-object cache statistics, when Python unwinding is active.
    pub(super) fn code_object_cache_stats(&self) -> Option<&chronon::CodeObjectCacheStats> {
        match self {
            InitializedAnyUnwinder::Python(u) => Some(u.code_object_cache_stats()),
            InitializedAnyUnwinder::Hybrid(u) => Some(u.code_object_cache_stats()),
            InitializedAnyUnwinder::NativeOnly(_) => None,
        }
    }

    /// TLBC cache statistics, present only for free-threaded Python runtimes.
    pub(super) fn tlbc_cache_stats(&self) -> Option<&chronon::TLBCCacheStats> {
        match self {
            InitializedAnyUnwinder::Python(u) => u.tlbc_cache_stats(),
            InitializedAnyUnwinder::Hybrid(u) => u.tlbc_cache_stats(),
            InitializedAnyUnwinder::NativeOnly(_) => None,
        }
    }

    /// Native unwinder statistics, when native unwinding is active.
    pub(super) fn native_unwinder_stats(&self) -> Option<&chronon::NativeUnwinderStats> {
        match self {
            InitializedAnyUnwinder::Python(_) => None,
            InitializedAnyUnwinder::Hybrid(u) => u.native_unwinder_stats(),
            InitializedAnyUnwinder::NativeOnly(u) => Some(u.native_unwinder_stats()),
        }
    }
}

impl AnyUnwinder {
    pub(super) fn create(pid: i32, config: UnwinderConfig) -> Result<Self> {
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
    pub(super) fn create_native_only(pid: i32, config: UnwinderConfig) -> Result<Self> {
        Ok(AnyUnwinder::NativeOnly(Box::new(NativeOnlyUnwinder::new(
            pid, config,
        )?)))
    }

    pub(super) fn init(self, selection: ThreadSelection) -> Result<InitializedAnyUnwinder> {
        let has_native = matches!(&self, AnyUnwinder::Hybrid(_) | AnyUnwinder::NativeOnly(_));
        if has_native && !internal_subprocess_profiler_active() {
            write_status_line(format_args!(
                "{} Initializing native profiling and warming metadata...",
                symbols::BULLET.cyan()
            ));
        }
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
        dispatch!(self, |u| InitUnwinder::get_stack_trace(u.as_mut()))
    }

    fn for_each_thread_sample<F>(&mut self, callback: F) -> Result<()>
    where
        F: FnMut(ThreadSample<'_>) -> Result<()>,
    {
        dispatch!(self, |u| u.for_each_thread_sample(callback))
    }

    fn frame_cache_stats(&self) -> Option<&chronon::FrameCacheStats> {
        match self {
            InitializedAnyUnwinder::Python(u) => u.frame_cache_stats(),
            InitializedAnyUnwinder::Hybrid(u) => u.frame_cache_stats(),
            InitializedAnyUnwinder::NativeOnly(_) => None,
        }
    }

    fn get_stats(&self) -> Result<&UnwinderStats> {
        dispatch!(self, |u| u.get_stats())
    }

    fn python_version(&self) -> Result<super::PythonVersion> {
        dispatch!(self, |u| InitUnwinder::python_version(u.as_ref()))
    }

    fn supports_exception_detection(&self) -> bool {
        match self {
            InitializedAnyUnwinder::Python(u) => u.debug_offsets().supports_exception_detection(),
            InitializedAnyUnwinder::Hybrid(u) => u.debug_offsets().supports_exception_detection(),
            InitializedAnyUnwinder::NativeOnly(_) => false,
        }
    }

    fn pid(&self) -> i32 {
        dispatch!(self, |u| InitUnwinder::pid(u.as_ref()))
    }
}

impl<C: ThreadCapture> InitUnwinder for RemoteUnwinder<Process, C, Initialized> {
    fn get_stack_trace(&mut self) -> Result<Vec<InterpreterResult>> {
        RemoteUnwinder::get_stack_trace(self)
    }

    fn for_each_thread_sample<F>(&mut self, callback: F) -> Result<()>
    where
        F: FnMut(ThreadSample<'_>) -> Result<()>,
    {
        RemoteUnwinder::for_each_thread_sample(self, callback)
    }

    fn frame_cache_stats(&self) -> Option<&chronon::FrameCacheStats> {
        RemoteUnwinder::frame_cache_stats(self)
    }

    fn get_stats(&self) -> Result<&UnwinderStats> {
        RemoteUnwinder::get_stats(self)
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
                #[cfg(target_os = "linux")]
                return self.sample_all_threads(
                    |thread_id, frames, status, stop_state, syscall, syscall_description| {
                        callback(ThreadSample {
                            interpreter_id: None,
                            thread_id,
                            status,
                            frames,
                            incomplete_reason: None,
                            stop_state,
                            syscall,
                            syscall_description,
                        })
                    },
                );
                #[cfg(target_os = "macos")]
                self.sample_all_threads(|thread_id, frames, status, stop_state| {
                    callback(ThreadSample {
                        interpreter_id: None,
                        thread_id,
                        status,
                        frames,
                        incomplete_reason: None,
                        stop_state,
                    })
                })
            }

            fn frame_cache_stats(&self) -> Option<&chronon::FrameCacheStats> {
                None
            }

            fn get_stats(&self) -> Result<&UnwinderStats> {
                <$unwinder>::get_stats(self)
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

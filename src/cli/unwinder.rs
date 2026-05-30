//! Unified unwinder abstraction for CLI commands.

use chronon::python::stack::ThreadStatus;
#[cfg(feature = "native")]
use chronon::ProfilingMode;
#[cfg(target_os = "linux")]
use chronon::{
    CoreFileUnwinder, HybridCoreFileUnwinder, InitializedCoreFileUnwinder,
    InitializedHybridCoreFileUnwinder,
};
use chronon::{
    FrameCache, HybridUnwinder, InitializedHybridUnwinder, InitializedPythonUnwinder,
    InterpreterResult, PythonUnwinder, Result, ThreadSelection, UnwinderConfig, UnwinderStats,
};

use chronon::types::FrameList;

#[cfg(all(feature = "native", target_os = "linux"))]
use super::native_unwinder::CoreNativeOnlyUnwinder;
#[cfg(feature = "native")]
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
    fn for_each_thread_stack<F>(&mut self, callback: F) -> Result<()>
    where
        F: FnMut(u64, &FrameList, ThreadStatus) -> Result<()>;
    fn frame_cache(&self) -> Option<&FrameCache>;
    fn get_stats(&self) -> Result<&UnwinderStats>;
    /// Sample-error counters, always available (independent of `collect_stats`).
    fn error_stats(&self) -> &chronon::SampleErrorStats;
    fn python_version(&self) -> (u8, u8, u8);
    fn supports_exception_detection(&self) -> bool;
    /// Get the target process ID.
    fn pid(&self) -> i32;
}

/// Uninitialized unwinder enum - can be Python-only, Live (with native), or native-only.
pub enum AnyUnwinder {
    Python(PythonUnwinder),
    Hybrid(HybridUnwinder),
    #[cfg(feature = "native")]
    NativeOnly(NativeOnlyUnwinder),
}

/// Initialized unwinder enum - result of calling `init()` on `AnyUnwinder`.
pub enum InitializedAnyUnwinder {
    Python(InitializedPythonUnwinder),
    Hybrid(InitializedHybridUnwinder),
    #[cfg(feature = "native")]
    NativeOnly(NativeOnlyUnwinder),
}

impl InitializedAnyUnwinder {
    #[must_use]
    pub(crate) fn allows_exec_transitions(&self) -> bool {
        #[cfg(feature = "native")]
        {
            matches!(self, InitializedAnyUnwinder::NativeOnly(_))
        }

        #[cfg(not(feature = "native"))]
        {
            false
        }
    }

    pub(crate) fn detach_and_take_root_process_exit(
        &mut self,
    ) -> Option<chronon_suspend::ProcessExit> {
        match self {
            InitializedAnyUnwinder::Python(u) => u.detach_and_take_root_process_exit(),
            InitializedAnyUnwinder::Hybrid(u) => u.detach_and_take_root_process_exit(),
            #[cfg(feature = "native")]
            InitializedAnyUnwinder::NativeOnly(u) => u.detach_and_take_root_process_exit(),
        }
    }

    /// Code-object cache statistics, when Python unwinding is active.
    pub(crate) fn code_object_cache_stats(&self) -> Option<&chronon::CodeObjectCacheStats> {
        match self {
            InitializedAnyUnwinder::Python(u) => Some(u.code_object_cache().stats()),
            InitializedAnyUnwinder::Hybrid(u) => Some(u.code_object_cache().stats()),
            #[cfg(feature = "native")]
            InitializedAnyUnwinder::NativeOnly(_) => None,
        }
    }

    /// TLBC cache statistics, present only for free-threaded Python runtimes.
    pub(crate) fn tlbc_cache_stats(&self) -> Option<&chronon::TLBCCacheStats> {
        match self {
            InitializedAnyUnwinder::Python(u) => u.tlbc_cache().map(|c| c.stats()),
            InitializedAnyUnwinder::Hybrid(u) => u.tlbc_cache().map(|c| c.stats()),
            #[cfg(feature = "native")]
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
            #[cfg(feature = "native")]
            InitializedAnyUnwinder::NativeOnly(u) => Some(u.native_unwinder_stats()),
        }
    }
}

impl AnyUnwinder {
    pub fn create(pid: i32, config: UnwinderConfig) -> Result<Self> {
        if config.native_enabled() {
            Ok(AnyUnwinder::Hybrid(HybridUnwinder::attach_with_config(
                pid, config,
            )?))
        } else {
            Ok(AnyUnwinder::Python(PythonUnwinder::with_config(
                pid, config,
            )?))
        }
    }

    /// Create a native-only unwinder for non-Python processes.
    ///
    /// # Errors
    /// Returns an error if attaching or creating the native unwinder fails.
    #[cfg(feature = "native")]
    pub fn create_native_only(
        pid: i32,
        mode: ProfilingMode,
        native_config: chronon::NativeUnwindConfig,
        collect_stats: bool,
    ) -> Result<Self> {
        Ok(AnyUnwinder::NativeOnly(NativeOnlyUnwinder::new(
            pid,
            mode,
            native_config,
            collect_stats,
        )?))
    }
}

impl UninitUnwinder for AnyUnwinder {
    type Initialized = InitializedAnyUnwinder;

    fn init(self, selection: ThreadSelection) -> Result<Self::Initialized> {
        match self {
            AnyUnwinder::Python(u) => Ok(InitializedAnyUnwinder::Python(u.init(selection)?)),
            AnyUnwinder::Hybrid(u) => Ok(InitializedAnyUnwinder::Hybrid(u.init(selection)?)),
            #[cfg(feature = "native")]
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
            #[cfg(feature = "native")]
            InitializedAnyUnwinder::NativeOnly(u) => InitUnwinder::get_stack_trace(u),
        }
    }

    fn for_each_thread_stack<F>(&mut self, callback: F) -> Result<()>
    where
        F: FnMut(u64, &FrameList, ThreadStatus) -> Result<()>,
    {
        match self {
            InitializedAnyUnwinder::Python(u) => u.for_each_thread_stack(callback),
            InitializedAnyUnwinder::Hybrid(u) => u.for_each_thread_stack(callback),
            #[cfg(feature = "native")]
            InitializedAnyUnwinder::NativeOnly(u) => u.for_each_thread_stack(callback),
        }
    }

    fn frame_cache(&self) -> Option<&FrameCache> {
        match self {
            InitializedAnyUnwinder::Python(u) => u.frame_cache(),
            InitializedAnyUnwinder::Hybrid(u) => u.frame_cache(),
            #[cfg(feature = "native")]
            InitializedAnyUnwinder::NativeOnly(u) => u.frame_cache(),
        }
    }

    fn get_stats(&self) -> Result<&UnwinderStats> {
        match self {
            InitializedAnyUnwinder::Python(u) => u.get_stats(),
            InitializedAnyUnwinder::Hybrid(u) => u.get_stats(),
            #[cfg(feature = "native")]
            InitializedAnyUnwinder::NativeOnly(u) => u.get_stats(),
        }
    }

    fn error_stats(&self) -> &chronon::SampleErrorStats {
        match self {
            InitializedAnyUnwinder::Python(u) => u.error_stats(),
            InitializedAnyUnwinder::Hybrid(u) => u.error_stats(),
            #[cfg(feature = "native")]
            InitializedAnyUnwinder::NativeOnly(u) => InitUnwinder::error_stats(u),
        }
    }

    fn python_version(&self) -> (u8, u8, u8) {
        match self {
            InitializedAnyUnwinder::Python(u) => u.python_version(),
            InitializedAnyUnwinder::Hybrid(u) => u.python_version(),
            #[cfg(feature = "native")]
            InitializedAnyUnwinder::NativeOnly(u) => u.python_version(),
        }
    }

    fn supports_exception_detection(&self) -> bool {
        match self {
            InitializedAnyUnwinder::Python(u) => u.debug_offsets().supports_exception_detection(),
            InitializedAnyUnwinder::Hybrid(u) => u.debug_offsets().supports_exception_detection(),
            #[cfg(feature = "native")]
            InitializedAnyUnwinder::NativeOnly(_) => false,
        }
    }

    fn pid(&self) -> i32 {
        match self {
            InitializedAnyUnwinder::Python(u) => u.pid(),
            InitializedAnyUnwinder::Hybrid(u) => u.pid(),
            #[cfg(feature = "native")]
            InitializedAnyUnwinder::NativeOnly(u) => InitUnwinder::pid(u),
        }
    }
}

// Implementations for the concrete initialized types

impl InitUnwinder for InitializedPythonUnwinder {
    fn get_stack_trace(&mut self) -> Result<Vec<InterpreterResult>> {
        InitializedPythonUnwinder::get_stack_trace(self)
    }

    fn for_each_thread_stack<F>(&mut self, callback: F) -> Result<()>
    where
        F: FnMut(u64, &FrameList, ThreadStatus) -> Result<()>,
    {
        InitializedPythonUnwinder::for_each_thread_stack(self, callback)
    }

    fn frame_cache(&self) -> Option<&FrameCache> {
        InitializedPythonUnwinder::frame_cache(self)
    }

    fn get_stats(&self) -> Result<&UnwinderStats> {
        InitializedPythonUnwinder::get_stats(self)
    }

    fn error_stats(&self) -> &chronon::SampleErrorStats {
        InitializedPythonUnwinder::error_stats(self)
    }

    fn python_version(&self) -> (u8, u8, u8) {
        InitializedPythonUnwinder::python_version(self)
    }

    fn supports_exception_detection(&self) -> bool {
        self.debug_offsets().supports_exception_detection()
    }

    fn pid(&self) -> i32 {
        self.pid()
    }
}

#[cfg(target_os = "linux")]
impl UninitUnwinder for CoreFileUnwinder {
    type Initialized = InitializedCoreFileUnwinder;

    fn init(self, selection: ThreadSelection) -> Result<Self::Initialized> {
        CoreFileUnwinder::init(self, selection)
    }
}

#[cfg(target_os = "linux")]
impl InitUnwinder for InitializedCoreFileUnwinder {
    fn get_stack_trace(&mut self) -> Result<Vec<InterpreterResult>> {
        InitializedCoreFileUnwinder::get_stack_trace(self)
    }

    fn for_each_thread_stack<F>(&mut self, callback: F) -> Result<()>
    where
        F: FnMut(u64, &FrameList, ThreadStatus) -> Result<()>,
    {
        InitializedCoreFileUnwinder::for_each_thread_stack(self, callback)
    }

    fn frame_cache(&self) -> Option<&FrameCache> {
        InitializedCoreFileUnwinder::frame_cache(self)
    }

    fn get_stats(&self) -> Result<&UnwinderStats> {
        InitializedCoreFileUnwinder::get_stats(self)
    }

    fn error_stats(&self) -> &chronon::SampleErrorStats {
        InitializedCoreFileUnwinder::error_stats(self)
    }

    fn python_version(&self) -> (u8, u8, u8) {
        InitializedCoreFileUnwinder::python_version(self)
    }

    fn supports_exception_detection(&self) -> bool {
        self.debug_offsets().supports_exception_detection()
    }

    fn pid(&self) -> i32 {
        // Core files don't have a live PID
        0
    }
}

#[cfg(target_os = "linux")]
impl UninitUnwinder for HybridCoreFileUnwinder {
    type Initialized = InitializedHybridCoreFileUnwinder;

    fn init(self, selection: ThreadSelection) -> Result<Self::Initialized> {
        HybridCoreFileUnwinder::init(self, selection)
    }
}

#[cfg(target_os = "linux")]
impl InitUnwinder for InitializedHybridCoreFileUnwinder {
    fn get_stack_trace(&mut self) -> Result<Vec<InterpreterResult>> {
        InitializedHybridCoreFileUnwinder::get_stack_trace(self)
    }

    fn for_each_thread_stack<F>(&mut self, callback: F) -> Result<()>
    where
        F: FnMut(u64, &FrameList, ThreadStatus) -> Result<()>,
    {
        InitializedHybridCoreFileUnwinder::for_each_thread_stack(self, callback)
    }

    fn frame_cache(&self) -> Option<&FrameCache> {
        InitializedHybridCoreFileUnwinder::frame_cache(self)
    }

    fn get_stats(&self) -> Result<&UnwinderStats> {
        InitializedHybridCoreFileUnwinder::get_stats(self)
    }

    fn error_stats(&self) -> &chronon::SampleErrorStats {
        InitializedHybridCoreFileUnwinder::error_stats(self)
    }

    fn python_version(&self) -> (u8, u8, u8) {
        InitializedHybridCoreFileUnwinder::python_version(self)
    }

    fn supports_exception_detection(&self) -> bool {
        self.debug_offsets().supports_exception_detection()
    }

    fn pid(&self) -> i32 {
        // Core files don't have a live PID
        0
    }
}

#[cfg(feature = "native")]
impl InitUnwinder for NativeOnlyUnwinder {
    fn get_stack_trace(&mut self) -> Result<Vec<InterpreterResult>> {
        Ok(Vec::new())
    }

    fn for_each_thread_stack<F>(&mut self, callback: F) -> Result<()>
    where
        F: FnMut(u64, &FrameList, ThreadStatus) -> Result<()>,
    {
        self.sample_all_threads(callback)
    }

    fn frame_cache(&self) -> Option<&FrameCache> {
        None
    }

    fn get_stats(&self) -> Result<&UnwinderStats> {
        NativeOnlyUnwinder::get_stats(self)
    }

    fn error_stats(&self) -> &chronon::SampleErrorStats {
        &self.stats.error_stats
    }

    fn python_version(&self) -> (u8, u8, u8) {
        (0, 0, 0)
    }

    fn supports_exception_detection(&self) -> bool {
        false
    }

    fn pid(&self) -> i32 {
        self.pid
    }
}

#[cfg(all(feature = "native", target_os = "linux"))]
impl InitUnwinder for CoreNativeOnlyUnwinder {
    fn get_stack_trace(&mut self) -> Result<Vec<InterpreterResult>> {
        Ok(Vec::new())
    }

    fn for_each_thread_stack<F>(&mut self, callback: F) -> Result<()>
    where
        F: FnMut(u64, &FrameList, ThreadStatus) -> Result<()>,
    {
        self.sample_all_threads(callback)
    }

    fn frame_cache(&self) -> Option<&FrameCache> {
        None
    }

    fn get_stats(&self) -> Result<&UnwinderStats> {
        CoreNativeOnlyUnwinder::get_stats(self)
    }

    fn error_stats(&self) -> &chronon::SampleErrorStats {
        &self.stats.error_stats
    }

    fn python_version(&self) -> (u8, u8, u8) {
        (0, 0, 0)
    }

    fn supports_exception_detection(&self) -> bool {
        false
    }

    fn pid(&self) -> i32 {
        0
    }
}

//! Native stack unwinding orchestration.
//!
//! This wrapper keeps platform module discovery in `chronon-unwind` while
//! delegating framehop unwinding and symbolization to `chronon-native-engine`.

use crate::native::processor::{
    CapturedSampleBatch, DeferredCaptureState, DeferredNativeSetup, ModuleTransition,
};
use crate::native::{
    NativeConfig, NativeProcessing, NativeStackSymbolizer, NativeUnwinderStats,
    ProcessedNativeStack,
};
use crate::{Error, Result};
#[cfg(target_os = "linux")]
use chronon_native_engine::JitSymbol;
use chronon_native_engine::{
    Error as NativeError, ModuleSource, NativeUnwinderCore, RawNativeFrame, RawNativeStack,
    SymModule, SymbolizedNativeFrameSink,
};
use chronon_process::capture::CapturedState;

#[doc(hidden)]
/// Resources transferred from the sampling side to a deferred processor.
pub struct NativeProcessorSetup {
    #[cfg(target_os = "linux")]
    pub(crate) process: chronon_process::LinuxProcess,
    #[cfg(target_os = "macos")]
    pub(crate) pid: i32,
    pub(crate) config: NativeConfig,
    pub(crate) modules: Vec<SymModule>,
    #[cfg(target_os = "linux")]
    /// Complete GDB JIT symbol snapshot at processor creation.
    ///
    /// Deferred processing owns this copy and does not read the live registry.
    pub(crate) jit_symbols: Vec<JitSymbol>,
    pub(crate) collect_stats: bool,
}

#[cfg(target_os = "linux")]
use crate::native::NativeStack;
#[cfg(target_os = "linux")]
use chronon_process::CapturedRegs;

#[cfg(target_os = "linux")]
use chronon_native_engine::{CoreModuleLoader, ModuleManager};
#[cfg(target_os = "linux")]
use chronon_process::CoreFileProcess;
#[cfg(target_os = "linux")]
use rustc_hash::FxHashSet as HashSet;
#[cfg(target_os = "linux")]
use std::path::PathBuf;

#[cfg(target_os = "macos")]
use chronon_native_engine::DyldModuleManager;
#[cfg(target_os = "macos")]
use mach2::port::mach_port_t;

pub(super) fn map_native_error(error: NativeError) -> Error {
    Error::NativeUnwind {
        source: Box::new(error),
    }
}

/// Main native stack unwinder.
/// Native module manager, raw stack unwinder, and optional symbolizer.
///
/// Immediate mode resolves frames in the sampling thread. Deferred mode exports
/// raw stacks with revisions that keep processor state in sync.
pub struct NativeUnwinder {
    #[cfg(target_os = "linux")]
    module_manager: ModuleManager,

    #[cfg(target_os = "macos")]
    module_manager: DyldModuleManager,

    #[cfg(target_os = "linux")]
    core_module_loader: Option<CoreModuleLoader>,

    #[cfg(target_os = "linux")]
    python_ranges: Box<[std::ops::Range<u64>]>,

    /// Reusable scratch set: paths whose ELF metadata was newly attached
    /// during the current lazy unwind. Cleared at the start of every walk.
    #[cfg(target_os = "linux")]
    lazy_metadata_paths: HashSet<PathBuf>,

    #[cfg(target_os = "linux")]
    /// Latest complete GDB JIT symbol snapshot for deferred transfers.
    ///
    /// The snapshot is transferred atomically with `jit_revision`; an empty
    /// vector means every previously registered JIT object has been retired.
    jit_symbols: Vec<JitSymbol>,
    #[cfg(target_os = "linux")]
    jit_revision: u64,

    core: NativeUnwinderCore,
    symbolizer: Option<NativeStackSymbolizer>,

    symbol_revision: u64,
    image_epoch: u64,
    #[cfg(target_os = "linux")]
    processor_process: chronon_process::LinuxProcess,
    #[cfg(target_os = "macos")]
    processor_pid: i32,
}

impl NativeUnwinder {
    pub(crate) fn hides_python_runtime(&self) -> bool {
        self.core.config().hide_python_runtime
    }

    pub(crate) fn defers_processing(&self) -> bool {
        self.symbolizer.is_none()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn with_process(
        process: chronon_process::LinuxProcess,
        runtime_address: Option<u64>,
        config: NativeConfig,
        processing: NativeProcessing,
    ) -> Result<Self> {
        let symbolizer = match processing {
            NativeProcessing::Immediate => Some(
                NativeStackSymbolizer::with_process(process.clone(), config)
                    .map_err(map_native_error)?,
            ),
            NativeProcessing::Deferred => None,
        };
        Ok(Self {
            module_manager: ModuleManager::new(process.clone(), runtime_address),
            core_module_loader: None,
            python_ranges: Box::default(),
            lazy_metadata_paths: HashSet::default(),
            jit_symbols: Vec::new(),
            jit_revision: 0,
            core: NativeUnwinderCore::new(config),
            symbolizer,
            symbol_revision: 0,
            image_epoch: 0,
            processor_process: process,
        })
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn with_task(
        pid: i32,
        task: mach_port_t,
        runtime_image_base: Option<u64>,
        config: NativeConfig,
        processing: NativeProcessing,
    ) -> Result<Self> {
        let symbolizer = match processing {
            NativeProcessing::Immediate => {
                Some(NativeStackSymbolizer::new(pid, config).map_err(map_native_error)?)
            }
            NativeProcessing::Deferred => None,
        };
        Ok(Self {
            module_manager: DyldModuleManager::new(task, pid, runtime_image_base),
            core: NativeUnwinderCore::new(config),
            symbolizer,
            symbol_revision: 0,
            image_epoch: 0,
            processor_pid: pid,
        })
    }

    #[cfg(target_os = "linux")]
    /// Create a native unwinder from the core's libraries and saved JIT registrations.
    ///
    /// # Errors
    /// Returns an error if core module loading fails.
    pub fn for_core_file(core_file: &CoreFileProcess, config: NativeConfig) -> Result<Self> {
        let core_loader = CoreModuleLoader::from_shared_libs(core_file.shared_libs())
            .map_err(map_native_error)?;

        let process = chronon_process::LinuxProcess::without_liveness_check(-1);
        let mut symbolizer = NativeStackSymbolizer::with_process(process.clone(), config)
            .map_err(map_native_error)?;
        let mut core = NativeUnwinderCore::new(config);
        let sym_modules: Vec<SymModule> =
            core_loader.modules().iter().map(SymModule::from).collect();
        symbolizer.set_symbol_modules(sym_modules);
        core.replace_framehop_modules(core_loader.build_framehop_modules());
        let jit_symbols = core_loader.load_jit_modules(core_file, &mut core);
        symbolizer.set_jit_symbols(jit_symbols.clone());

        Ok(Self {
            module_manager: ModuleManager::new(
                chronon_process::LinuxProcess::without_liveness_check(-1),
                None,
            ),
            core_module_loader: Some(core_loader),
            python_ranges: Box::default(),
            lazy_metadata_paths: HashSet::default(),
            jit_symbols,
            jit_revision: 0,
            core,
            symbolizer: Some(symbolizer),
            symbol_revision: 0,
            image_epoch: 0,
            processor_process: process,
        })
    }

    #[must_use]
    /// Return cumulative native unwind and symbolization statistics.
    pub fn stats(&self) -> &NativeUnwinderStats {
        self.core.stats()
    }

    #[cfg(target_os = "macos")]
    fn sync_macos_module_snapshot(&mut self) {
        self.core
            .replace_framehop_modules(self.module_manager.build_framehop_modules());
        self.sync_symbol_modules();
    }

    fn sync_symbol_modules(&mut self) {
        if self.symbolizer.is_some() {
            let sym_modules = self.symbol_modules();
            if let Some(symbolizer) = &mut self.symbolizer {
                symbolizer.set_symbol_modules(sym_modules);
            }
        }
        self.symbol_revision = self.symbol_revision.wrapping_add(1);
    }

    fn symbol_modules(&self) -> Vec<SymModule> {
        #[cfg(target_os = "linux")]
        let modules = if let Some(loader) = &self.core_module_loader {
            loader.modules().iter().map(SymModule::from).collect()
        } else {
            self.module_manager
                .modules()
                .iter()
                .map(SymModule::from)
                .collect()
        };

        #[cfg(target_os = "macos")]
        let modules = self
            .module_manager
            .modules()
            .iter()
            .map(SymModule::from)
            .collect();

        modules
    }

    #[cfg(target_os = "linux")]
    fn rebuild_python_ranges(&mut self) {
        self.python_ranges = self
            .module_manager
            .modules()
            .iter()
            .filter(|module| module.is_python)
            .map(|module| module.avma_range.clone())
            .collect();
    }

    #[cfg(target_os = "linux")]
    fn sync_symbol_modules_for_paths(&mut self, paths: &HashSet<PathBuf>) {
        if paths.is_empty() || self.core_module_loader.is_some() {
            return;
        }
        if let Some(symbolizer) = &mut self.symbolizer {
            for path in paths {
                let modules = self
                    .module_manager
                    .modules()
                    .iter()
                    .filter(|module| module.path.as_path() == path.as_path())
                    .map(SymModule::from)
                    .collect();
                symbolizer.update_symbol_modules_for_path(path, modules);
            }
        }
        self.symbol_revision = self.symbol_revision.wrapping_add(1);
    }

    #[cfg(target_os = "linux")]
    /// Publish a changed JIT snapshot to immediate and deferred consumers.
    ///
    /// `None` means no registration change. `Some(empty)` removes all JIT
    /// symbols and still advances `jit_revision` so deferred processors see
    /// the removal before decoding the next batch.
    fn apply_jit_symbol_update(&mut self, symbols: Option<Vec<JitSymbol>>) {
        let Some(symbols) = symbols else {
            return;
        };
        if let Some(symbolizer) = &mut self.symbolizer {
            symbolizer.set_jit_symbols(symbols.clone());
        }
        self.jit_symbols = symbols;
        self.jit_revision = self.jit_revision.wrapping_add(1);
    }

    /// Refresh module mappings and rebuild internal unwind/symbol maps if changed.
    ///
    /// # Errors
    /// Returns an error if module refresh fails.
    pub fn refresh_modules(&mut self) -> Result<()> {
        let refreshed = self.module_manager.refresh().map_err(map_native_error)?;

        #[cfg(target_os = "linux")]
        {
            let stale_paths = refreshed;
            if stale_paths.is_empty() {
                return Ok(());
            }

            if self.core_module_loader.is_none() {
                self.core.remove_framehop_modules_for_paths(&stale_paths);
                self.rebuild_python_ranges();
            }
            if let Some(symbolizer) = &mut self.symbolizer {
                symbolizer.invalidate_symbol_paths(stale_paths.iter().map(PathBuf::as_path));
            }
        }

        #[cfg(target_os = "macos")]
        {
            if !refreshed {
                return Ok(());
            }
        }

        // Reached only when an actual refresh occurred (both platforms early-return
        // above when nothing changed), so this counts real module-map refreshes.
        self.core.record_module_refresh();

        #[cfg(target_os = "linux")]
        self.sync_symbol_modules();

        #[cfg(target_os = "macos")]
        self.sync_macos_module_snapshot();
        Ok(())
    }

    #[cfg(target_os = "linux")]
    /// Clear all native metadata tied to the pre-exec image and load the replacement image.
    ///
    /// # Errors
    /// Returns an error if the replacement process mappings cannot be loaded.
    pub fn reset_after_exec(&mut self) -> Result<()> {
        self.image_epoch = self.image_epoch.wrapping_add(1);
        self.module_manager.reset_after_exec();
        self.core.replace_framehop_modules(Vec::new());
        if let Some(symbolizer) = &mut self.symbolizer {
            symbolizer.reset_symbol_modules(Vec::new());
            symbolizer.set_jit_symbols(Vec::new());
        }
        self.jit_symbols.clear();
        self.python_ranges = Box::default();
        self.lazy_metadata_paths.clear();
        self.refresh_modules()
    }

    pub(crate) fn deferred_native_setup(&self, collect_stats: bool) -> DeferredNativeSetup {
        debug_assert!(self.symbolizer.is_none());
        DeferredNativeSetup::new(
            NativeProcessorSetup {
                #[cfg(target_os = "linux")]
                process: self.processor_process.clone(),
                #[cfg(target_os = "macos")]
                pid: self.processor_pid,
                config: *self.core.config(),
                modules: self.symbol_modules(),
                #[cfg(target_os = "linux")]
                jit_symbols: self.jit_symbols.clone(),
                collect_stats,
            },
            self.symbol_revision,
            self.image_epoch,
            #[cfg(target_os = "linux")]
            self.jit_revision,
        )
    }

    pub(crate) fn update_deferred_batch(
        &self,
        state: &mut DeferredCaptureState,
        batch: &mut CapturedSampleBatch,
    ) {
        let reset = state.image_epoch != self.image_epoch;
        let transition = if reset {
            Some(ModuleTransition::HardReset(self.symbol_modules()))
        } else if state.symbol_revision != self.symbol_revision {
            Some(ModuleTransition::Update(self.symbol_modules()))
        } else {
            None
        };
        if transition.is_some() {
            state.symbol_revision = self.symbol_revision;
            state.image_epoch = self.image_epoch;
        }
        #[cfg(target_os = "linux")]
        {
            batch.jit_symbols = if reset || state.jit_revision != self.jit_revision {
                state.jit_revision = self.jit_revision;
                Some(self.jit_symbols.clone())
            } else {
                None
            };
        }
        batch.module_transition = transition;
    }

    pub(crate) fn record_deferred_symbolization(
        &mut self,
        stats: &crate::native::NativeProcessorStats,
    ) {
        self.core.record_deferred_symbolization(&stats.native);
    }

    /// Unwind native frames using the platform's captured stack access.
    ///
    /// Linux calls this after resuming because its capture owns the complete
    /// stack snapshot. macOS calls it while the thread remains stopped because
    /// reads outside the buffered prefix can fall back to live task memory.
    ///
    /// # Errors
    /// Returns an error when unwinding fails.
    pub fn unwind_captured_raw(
        &mut self,
        captured: &mut CapturedState,
    ) -> Result<chronon_native_engine::RawNativeStack> {
        #[cfg(target_os = "linux")]
        {
            let regs = captured.regs;
            self.unwind_with_memory_reader_raw(&regs, |address| {
                captured.stack.read_u64(address).ok_or(())
            })
        }

        #[cfg(target_os = "macos")]
        {
            self.core
                .unwind_captured_raw(captured, |addr| self.module_manager.is_python_address(addr))
                .map_err(map_native_error)
        }
    }

    pub(crate) fn process_stack(
        &mut self,
        stack: RawNativeStack,
        timing: Option<&mut std::time::Duration>,
    ) -> ProcessedNativeStack {
        let Some(symbolizer) = &mut self.symbolizer else {
            return ProcessedNativeStack::Deferred(stack);
        };
        let started = timing.is_some().then(std::time::Instant::now);
        let stack = self.core.process_stack(symbolizer, stack);
        let processed = ProcessedNativeStack::Inline(stack);
        if let (Some(timing), Some(started)) = (timing, started) {
            *timing += started.elapsed();
        }
        processed
    }

    pub(crate) fn process_frames_into(
        &mut self,
        frames: Vec<RawNativeFrame>,
        sink: &mut impl SymbolizedNativeFrameSink,
        timing: Option<&mut std::time::Duration>,
    ) -> Result<()> {
        let started = timing.is_some().then(std::time::Instant::now);
        let symbolizer = self
            .symbolizer
            .as_mut()
            .ok_or(Error::NativeUnwinderUnavailable)?;
        self.core.process_frames_into(symbolizer, frames, sink);
        if let (Some(timing), Some(started)) = (timing, started) {
            *timing += started.elapsed();
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    /// Unwind from registers with a caller-supplied target-word reader.
    ///
    /// A reader error means that the requested stack word is unavailable and
    /// is reported as a native unwind failure.
    pub fn unwind_with_memory_reader<F, E>(
        &mut self,
        regs: &CapturedRegs,
        read_memory: F,
    ) -> Result<NativeStack>
    where
        F: FnMut(u64) -> std::result::Result<u64, E>,
    {
        let raw = self.unwind_with_memory_reader_raw(regs, read_memory)?;
        match self.process_stack(raw, None) {
            ProcessedNativeStack::Inline(stack) => Ok(stack),
            ProcessedNativeStack::Deferred(_) => Err(Error::NativeUnwinderUnavailable),
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn unwind_with_memory_reader_raw<F, E>(
        &mut self,
        regs: &CapturedRegs,
        mut read_memory: F,
    ) -> Result<chronon_native_engine::RawNativeStack>
    where
        F: FnMut(u64) -> std::result::Result<u64, E>,
    {
        if let Some(ref loader) = self.core_module_loader {
            return self
                .core
                .unwind_with_memory_reader_raw_lazy(
                    regs,
                    &mut read_memory,
                    |_| None,
                    |addr| loader.is_python_address(addr),
                )
                .map_err(map_native_error);
        }

        let symbols = self.module_manager.initialize_jit_modules(&mut self.core);
        self.apply_jit_symbol_update(symbols);

        self.lazy_metadata_paths.clear();
        let python_ranges = &self.python_ranges;
        let raw_result = self
            .module_manager
            .unwind(
                &mut self.core,
                regs,
                &mut read_memory,
                &mut self.lazy_metadata_paths,
                |addr| python_ranges.iter().any(|range| range.contains(&addr)),
            )
            .map_err(map_native_error);
        // Publish paths found before a later unwind error, then restore the
        // scratch allocation for the next unwind.
        let paths = std::mem::take(&mut self.lazy_metadata_paths);
        self.sync_symbol_modules_for_paths(&paths);
        self.lazy_metadata_paths = paths;
        raw_result
    }

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    /// Poll the Linux change indicator and periodically reconcile missed mapping changes.
    ///
    /// `true` means that a refresh check ran. The module generation can remain
    /// unchanged.
    pub fn check_and_refresh_modules<P: crate::ProcessMemory>(
        &mut self,
        r_debug_reader: Option<&super::RDebugReader<P>>,
    ) -> Result<bool> {
        if self.core_module_loader.is_some() {
            return Ok(false);
        }
        let refresh = self.module_manager.check_for_changes(r_debug_reader);
        let generation_before = self.module_manager.generation();
        let refresh_result = if refresh {
            self.refresh_modules()
        } else {
            Ok(())
        };
        if refresh && refresh_result.is_ok() {
            let generation_after = self.module_manager.generation();
            self.module_manager.update_link_map_tail(r_debug_reader);
            tracing::debug!(
                target: "chronon::unwinder::native",
                generation_before,
                generation_after,
                modules_changed = generation_after != generation_before,
                num_modules = self.module_manager.modules().len(),
                "Checked native module mappings"
            );
        }
        // Descriptor discovery must see the current mappings before this batch.
        let symbols = self.module_manager.poll_jit_modules(&mut self.core);
        self.apply_jit_symbol_update(symbols);
        refresh_result?;
        Ok(refresh)
    }

    #[cfg(target_os = "macos")]
    /// Poll the macOS image timestamp and refresh modules after a change.
    pub fn check_and_refresh_modules(&mut self) -> Result<bool> {
        if self.module_manager.check_for_changes() {
            self.refresh_modules()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn deferred_jit_and_module_snapshots_change_independently() {
        let process = chronon_process::LinuxProcess::new(std::process::id() as i32).unwrap();
        let mut unwinder = NativeUnwinder::with_process(
            process,
            None,
            NativeConfig::default(),
            NativeProcessing::Deferred,
        )
        .unwrap();
        let (mut capture, _) = unwinder.deferred_native_setup(false).into_parts();
        let mut batch = CapturedSampleBatch::default();

        unwinder.update_deferred_batch(&mut capture, &mut batch);
        assert!(batch.module_transition.is_none());
        assert!(batch.jit_symbols.is_none());

        unwinder.apply_jit_symbol_update(Some(Vec::new()));
        unwinder.update_deferred_batch(&mut capture, &mut batch);
        assert!(batch.module_transition.is_none());
        assert!(batch.jit_symbols.as_ref().unwrap().is_empty());

        unwinder.sync_symbol_modules();
        unwinder.update_deferred_batch(&mut capture, &mut batch);
        assert!(matches!(
            batch.module_transition,
            Some(ModuleTransition::Update(_))
        ));
        assert!(batch.jit_symbols.is_none());

        unwinder.apply_jit_symbol_update(None);
        unwinder.update_deferred_batch(&mut capture, &mut batch);
        assert!(batch.module_transition.is_none());
        assert!(batch.jit_symbols.is_none());

        unwinder.reset_after_exec().unwrap();
        unwinder.update_deferred_batch(&mut capture, &mut batch);
        assert!(matches!(
            batch.module_transition,
            Some(ModuleTransition::HardReset(_))
        ));
        assert!(batch.jit_symbols.as_ref().unwrap().is_empty());
        unwinder.update_deferred_batch(&mut capture, &mut batch);
        assert!(batch.module_transition.is_none());
        assert!(batch.jit_symbols.is_none());
    }

    #[test]
    fn native_error_wrappers_preserve_os_error_codes() {
        for (error, expected_code) in [
            (
                NativeError::Io(std::io::Error::from_raw_os_error(libc::EACCES)),
                libc::EACCES,
            ),
            (
                NativeError::Process(chronon_process::Error::Io(
                    std::io::Error::from_raw_os_error(libc::EPERM),
                )),
                libc::EPERM,
            ),
        ] {
            let error = map_native_error(error);
            assert!(error.is_permission_denied());
            assert_eq!(error.os_error_code(), Some(expected_code));
        }

        let error = map_native_error(NativeError::Io(std::io::Error::from_raw_os_error(
            libc::ENOENT,
        )));
        assert!(!error.is_permission_denied());
        assert_eq!(error.os_error_code(), Some(libc::ENOENT));
    }

    #[test]
    fn test_native_config_default() {
        let config = NativeConfig::default();
        assert_eq!(
            config.symbolization_mode,
            crate::native::NativeSymbolizationMode::Full
        );
        assert!(config.inline_frames);
        assert_eq!(config.max_frames.get(), 1024);
    }
}

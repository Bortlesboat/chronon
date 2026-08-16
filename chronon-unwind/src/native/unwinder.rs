//! Native stack unwinding orchestration.
//!
//! This wrapper keeps platform module discovery in `chronon-unwind` while
//! delegating framehop unwinding and symbolization to `chronon-native-engine`.

use crate::native::{NativeConfig, NativeStack, NativeUnwinderStats};
use crate::{Error, Result};
use chronon_native_engine::{Error as NativeError, ModuleSource, NativeUnwinderCore, SymModule};
use chronon_process::capture::CapturedState;

#[cfg(target_os = "linux")]
use chronon_process::CapturedRegs;

#[cfg(target_os = "linux")]
use chronon_native_engine::{CoreModuleLoader, ModuleManager};
#[cfg(target_os = "linux")]
use chronon_process::process::corefile::SharedLibrary;
#[cfg(target_os = "linux")]
use rustc_hash::FxHashSet as HashSet;
#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};
use std::time::Instant;

#[cfg(target_os = "macos")]
use chronon_native_engine::DyldModuleManager;
#[cfg(target_os = "macos")]
use mach2::port::mach_port_t;

fn map_native_error(error: NativeError) -> Error {
    Error::NativeUnwind {
        source: Box::new(error),
    }
}

/// Main native stack unwinder.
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

    eager_symbol_loading: bool,
    core: NativeUnwinderCore,
}

impl NativeUnwinder {
    #[cfg(target_os = "linux")]
    /// Create a native unwinder for a live Linux process.
    ///
    /// # Errors
    /// Returns an error if initialization fails.
    pub fn new(pid: i32, config: NativeConfig) -> Result<Self> {
        Self::with_process(
            chronon_process::LinuxProcess::without_liveness_check(pid),
            config,
        )
    }

    #[cfg(target_os = "linux")]
    /// Create a native unwinder that reuses a configured process reader.
    ///
    /// # Errors
    /// Returns an error if initialization fails.
    pub fn with_process(
        process: chronon_process::LinuxProcess,
        config: NativeConfig,
    ) -> Result<Self> {
        Self::with_process_and_python_runtime(process, None, config)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn with_process_for_python(
        process: chronon_process::LinuxProcess,
        runtime_address: u64,
        config: NativeConfig,
    ) -> Result<Self> {
        Self::with_process_and_python_runtime(process, Some(runtime_address), config)
    }

    #[cfg(target_os = "linux")]
    fn with_process_and_python_runtime(
        process: chronon_process::LinuxProcess,
        runtime_address: Option<u64>,
        config: NativeConfig,
    ) -> Result<Self> {
        Ok(Self {
            module_manager: match runtime_address {
                Some(runtime_address) => {
                    ModuleManager::with_process_for_python(process.clone(), runtime_address)
                }
                None => ModuleManager::with_process(process.clone()),
            },
            core_module_loader: None,
            python_ranges: Box::default(),
            lazy_metadata_paths: HashSet::default(),
            eager_symbol_loading: true,
            core: NativeUnwinderCore::with_process(process, config).map_err(map_native_error)?,
        })
    }

    #[cfg(target_os = "macos")]
    /// Create a native unwinder for a live macOS process.
    ///
    /// # Errors
    /// Returns an error if initialization fails.
    pub fn new(pid: i32, task: mach_port_t, config: NativeConfig) -> Result<Self> {
        Self::new_macos(DyldModuleManager::new(task, pid), pid, config)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn new_for_python(
        pid: i32,
        task: mach_port_t,
        runtime_image_base: u64,
        config: NativeConfig,
    ) -> Result<Self> {
        Self::new_macos(
            DyldModuleManager::new_for_python(task, pid, runtime_image_base),
            pid,
            config,
        )
    }

    #[cfg(target_os = "macos")]
    fn new_macos(
        module_manager: DyldModuleManager,
        pid: i32,
        config: NativeConfig,
    ) -> Result<Self> {
        Ok(Self {
            module_manager,
            eager_symbol_loading: true,
            core: NativeUnwinderCore::new(pid, config).map_err(map_native_error)?,
        })
    }

    #[cfg(target_os = "linux")]
    /// Create a native unwinder for core-file shared library metadata.
    ///
    /// # Errors
    /// Returns an error if core module loading fails.
    pub fn for_core_file(shared_libs: &[SharedLibrary], config: NativeConfig) -> Result<Self> {
        let core_loader =
            CoreModuleLoader::from_shared_libs(shared_libs).map_err(map_native_error)?;

        let mut core = NativeUnwinderCore::new(-1, config).map_err(map_native_error)?;
        let sym_modules: Vec<SymModule> =
            core_loader.modules().iter().map(SymModule::from).collect();
        core.set_symbol_modules(sym_modules);
        core.replace_framehop_modules(core_loader.build_framehop_modules());

        Ok(Self {
            module_manager: ModuleManager::new(-1),
            core_module_loader: Some(core_loader),
            python_ranges: Box::default(),
            lazy_metadata_paths: HashSet::default(),
            eager_symbol_loading: true,
            core,
        })
    }

    #[must_use]
    pub fn stats(&self) -> &NativeUnwinderStats {
        self.core.stats()
    }

    pub fn defer_symbol_loading(&mut self) {
        self.eager_symbol_loading = false;
    }

    fn prepare_current_modules(&mut self) {
        #[cfg(target_os = "linux")]
        if self.core_module_loader.is_none() {
            for (path, modules) in self.module_manager.prepare_unwind_modules() {
                self.core.add_framehop_modules_for_path(path, modules);
            }
            self.sync_symbol_modules();
        }

        #[cfg(target_os = "macos")]
        self.sync_macos_module_snapshot();

        // Avoiding eager symbol loading is very important for dump performance:
        // dumps usually touch only a few mapped images.
        if self.eager_symbol_loading {
            self.core.prepare_symbolization();
        }
    }

    #[cfg(target_os = "macos")]
    fn sync_macos_module_snapshot(&mut self) {
        self.core
            .replace_framehop_modules(self.module_manager.build_framehop_modules());
        self.sync_symbol_modules();
    }

    #[cfg(target_os = "linux")]
    fn prepare_linux_snapshot(&mut self) -> Result<()> {
        if self.module_manager.generation() == 0 {
            self.refresh_modules()?;
        }

        let prepared_generation = self.module_manager.generation();
        self.prepare_current_modules();
        self.refresh_modules()?;
        let current_generation = self.module_manager.generation();
        if current_generation != prepared_generation {
            tracing::info!(
                target: "chronon::unwinder::native",
                prepared_generation,
                current_generation,
                "native module map changed during metadata preparation; preparing latest snapshot"
            );
            self.prepare_current_modules();
        }
        Ok(())
    }

    fn timed_preparation(
        &mut self,
        source: &'static str,
        prepare: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<()> {
        let symbolize = self.core.config().symbolize;
        tracing::info!(
            target: "chronon::unwinder::native",
            symbolize,
            source,
            "preparing native unwind metadata"
        );
        let started_at = Instant::now();
        let result = prepare(self);
        let elapsed_ms = started_at.elapsed().as_millis();
        match &result {
            Ok(()) => tracing::info!(
                target: "chronon::unwinder::native",
                symbolize,
                source,
                elapsed_ms,
                "native unwind metadata prepared"
            ),
            Err(error) => tracing::warn!(
                target: "chronon::unwinder::native",
                symbolize,
                source,
                elapsed_ms,
                error = %error,
                "native unwind metadata preparation failed"
            ),
        }
        result
    }

    #[cfg(target_os = "linux")]
    /// Prepare native metadata for an unwinder created by [`Self::for_core_file`].
    ///
    /// # Errors
    /// Returns an error if native metadata preparation fails.
    pub fn prepare_core_file(&mut self) -> Result<()> {
        debug_assert!(self.core_module_loader.is_some());
        self.timed_preparation("core_file", |this| {
            this.prepare_current_modules();
            Ok(())
        })
    }

    /// Load native unwind and symbol metadata for the current module snapshot.
    ///
    /// Does not inspect thread state or produce a sample. Module-map changes
    /// after preparation are picked up by normal sampling-time polling.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    pub fn prepare_for_sampling<P: crate::ProcessMemory>(
        &mut self,
        r_debug_reader: Option<&super::RDebugReader<P>>,
    ) -> Result<()> {
        if self.core_module_loader.is_some() {
            return self.prepare_core_file();
        }

        self.timed_preparation("live_process", |this| {
            // Establish a baseline so normal sampling-time polling observes any
            // library change after the prepared module snapshot.
            this.check_and_refresh_modules(r_debug_reader)?;
            this.prepare_linux_snapshot()
        })
    }

    #[cfg(all(
        target_os = "linux",
        not(any(target_arch = "x86_64", target_arch = "aarch64"))
    ))]
    pub fn prepare_for_sampling(&mut self) -> Result<()> {
        if self.core_module_loader.is_some() {
            return self.prepare_core_file();
        }

        self.timed_preparation("live_process", Self::prepare_linux_snapshot)
    }

    /// Load native unwind and symbol metadata for the current module snapshot.
    ///
    /// Does not inspect thread state or produce a sample. Module-map changes
    /// after preparation are picked up by normal sampling-time polling.
    #[cfg(target_os = "macos")]
    pub fn prepare_for_sampling(&mut self) -> Result<()> {
        self.timed_preparation("live_process", |this| {
            this.refresh_modules()?;
            this.prepare_current_modules();
            if this.check_and_refresh_modules()? {
                this.prepare_current_modules();
            }
            Ok(())
        })
    }

    fn sync_symbol_modules(&mut self) {
        if !self.core.config().symbolize {
            return;
        }

        #[cfg(target_os = "linux")]
        let sym_modules: Vec<SymModule> = if let Some(loader) = &self.core_module_loader {
            loader.modules().iter().map(SymModule::from).collect()
        } else {
            self.module_manager
                .modules()
                .iter()
                .map(SymModule::from)
                .collect()
        };

        #[cfg(target_os = "macos")]
        let sym_modules: Vec<SymModule> = self
            .module_manager
            .modules()
            .iter()
            .map(SymModule::from)
            .collect();

        self.core.set_symbol_modules(sym_modules);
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
    fn sync_symbol_modules_for_path(&mut self, path: &Path) {
        let sym_modules: Box<[SymModule]> = self
            .module_manager
            .modules()
            .iter()
            .filter(|module| module.path == path)
            .map(SymModule::from)
            .collect();
        self.core.update_symbol_modules_for_path(path, sym_modules);
    }

    #[cfg(target_os = "linux")]
    fn sync_symbol_modules_for_paths(&mut self, paths: &HashSet<PathBuf>) {
        if paths.is_empty() || !self.core.config().symbolize || self.core_module_loader.is_some() {
            return;
        }
        for path in paths {
            self.sync_symbol_modules_for_path(path);
        }
        if self.eager_symbol_loading {
            self.core.prefetch_linux_debug_redirects(paths);
        }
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
            self.core
                .invalidate_symbol_paths(stale_paths.iter().map(PathBuf::as_path));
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
        self.module_manager.reset_after_exec();
        self.core.replace_framehop_modules(Vec::new());
        self.core.set_symbol_modules(Vec::new());
        self.python_ranges = Box::default();
        self.lazy_metadata_paths.clear();
        self.refresh_modules()
    }

    /// Unwind native frames using the platform's captured stack access.
    ///
    /// Linux calls this after resuming because its capture owns the complete
    /// stack snapshot. macOS calls it while the thread remains stopped because
    /// reads outside the buffered prefix can fall back to live task memory.
    ///
    /// # Errors
    /// Returns an error when unwinding fails.
    pub fn unwind_captured_raw(&mut self, captured: &mut CapturedState) -> Result<NativeStack> {
        #[cfg(target_os = "linux")]
        {
            if let Some(ref loader) = self.core_module_loader {
                return self
                    .core
                    .unwind_captured_raw(captured, |addr| loader.is_python_address(addr))
                    .map_err(map_native_error);
            }

            self.lazy_metadata_paths.clear();
            let core = &mut self.core;
            let module_manager = &mut self.module_manager;
            let metadata_paths = &mut self.lazy_metadata_paths;
            let python_ranges = &self.python_ranges;
            let result = core
                .unwind_captured_raw_lazy(
                    captured,
                    |addr| {
                        let loaded = module_manager.ensure_unwind_modules_for_address(addr);
                        if let Some(path) = loaded.metadata_path {
                            metadata_paths.insert(path);
                        }
                        loaded.path_modules
                    },
                    |addr| python_ranges.iter().any(|range| range.contains(&addr)),
                )
                .map_err(map_native_error);
            let paths = std::mem::take(&mut self.lazy_metadata_paths);
            self.sync_symbol_modules_for_paths(&paths);
            self.lazy_metadata_paths = paths;
            result
        }

        #[cfg(target_os = "macos")]
        {
            self.core
                .unwind_captured_raw(captured, |addr| self.module_manager.is_python_address(addr))
                .map_err(map_native_error)
        }
    }

    /// Symbolize an already-unwound native stack.
    #[must_use]
    pub fn symbolize_stack(&mut self, stack: NativeStack) -> NativeStack {
        self.core.symbolize_stack(stack)
    }

    #[cfg(target_os = "linux")]
    pub fn unwind_with_memory_reader<F, E>(
        &mut self,
        regs: &CapturedRegs,
        mut read_memory: F,
    ) -> Result<NativeStack>
    where
        F: FnMut(u64) -> std::result::Result<u64, E>,
    {
        if let Some(ref loader) = self.core_module_loader {
            let raw = self
                .core
                .unwind_with_memory_reader_raw_lazy(
                    regs,
                    &mut read_memory,
                    |_| None,
                    |addr| loader.is_python_address(addr),
                )
                .map_err(map_native_error)?;
            return Ok(self.core.symbolize_stack(raw));
        }

        self.lazy_metadata_paths.clear();
        let core = &mut self.core;
        let module_manager = &mut self.module_manager;
        let metadata_paths = &mut self.lazy_metadata_paths;
        let python_ranges = &self.python_ranges;
        let raw_result = core
            .unwind_with_memory_reader_raw_lazy(
                regs,
                &mut read_memory,
                |addr| {
                    let loaded = module_manager.ensure_unwind_modules_for_address(addr);
                    if let Some(path) = loaded.metadata_path {
                        metadata_paths.insert(path);
                    }
                    loaded.path_modules
                },
                |addr| python_ranges.iter().any(|range| range.contains(&addr)),
            )
            .map_err(map_native_error);
        let paths = std::mem::take(&mut self.lazy_metadata_paths);
        self.sync_symbol_modules_for_paths(&paths);
        self.lazy_metadata_paths = paths;
        raw_result.map(|stack| self.symbolize_stack(stack))
    }

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    pub fn check_and_refresh_modules<P: crate::ProcessMemory>(
        &mut self,
        r_debug_reader: Option<&super::RDebugReader<P>>,
    ) -> Result<bool> {
        let Some(reader) = r_debug_reader else {
            return Ok(false);
        };
        if !self.module_manager.check_for_changes(Some(reader)) {
            return Ok(false);
        }

        let generation_before = self.module_manager.generation();
        self.refresh_modules()?;
        let generation_after = self.module_manager.generation();
        let modules_changed = generation_after != generation_before;
        self.module_manager.update_link_map_tail(Some(reader));
        tracing::debug!(
            target: "chronon::unwinder::native",
            generation_before,
            generation_after,
            modules_changed,
            num_modules = self.module_manager.modules().len(),
            "Library change detected via r_debug polling"
        );
        Ok(true)
    }

    #[cfg(target_os = "macos")]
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
        assert!(config.symbolize);
        assert!(config.inline_frames);
        assert_eq!(config.max_frames.get(), 1024);
    }
}

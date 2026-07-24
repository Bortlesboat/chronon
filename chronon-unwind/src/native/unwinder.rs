//! Native stack unwinding orchestration.
//!
//! This wrapper keeps platform module discovery in `chronon-unwind` while
//! delegating framehop unwinding and symbolization to `chronon-native-engine`.

#[cfg(target_os = "macos")]
use crate::native::CapturedWhileStopped;
use crate::native::{LiveNativeCapture, NativeConfig, NativeStack, NativeUnwinderStats};
use chronon_native_engine::error::Error as NativeError;
use chronon_native_engine::{ModuleSource, NativeUnwinderCore, SymModule};
use chronon_process::{Error, Result};

#[cfg(target_os = "linux")]
use chronon_process::CapturedRegs;

#[cfg(target_os = "linux")]
use chronon_native_engine::linux::{CoreModuleLoader, LinkMapReader, ModuleManager};
#[cfg(target_os = "linux")]
use chronon_process::process::corefile::SharedLibrary;
#[cfg(target_os = "linux")]
use rustc_hash::FxHashSet as HashSet;
#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
use chronon_native_engine::macos::DyldModuleManager;
#[cfg(target_os = "macos")]
use mach2::port::mach_port_t;

fn map_native_error(error: NativeError) -> Error {
    Error::NativeUnwind {
        source: Box::new(error),
    }
}

#[cfg(target_os = "linux")]
fn map_process_error_to_native(error: Error) -> NativeError {
    match error {
        Error::Io(error) => NativeError::Io(error),
        Error::MemoryRead {
            address,
            size,
            source,
        } => NativeError::MemoryRead {
            address,
            size,
            source: Box::new(source),
        },
        error => NativeError::Io(std::io::Error::other(error)),
    }
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
struct RDebugReaderAdapter<'a, P>(&'a super::r_debug::RDebugReader<P>);

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
impl<P: crate::ProcessMemory> LinkMapReader for RDebugReaderAdapter<'_, P> {
    fn is_consistent(&self) -> chronon_native_engine::error::Result<bool> {
        self.0.is_consistent().map_err(map_process_error_to_native)
    }

    fn read_link_map_next(&self, addr: u64) -> chronon_native_engine::error::Result<u64> {
        self.0
            .read_link_map_next(addr)
            .map_err(map_process_error_to_native)
    }

    fn link_map_tail(&self) -> chronon_native_engine::error::Result<u64> {
        self.0.link_map_tail().map_err(map_process_error_to_native)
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

    core: NativeUnwinderCore,
    stop_refresh_after_exit: bool,
}

impl NativeUnwinder {
    #[cfg(target_os = "linux")]
    /// Create a native unwinder for a live Linux process.
    ///
    /// # Errors
    /// Returns an error if initialization fails.
    pub fn new(pid: i32, config: NativeConfig) -> Result<Self> {
        Ok(Self {
            module_manager: ModuleManager::new(pid),
            core_module_loader: None,
            python_ranges: Box::default(),
            lazy_metadata_paths: HashSet::default(),
            core: NativeUnwinderCore::new(pid, config).map_err(map_native_error)?,
            stop_refresh_after_exit: false,
        })
    }

    #[cfg(target_os = "macos")]
    /// Create a native unwinder for a live macOS process.
    ///
    /// # Errors
    /// Returns an error if initialization fails.
    pub fn new(pid: i32, task: mach_port_t, config: NativeConfig) -> Result<Self> {
        Ok(Self {
            module_manager: DyldModuleManager::new(task, pid),
            core: NativeUnwinderCore::new(pid, config).map_err(map_native_error)?,
            stop_refresh_after_exit: false,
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
            core,
            stop_refresh_after_exit: false,
        })
    }

    #[must_use]
    pub fn stats(&self) -> &NativeUnwinderStats {
        self.core.stats()
    }

    pub fn set_config(&mut self, config: NativeConfig) -> Result<()> {
        let enable_symbolization = !self.core.config().symbolize && config.symbolize;
        self.core.set_config(config).map_err(map_native_error)?;
        if enable_symbolization {
            self.sync_symbol_modules();
        }
        Ok(())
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
        self.core.prefetch_linux_debug_redirects(paths);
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

            self.core
                .replace_framehop_modules(self.module_manager.build_framehop_modules());
        }

        // Reached only when an actual refresh occurred (both platforms early-return
        // above when nothing changed), so this counts real module-map refreshes.
        self.core.record_module_refresh();
        self.sync_symbol_modules();
        Ok(())
    }

    /// Unwind native frames from post-resume live captured state.
    ///
    /// # Errors
    /// Returns an error when unwinding fails.
    pub fn unwind_live_raw<State>(
        &mut self,
        captured: &mut LiveNativeCapture<State>,
    ) -> Result<NativeStack> {
        #[cfg(target_os = "linux")]
        {
            if let Some(ref loader) = self.core_module_loader {
                return self
                    .core
                    .unwind_live_raw(captured, |addr| loader.is_python_address(addr))
                    .map_err(map_native_error);
            }

            self.lazy_metadata_paths.clear();
            let core = &mut self.core;
            let module_manager = &mut self.module_manager;
            let metadata_paths = &mut self.lazy_metadata_paths;
            let python_ranges = &self.python_ranges;
            let result = core
                .unwind_live_raw_lazy(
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
                .unwind_live_raw(captured, |addr| self.module_manager.is_python_address(addr))
                .map_err(map_native_error)
        }
    }

    #[cfg(target_os = "macos")]
    /// Unwind native frames while the thread is still stopped, without
    /// symbolization.
    ///
    /// # Errors
    /// Returns an error when unwinding fails.
    pub fn unwind_while_stopped(
        &mut self,
        captured: &mut LiveNativeCapture<CapturedWhileStopped>,
    ) -> Result<NativeStack> {
        self.unwind_live_raw(captured)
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
            return self
                .core
                .unwind_with_memory_reader(regs, &mut read_memory, |addr| {
                    loader.is_python_address(addr)
                })
                .map_err(map_native_error);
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

    #[must_use]
    pub fn loaded_module_names(&self) -> Vec<String> {
        #[cfg(target_os = "linux")]
        if let Some(ref loader) = self.core_module_loader {
            return loader.modules().iter().map(|m| m.name.clone()).collect();
        }

        self.module_manager
            .modules()
            .iter()
            .map(|m| m.name.clone())
            .collect()
    }

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    pub fn check_and_refresh_modules<P: crate::ProcessMemory>(
        &mut self,
        r_debug_reader: Option<&super::r_debug::RDebugReader<P>>,
    ) -> Result<bool> {
        if self.stop_refresh_after_exit {
            return Ok(false);
        }

        let Some(reader) = r_debug_reader else {
            return Ok(false);
        };
        let adapter = RDebugReaderAdapter(reader);
        if !self.module_manager.check_for_changes(Some(&adapter)) {
            return Ok(false);
        }

        let generation_before = self.module_manager.generation();
        self.refresh_modules()?;
        let generation_after = self.module_manager.generation();
        let modules_changed = generation_after != generation_before;
        self.module_manager.update_link_map_tail(Some(&adapter));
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
        if self.stop_refresh_after_exit {
            return Ok(false);
        }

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
                NativeError::Process(Error::Io(std::io::Error::from_raw_os_error(libc::EPERM))),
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

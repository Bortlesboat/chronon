//! Native stack unwinding orchestration.
//!
//! This wrapper keeps platform module discovery in `chronon-unwind` while
//! delegating framehop unwinding and symbolization to `chronon-native-engine`.

#[cfg(target_os = "macos")]
use crate::native::CapturedWhileStopped;
use crate::native::{
    LiveNativeCapture, NativeConfig, NativeStack, NativeUnwinderStats, ReadyToUnwind,
};
use chronon_native_engine::error::Error as NativeError;
use chronon_native_engine::{ModuleSource, NativeUnwinderCore, SymModule};
use chronon_process::{Error, Result};

#[cfg(target_os = "linux")]
use chronon_process::CapturedRegs;

#[cfg(target_os = "linux")]
use chronon_native_engine::linux::{CoreModuleLoader, LinkMapReader, ModuleManager};
#[cfg(target_os = "linux")]
use chronon_process::process::corefile::SharedLibrary;

#[cfg(target_os = "macos")]
use chronon_native_engine::macos::DyldModuleManager;
#[cfg(target_os = "macos")]
use mach2::port::mach_port_t;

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
    fn is_consistent(&self) -> bool {
        self.0.is_consistent()
    }

    fn read_link_map_next(&self, addr: u64) -> Option<u64> {
        self.0.read_link_map_next(addr).ok()
    }

    fn link_map_tail(&self) -> Option<u64> {
        self.0.link_map_tail().ok()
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
            core: NativeUnwinderCore::new(pid, config),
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
            core: NativeUnwinderCore::new(pid, config),
            stop_refresh_after_exit: false,
        })
    }

    #[cfg(target_os = "linux")]
    /// Create a native unwinder for core-file shared library metadata.
    ///
    /// # Errors
    /// Returns an error if core module loading fails.
    pub fn for_core_file(shared_libs: &[SharedLibrary], config: NativeConfig) -> Result<Self> {
        let core_loader = CoreModuleLoader::from_shared_libs(shared_libs)
            .map_err(|e| Error::RuntimeError(e.to_string()))?;

        let mut core = NativeUnwinderCore::new(-1, config);
        let sym_modules: Vec<SymModule> =
            core_loader.modules().iter().map(SymModule::from).collect();
        core.set_symbol_modules(sym_modules);
        core.replace_framehop_modules(core_loader.build_framehop_modules());

        Ok(Self {
            module_manager: ModuleManager::new(-1),
            core_module_loader: Some(core_loader),
            core,
            stop_refresh_after_exit: false,
        })
    }

    #[must_use]
    pub fn config(&self) -> &NativeConfig {
        self.core.config()
    }

    #[must_use]
    pub fn stats(&self) -> &NativeUnwinderStats {
        self.core.stats()
    }

    pub fn set_config(&mut self, config: NativeConfig) {
        let symbolize = config.symbolize;
        self.core.set_config(config);

        if !symbolize {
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

    /// Refresh module mappings and rebuild internal unwind/symbol maps if changed.
    ///
    /// # Errors
    /// Returns an error if module refresh fails.
    pub fn refresh_modules(&mut self) -> Result<()> {
        if self.module_manager.refresh().map_err(|e| match e {
            NativeError::Io(err) => Error::Io(err),
            NativeError::RuntimeError(msg) => Error::RuntimeError(msg),
            NativeError::InvalidData(msg) => Error::InvalidData(msg),
            NativeError::MemoryRead {
                address,
                size,
                source,
            } => Error::MemoryRead {
                address,
                size,
                source,
            },
        })? {
            self.core
                .replace_framehop_modules(self.module_manager.build_framehop_modules());

            let sym_modules: Vec<SymModule> = self
                .module_manager
                .modules()
                .iter()
                .map(SymModule::from)
                .collect();
            self.core.set_symbol_modules(sym_modules);
        }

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
            self.core
                .unwind_live_raw(captured, |addr| {
                    if let Some(ref loader) = self.core_module_loader {
                        loader.is_python_address(addr)
                    } else {
                        self.module_manager.is_python_address(addr)
                    }
                })
                .map_err(Error::RuntimeError)
        }

        #[cfg(target_os = "macos")]
        {
            self.core
                .unwind_live_raw(captured, |addr| self.module_manager.is_python_address(addr))
                .map_err(Error::RuntimeError)
        }
    }

    /// Unwind native frames from post-resume live captured state.
    ///
    /// # Errors
    /// Returns an error when unwinding fails.
    pub fn unwind_live(
        &mut self,
        captured: &mut LiveNativeCapture<ReadyToUnwind>,
    ) -> Result<NativeStack> {
        let raw_stack = self.unwind_live_raw(captured)?;
        Ok(self.symbolize_stack(raw_stack))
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
    pub fn unwind_with_memory_reader<F>(
        &mut self,
        regs: &CapturedRegs,
        mut read_memory: F,
    ) -> Result<NativeStack>
    where
        F: FnMut(u64) -> std::result::Result<u64, ()>,
    {
        self.core
            .unwind_with_memory_reader(regs, &mut read_memory, |addr| {
                if let Some(ref loader) = self.core_module_loader {
                    loader.is_python_address(addr)
                } else {
                    self.module_manager.is_python_address(addr)
                }
            })
            .map_err(Error::RuntimeError)
    }

    #[must_use]
    pub fn is_python_address(&self, addr: u64) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(ref loader) = self.core_module_loader {
            return loader.is_python_address(addr);
        }
        self.module_manager.is_python_address(addr)
    }

    #[must_use]
    pub fn pid(&self) -> i32 {
        self.core.pid()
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
    ) -> bool {
        if self.stop_refresh_after_exit {
            return false;
        }

        if let Some(reader) = r_debug_reader {
            let adapter = RDebugReaderAdapter(reader);
            if self.module_manager.check_for_changes(Some(&adapter)) {
                let generation_before = self.module_manager.generation();
                match self.refresh_modules() {
                    Ok(()) => {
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
                        true
                    }
                    Err(err) => {
                        if err.is_process_gone() || err.os_error_code() == Some(libc::ENOENT) {
                            self.stop_refresh_after_exit = true;
                            tracing::debug!(
                                target: "chronon::unwinder::native",
                                "Skipping native module refresh after target exit: {err}"
                            );
                        } else {
                            tracing::warn!(
                                target: "chronon::unwinder::native",
                                "Failed to refresh native modules after change detection: {err}"
                            );
                        }
                        false
                    }
                }
            } else {
                false
            }
        } else {
            false
        }
    }

    #[cfg(target_os = "macos")]
    pub fn check_and_refresh_modules(&mut self) -> bool {
        if self.stop_refresh_after_exit {
            return false;
        }

        if self.module_manager.check_for_changes() {
            match self.refresh_modules() {
                Ok(()) => true,
                Err(err) => {
                    if err.is_process_gone() || err.os_error_code() == Some(libc::ENOENT) {
                        self.stop_refresh_after_exit = true;
                        tracing::debug!(
                            target: "chronon::unwinder::native",
                            "Skipping native module refresh after target exit: {err}"
                        );
                    } else {
                        tracing::warn!(
                            target: "chronon::unwinder::native",
                            "Failed to refresh native modules after change detection: {err}"
                        );
                    }
                    false
                }
            }
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_native_config_default() {
        let config = NativeConfig::default();
        assert_eq!(
            config.stack_size,
            chronon_python_engine::constants::DEFAULT_NATIVE_STACK_SIZE as u32
        );
        assert!(config.symbolize);
        assert!(config.inline_frames);
        assert_eq!(config.max_frames, 1024);
    }
}

//! Adapt Stackpulse's registry to Chronon's memory reader and module state.
use super::types::{ElfSectionData, MappingBacking, ModuleInfo};
use crate::{JitSymbol, NativeUnwinderCore};
use chronon_process::{CoreFileProcess, LinuxProcess, ProcessMemory, RemoteAddress};
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use stackpulse_jit::{Mapping, MemoryReader, Registry, Update};
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(super) struct JitMemory(LinuxProcess);

impl MemoryReader for JitMemory {
    fn pid(&self) -> i32 {
        self.0.pid().as_raw()
    }

    fn read(&self, address: u64, bytes: &mut [u8]) -> io::Result<()> {
        let address = usize::try_from(address).map_err(io::Error::other)?;
        self.0
            .read(RemoteAddress::new(address), bytes)
            .map_err(io::Error::other)
    }
}

pub(super) struct CoreJitMemory<'a>(pub(super) &'a CoreFileProcess);

impl MemoryReader for CoreJitMemory<'_> {
    fn pid(&self) -> i32 {
        self.0.pid().as_raw()
    }

    fn read(&self, address: u64, bytes: &mut [u8]) -> io::Result<()> {
        self.0
            .read_from_core(address, bytes)
            .map_err(io::Error::other)
    }
}

impl Mapping for ModuleInfo {
    fn range(&self) -> Range<u64> {
        self.avma_range.clone()
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn file_offset(&self) -> u64 {
        self.file_off_start
    }

    fn executable(&self) -> bool {
        self.is_executable
    }

    fn file_identity(&self) -> Option<stackpulse_jit::FileIdentity> {
        self.file_identity
    }

    fn deleted(&self) -> bool {
        self.backing == MappingBacking::Deleted
    }
}

impl From<Arc<[u8]>> for ElfSectionData {
    fn from(bytes: Arc<[u8]>) -> Self {
        Self::owned(bytes)
    }
}

pub(super) struct JitDebugReader<M = JitMemory> {
    pub(super) registry: Registry<M, ElfSectionData>,
    symbols: HashMap<PathBuf, Vec<JitSymbol>>,
}

impl JitDebugReader {
    pub(super) fn new(process: LinuxProcess) -> Self {
        Self::with_memory(JitMemory(process))
    }
}

impl<M: MemoryReader> JitDebugReader<M> {
    pub(super) fn with_memory(memory: M) -> Self {
        Self {
            registry: Registry::new(memory),
            symbols: HashMap::default(),
        }
    }

    pub(super) fn apply_updates(
        &mut self,
        core: &mut NativeUnwinderCore,
    ) -> Option<Vec<JitSymbol>> {
        let mut retired = HashSet::default();
        let mut loaded = Vec::new();
        let mut changed = false;
        self.registry.drain_updates(|update| match update {
            Update::Removed { path } => {
                changed |= self.symbols.remove(&path).is_some();
                retired.insert(path);
            }
            Update::Loaded {
                path,
                modules,
                symbols,
            } => {
                if let Some(symbols) = symbols {
                    let module: Arc<str> = path.display().to_string().into();
                    self.symbols.insert(
                        path.clone(),
                        symbols
                            .into_iter()
                            .map(|symbol| JitSymbol {
                                range: symbol.range,
                                name: symbol
                                    .name
                                    .as_deref()
                                    .map(|name| crate::demangle_symbol(name).into()),
                                module: module.clone(),
                            })
                            .collect(),
                    );
                    changed = true;
                }
                loaded.push((path, modules));
            }
        });
        core.remove_jit_modules_for_paths(&retired);
        for (path, modules) in loaded {
            core.add_jit_modules_for_path(path, modules);
        }
        changed.then(|| self.symbols.values().flatten().cloned().collect())
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
#[path = "jit_tests.rs"]
mod tests;

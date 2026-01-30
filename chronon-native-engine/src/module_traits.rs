//! Common traits for module sources used by native unwinding.

use std::ops::Range;

/// Minimal interface for module records consumed by generic module lookup.
pub trait ModuleInfoRecord {
    /// Runtime address range of the module.
    fn avma_range(&self) -> &Range<u64>;

    /// Whether the module is a Python runtime module.
    fn is_python(&self) -> bool;
}

/// Trait for sources of loaded module information.
pub trait ModuleSource {
    /// Concrete module record type.
    type Module: ModuleInfoRecord;

    /// Get all loaded modules.
    fn modules(&self) -> &[Self::Module];

    /// Find the module containing the given address.
    fn find_module(&self, addr: u64) -> Option<&Self::Module> {
        self.modules()
            .iter()
            .find(|m| m.avma_range().contains(&addr))
    }

    /// Check if an address is in a Python runtime module.
    fn is_python_address(&self, addr: u64) -> bool {
        self.find_module(addr)
            .is_some_and(ModuleInfoRecord::is_python)
    }
}

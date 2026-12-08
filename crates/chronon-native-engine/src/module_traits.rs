//! Common traits for module sources used by native unwinding.

use std::ops::Range;

#[cfg(target_os = "linux")]
use std::ops::Deref;

#[cfg(target_os = "linux")]
use crate::error::{Error, Result};
#[cfg(target_os = "linux")]
use crate::linux::types::{ModuleInfo, ModuleMetadataMut};

/// Minimal interface for module records consumed by generic module lookup.
pub trait ModuleInfoRecord {
    /// Runtime address range of the module.
    fn avma_range(&self) -> &Range<u64>;

    /// Whether the module is a Python runtime module.
    fn is_python(&self) -> bool;
}

/// A module collection sorted by non-overlapping runtime address ranges.
///
/// Construction establishes the ordering required by [`SortedModules::find`].
/// The collection exposes shared slice access but no mutable access to module
/// records, so stored address ranges cannot invalidate binary search.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub(crate) struct SortedModules<T> {
    modules: Box<[T]>,
}

#[cfg(target_os = "linux")]
impl<T: ModuleInfoRecord> SortedModules<T> {
    /// Sort modules by address and reject reversed or overlapping ranges.
    pub(crate) fn new(mut modules: Vec<T>) -> Result<Self> {
        modules.sort_unstable_by_key(|module| module.avma_range().start);

        let mut previous_end = None;
        for module in &modules {
            let range = module.avma_range();
            if range.start > range.end {
                return Err(Error::InvalidModuleRange {
                    start: range.start,
                    end: range.end,
                });
            }
            if let Some(previous_end) = previous_end.filter(|end| *end > range.start) {
                return Err(Error::OverlappingModuleRange {
                    previous_end,
                    start: range.start,
                });
            }
            previous_end = Some(range.end);
        }

        Ok(Self {
            modules: modules.into_boxed_slice(),
        })
    }

    pub(crate) fn find(&self, addr: u64) -> Option<&T> {
        self.find_index(addr).map(|index| &self[index])
    }

    /// Return the index of the half-open mapping containing the address.
    pub(crate) fn find_index(&self, addr: u64) -> Option<usize> {
        let next = self.partition_point(|module| module.avma_range().start <= addr);
        let index = next.checked_sub(1)?;
        self[index].avma_range().contains(&addr).then_some(index)
    }
}

#[cfg(target_os = "linux")]
impl SortedModules<ModuleInfo> {
    pub(crate) fn iter_metadata_mut(&mut self) -> impl Iterator<Item = ModuleMetadataMut<'_>> + '_ {
        self.modules.iter_mut().map(ModuleInfo::metadata_mut)
    }
}

#[cfg(target_os = "linux")]
impl<T> Default for SortedModules<T> {
    fn default() -> Self {
        Self {
            modules: Box::default(),
        }
    }
}

#[cfg(target_os = "linux")]
impl<T> Deref for SortedModules<T> {
    type Target = [T];

    fn deref(&self) -> &Self::Target {
        &self.modules
    }
}

/// Trait for sources of loaded module information.
pub trait ModuleSource {
    /// Concrete module record type.
    type Module: ModuleInfoRecord;

    /// Get all loaded modules.
    /// Return loaded modules in the source's stable iteration order.
    fn modules(&self) -> &[Self::Module];

    /// Find the module containing the given address.
    /// Return the first module whose half-open range contains `addr`.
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

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct TestModule(Range<u64>);

    impl ModuleInfoRecord for TestModule {
        fn avma_range(&self) -> &Range<u64> {
            &self.0
        }

        fn is_python(&self) -> bool {
            false
        }
    }

    #[test]
    fn sorted_modules_orders_and_finds_ranges() {
        let modules =
            SortedModules::new(vec![TestModule(0x8000..0x9000), TestModule(0x2000..0x3000)])
                .unwrap();

        assert_eq!(modules[0].avma_range(), &(0x2000..0x3000));
        assert_eq!(modules[1].avma_range(), &(0x8000..0x9000));
        assert_eq!(
            modules.find(0x2000).map(ModuleInfoRecord::avma_range),
            Some(&(0x2000..0x3000))
        );
        assert_eq!(
            modules.find(0x2fff).map(ModuleInfoRecord::avma_range),
            Some(&(0x2000..0x3000))
        );
        assert!(modules.find(0x3000).is_none());
        assert!(modules.find(0x7000).is_none());
        assert_eq!(
            modules.find(0x8000).map(ModuleInfoRecord::avma_range),
            Some(&(0x8000..0x9000))
        );
    }

    #[test]
    fn sorted_modules_rejects_overlapping_ranges() {
        let error =
            SortedModules::new(vec![TestModule(0x2000..0x4000), TestModule(0x3000..0x5000)])
                .expect_err("overlapping ranges must be rejected");

        assert!(matches!(
            error,
            Error::OverlappingModuleRange {
                previous_end: 0x4000,
                start: 0x3000
            }
        ));
    }

    #[test]
    fn sorted_modules_rejects_reversed_ranges() {
        let reversed = Range {
            start: 0x4000,
            end: 0x2000,
        };
        let error = SortedModules::new(vec![TestModule(reversed)])
            .expect_err("reversed ranges must be rejected");

        assert!(matches!(
            error,
            Error::InvalidModuleRange {
                start: 0x4000,
                end: 0x2000
            }
        ));
    }
}

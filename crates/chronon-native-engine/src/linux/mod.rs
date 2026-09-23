//! Linux-specific native engine support.

mod core_modules;
pub(crate) mod elf_loader;
#[cfg(target_pointer_width = "64")]
mod jit;
mod modules;
#[cfg(target_pointer_width = "64")]
mod r_debug;
#[cfg(test)]
mod test_fixtures;
pub(crate) mod types;

pub use core_modules::CoreModuleLoader;
pub use modules::ModuleManager;
pub use r_debug::RDebugReader;
pub(crate) use types::ElfSectionData;
pub(crate) use types::MappingBacking;
pub(crate) use types::ModuleInfo;

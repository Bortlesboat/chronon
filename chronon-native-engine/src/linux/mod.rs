//! Linux-specific native engine support.

pub mod core_modules;
pub mod elf_loader;
pub mod modules;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub mod r_debug;
#[cfg(test)]
pub(crate) mod test_fixtures;
pub mod types;

pub use core_modules::CoreModuleLoader;
pub use modules::{LinkMapReader, ModuleManager};
pub use types::{ElfSectionData, ElfSectionInfo, ModuleInfo};

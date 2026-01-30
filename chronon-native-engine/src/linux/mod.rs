//! Linux-specific native engine support.

pub mod core_modules;
pub mod elf_loader;
pub mod modules;
pub mod ptrace;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub mod r_debug;

pub use core_modules::CoreModuleLoader;
pub use modules::{ElfSectionInfo, LinkMapReader, ModuleInfo, ModuleManager};
pub use ptrace::PtraceCapture;

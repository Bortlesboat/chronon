//! macOS-specific native engine support.

pub mod mach;
pub mod modules;
pub mod remote_memory;

use crate::error::{Error, Result};
use mach2::kern_return::KERN_SUCCESS;
use memmap2::Mmap;
use std::fs::File;
use std::path::Path;

pub(crate) use mach::MachCapture;
pub use mach::{get_thread_id, MachThreadInfo};
pub use modules::{native_macho_slice, DyldModuleManager, MachoSectionInfo, ModuleInfo};
pub use remote_memory::{ForeignMemory, SectionBytes, VmSubData};

/// Check Mach `kern_return_t` and convert to Result.
///
/// Reduces repeated `if kr != KERN_SUCCESS { return Err(...) }` patterns
/// when calling Mach kernel APIs.
#[inline]
pub fn check_kern_return(kr: i32, msg: &str) -> Result<()> {
    if kr == KERN_SUCCESS {
        Ok(())
    } else {
        Err(Error::MachKernel {
            operation: msg.to_string(),
            code: kr,
        })
    }
}

pub(crate) fn map_file_readonly(path: &Path) -> Result<Mmap> {
    let file = File::open(path)?;
    Ok(unsafe { Mmap::map(&file) }?)
}

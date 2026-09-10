//! macOS-specific native engine support.

mod mach;
mod modules;
mod remote_memory;

use crate::error::{Error, Result};
use mach2::kern_return::KERN_SUCCESS;
use memmap2::Mmap;
use std::fs::File;
use std::path::Path;

pub(crate) use mach::capture_stopped_thread;
pub use mach::{find_thread_act, get_thread_identifier, ThreadIdentifierInfo};
pub(crate) use modules::native_macho_slice;
pub use modules::DyldModuleManager;
pub(crate) use modules::ModuleInfo;
pub(crate) use remote_memory::{ForeignMemory, SectionBytes};

/// Check Mach `kern_return_t` and convert to Result.
///
/// Reduces repeated `if kr != KERN_SUCCESS { return Err(...) }` patterns
/// when calling Mach kernel APIs.
#[inline]
fn check_kern_return(kr: i32, msg: &str) -> Result<()> {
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
    // SAFETY: callers must keep the file unchanged while bytes from this map
    // are borrowed.
    Ok(unsafe { Mmap::map(&file) }?)
}

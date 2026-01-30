//! macOS-specific native engine support.

pub mod mach;
pub mod modules;

use crate::error::{Error, Result};
use mach2::kern_return::KERN_SUCCESS;

pub use mach::{get_thread_id, MachCapture, MachThreadInfo};
pub use modules::{DyldModuleManager, MachoSectionInfo, ModuleInfo};

/// Check Mach `kern_return_t` and convert to Result.
///
/// Reduces repeated `if kr != KERN_SUCCESS { return Err(...) }` patterns
/// when calling Mach kernel APIs.
#[inline]
pub fn check_kern_return(kr: i32, msg: &str) -> Result<()> {
    if kr == KERN_SUCCESS {
        Ok(())
    } else {
        Err(Error::RuntimeError(format!("{msg}: kern_return {kr}")))
    }
}

//! Shared Linux module and ELF metadata types.

use crate::{ModuleImageBase, ModuleInfoRecord};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

pub use chronon_process::elf::LoadSegment;

/// Information about a loaded module/DSO in the target process.
///
/// Each `ModuleInfo` represents a single memory mapping, not a whole library.
/// Multiple entries may share the same path but have different `avma_range`
/// values while sharing the same image-wide base.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleInfo {
    /// Module name (e.g., "libpython3.12.so.1.0")
    pub name: String,

    /// Full path to the module file
    pub path: PathBuf,

    /// Address range in process memory (AVMA - Actual Virtual Memory Address)
    pub avma_range: Range<u64>,

    /// Image-wide base addresses resolved from the ELF object.
    ///
    /// This is `None` until the mapping has been correlated back to the object
    /// file. Unwinding and Linux symbolization only use mappings with a
    /// resolved image base.
    pub image_base: Option<ModuleImageBase>,

    /// File offset corresponding to `avma_range.start`.
    pub file_off_start: u64,

    /// Whether this is the Python runtime module
    pub is_python: bool,

    /// Whether this mapping has executable permissions.
    pub is_executable: bool,

    /// ELF section information for framehop.
    pub section_info: Option<ElfSectionInfo>,
}

impl ModuleInfoRecord for ModuleInfo {
    fn avma_range(&self) -> &Range<u64> {
        &self.avma_range
    }

    fn is_python(&self) -> bool {
        self.is_python
    }
}

impl ModuleInfo {
    #[must_use]
    pub fn mapping_span(&self) -> u64 {
        self.avma_range.end.saturating_sub(self.avma_range.start)
    }
}

/// ELF section addresses and data needed for DWARF unwinding.
///
/// The `eh_frame` and `eh_frame_hdr` fields are wrapped in `Arc` to enable
/// cheap cloning when sharing section info between multiple memory mappings
/// of the same library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElfSectionInfo {
    /// Base stated virtual address from the first PT_LOAD segment.
    pub base_svma: u64,

    /// .text section range (SVMA)
    pub text_svma: Option<Range<u64>>,

    /// .text section range in file-offset space.
    pub text_file_range: Option<Range<u64>>,

    /// .eh_frame section address (SVMA)
    pub eh_frame_svma: Option<u64>,

    /// .eh_frame section data
    pub eh_frame: Option<Arc<[u8]>>,

    /// .eh_frame_hdr section address (SVMA)
    pub eh_frame_hdr_svma: Option<u64>,

    /// .eh_frame_hdr section data
    pub eh_frame_hdr: Option<Arc<[u8]>>,

    /// .got section range (SVMA)
    pub got_svma: Option<Range<u64>>,

    /// PT_LOAD segments sorted by file offset.
    pub load_segments: Vec<LoadSegment>,
}

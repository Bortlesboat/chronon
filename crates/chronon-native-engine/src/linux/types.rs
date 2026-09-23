//! Shared Linux module and ELF metadata types.

use crate::{ModuleImageBase, ModuleInfoRecord};
use memmap2::Mmap;
use std::fmt;
use std::ops::Deref;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chronon_process::elf::LoadSegment;

/// ELF section bytes backed by an owned buffer or a retained read-only map.
///
/// The validated range is part of the value. Clones keep the backing storage
/// alive and do not copy the section.
#[derive(Clone)]
pub struct ElfSectionData {
    storage: ElfSectionStorage,
    range: Range<usize>,
}

#[derive(Clone)]
enum ElfSectionStorage {
    Owned(Arc<[u8]>),
    Mmap(Arc<Mmap>),
}

impl ElfSectionData {
    #[must_use]
    pub(super) fn owned(data: impl Into<Arc<[u8]>>) -> Self {
        let data = data.into();
        Self {
            range: 0..data.len(),
            storage: ElfSectionStorage::Owned(data),
        }
    }

    pub(super) fn mmap(mmap: Arc<Mmap>, range: Range<usize>) -> Option<Self> {
        (range.start <= range.end && range.end <= mmap.len()).then_some(Self {
            storage: ElfSectionStorage::Mmap(mmap),
            range,
        })
    }
}

impl Deref for ElfSectionData {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        match &self.storage {
            ElfSectionStorage::Owned(data) => &data[self.range.clone()],
            ElfSectionStorage::Mmap(mmap) => &mmap[self.range.clone()],
        }
    }
}

impl AsRef<[u8]> for ElfSectionData {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl fmt::Debug for ElfSectionData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ElfSectionData")
            .field("len", &self.len())
            .finish()
    }
}

impl PartialEq for ElfSectionData {
    fn eq(&self, other: &Self) -> bool {
        self.deref() == other.deref()
    }
}

/// Describes whether a pathname still refers to the mapped inode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum MappingBacking {
    /// The mapped inode is still linked at the reported path.
    Linked,
    /// The inode was unlinked. The path can now refer to different bytes.
    Deleted,
}

/// One mapping of a loaded ELF image.
///
/// Mappings of the same image have separate AVMA ranges and file offsets, but
/// share an image base and unwind-section data after ELF correlation.
#[derive(Debug, PartialEq)]
pub struct ModuleInfo {
    /// Module name (e.g., "libpython3.12.so.1.0")
    pub(crate) name: String,

    /// Full path to the module file
    pub path: PathBuf,

    /// Address range in process memory (AVMA - Actual Virtual Memory Address)
    /// Half-open range in the target address space.
    pub avma_range: Range<u64>,

    /// Image-wide base addresses resolved from the ELF object.
    ///
    /// This is `None` until the mapping has been correlated back to the object
    /// file. Unwinding and Linux symbolization only use mappings with a
    /// resolved image base.
    pub(crate) image_base: Option<ModuleImageBase>,

    /// File offset corresponding to `avma_range.start`.
    pub(crate) file_off_start: u64,

    /// Backing file identity, absent in core dumps.
    pub(crate) file_identity: Option<stackpulse_jit::FileIdentity>,

    /// Whether this is the Python runtime module
    pub is_python: bool,

    /// Whether this mapping has executable permissions.
    pub(crate) is_executable: bool,

    /// Whether the mapped inode remains linked at its reported pathname.
    pub(crate) backing: MappingBacking,

    /// ELF section information for framehop. Wrapped in `Arc` so multiple
    /// mappings of the same library and the elf-section cache share storage
    /// without deep-cloning `Box<[LoadSegment]>` per copy.
    /// Image-wide data shared by all mappings of this load.
    pub(super) section_info: Option<Arc<ElfSectionInfo>>,
}

pub(crate) struct ModuleMetadataMut<'a> {
    pub(crate) path: &'a Path,
    pub(crate) avma_range: &'a Range<u64>,
    pub(crate) file_off_start: u64,
    pub(crate) image_base: &'a mut Option<ModuleImageBase>,
    pub(crate) is_python: &'a mut bool,
    pub(crate) section_info: &'a mut Option<Arc<ElfSectionInfo>>,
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
    pub(crate) fn metadata_mut(&mut self) -> ModuleMetadataMut<'_> {
        ModuleMetadataMut {
            path: &self.path,
            avma_range: &self.avma_range,
            file_off_start: self.file_off_start,
            image_base: &mut self.image_base,
            is_python: &mut self.is_python,
            section_info: &mut self.section_info,
        }
    }
}

/// ELF section addresses and data needed for DWARF unwinding.
///
/// `eh_frame` and `eh_frame_hdr` clone cheaply so multiple mappings of the same
/// library share storage.
#[derive(Debug, PartialEq)]
pub(crate) struct ElfSectionInfo {
    /// Base stated virtual address from the first PT_LOAD segment.
    pub(super) base_svma: u64,

    /// .text section range (SVMA)
    pub(super) text_svma: Option<Range<u64>>,

    /// .text section range in file-offset space.
    pub(super) text_file_range: Option<Range<u64>>,

    /// .eh_frame section address (SVMA)
    pub(super) eh_frame_svma: Option<u64>,

    /// .eh_frame section data
    pub(super) eh_frame: Option<ElfSectionData>,

    /// .eh_frame_hdr section address (SVMA)
    pub(super) eh_frame_hdr_svma: Option<u64>,

    /// .eh_frame_hdr section data
    pub(super) eh_frame_hdr: Option<ElfSectionData>,

    /// .got section range (SVMA)
    pub(super) got_svma: Option<Range<u64>>,

    /// PT_LOAD segments sorted by file offset.
    pub(super) load_segments: Box<[LoadSegment]>,
}

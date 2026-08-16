//! Core-file memory reader for reconstructing Python process state from Linux
//! core files.

mod command_line;
mod libraries;
mod memory;
mod notes;
mod thread_state;

pub use thread_state::CoreThreadState;

use std::cell::RefCell;
use std::collections::HashMap;
#[cfg(test)]
use std::ffi::OsString;
use std::fs::File;
#[cfg(test)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use goblin::container::Ctx;
use goblin::elf::header::ET_CORE;
use goblin::elf::note::NT_PRPSINFO;
use goblin::elf::program_header::{ProgramHeader, PT_LOAD};
use goblin::elf::Elf;
#[cfg(test)]
use libc::AT_PAGESZ;
use memmap2::Mmap;
use scroll::Endian;

use memory::CachedElf;

#[cfg(target_endian = "little")]
const NATIVE_ENDIAN: Endian = scroll::LE;
#[cfg(target_endian = "big")]
const NATIVE_ENDIAN: Endian = scroll::BE;

use crate::debug_log;
#[cfg(test)]
use crate::elf::LinkMap;
use crate::{Error, ObjectFormat, Result};

#[cfg(test)]
use libraries::{nt_file_offset_unit, nt_file_target_page_size, DEFAULT_CORE_PAGE_SIZE};

/// Method for discovering shared libraries in core files
#[derive(Debug, Clone, Copy)]
pub enum LibDiscoveryMethod {
    Auto,
    Rendezvous,
    NtFile,
}

/// A shared library mapping discovered from NT_FILE or the `link_map` chain.
///
/// When discovered from NT_FILE, each entry represents a single memory mapping
/// with precise address ranges and file offsets. Rendezvous entries represent
/// a whole library (avma_start is the load bias from link_map, avma_end is
/// computed from PT_LOAD extent), while NT_FILE entries represent individual
/// per-mapping segments with exact file offsets.
#[derive(Debug, Clone)]
pub struct SharedLibrary {
    pub path: PathBuf,
    /// Start of this mapping in process address space (AVMA).
    /// For rendezvous entries: the load bias (base_addr from link_map).
    pub avma_start: u64,
    /// End of this mapping (exclusive).
    pub avma_end: u64,
    /// File offset corresponding to avma_start. 0 for rendezvous entries.
    pub file_off_start: u64,
    /// Target memory page size for mapping correlation. 0 for rendezvous entries.
    pub page_size: u64,
    /// True when this entry comes from the rendezvous (link_map) chain.
    /// Rendezvous entries use avma_start as a load bias and need base_addr
    /// style ELF lookups, while NT_FILE entries use direct file offsets.
    pub is_rendezvous: bool,
}

/// Core file process handle implementing `ProcessMemory`
pub struct CoreFileProcess {
    source_path: PathBuf,
    mmap: Arc<Mmap>,
    ctx: Ctx,
    program_headers: Vec<ProgramHeader>,
    segments: Vec<ProgramHeader>,
    shared_libs: Vec<SharedLibrary>,
    elf_cache: RefCell<HashMap<PathBuf, CachedElf>>,
    executable_path: Option<PathBuf>,
}

impl Clone for CoreFileProcess {
    fn clone(&self) -> Self {
        Self {
            source_path: self.source_path.clone(),
            mmap: Arc::clone(&self.mmap),
            ctx: self.ctx,
            program_headers: self.program_headers.clone(),
            segments: self.segments.clone(),
            shared_libs: self.shared_libs.clone(),
            elf_cache: RefCell::new(HashMap::new()),
            executable_path: self.executable_path.clone(),
        }
    }
}

impl CoreFileProcess {
    /// Get the shared libraries loaded in this core file.
    #[must_use]
    pub fn shared_libs(&self) -> &[SharedLibrary] {
        &self.shared_libs
    }

    /// Return the command line recorded in a core file without fully opening it.
    ///
    /// # Errors
    /// Returns an error if the file cannot be opened, mapped, or parsed as an ELF core.
    pub fn command_line_from_path(core_path: &Path) -> Result<Option<String>> {
        let file = File::open(core_path).map_err(|e| {
            Error::Io(e).with_context(format!("cannot open core file '{}'", core_path.display()))
        })?;

        let mmap = unsafe { Mmap::map(&file) }.map_err(|e| {
            Error::Io(e).with_context(format!(
                "cannot memory map core file '{}'",
                core_path.display()
            ))
        })?;

        let elf = Elf::parse(&mmap).map_err(|source| Error::BinaryParse {
            format: ObjectFormat::ElfCore,
            path: Some(core_path.to_path_buf()),
            source,
        })?;

        if elf.header.e_type != ET_CORE {
            return Err(Error::InvalidData(format!(
                "'{}' is not a core file (e_type={}, expected ET_CORE={})",
                core_path.display(),
                elf.header.e_type,
                ET_CORE
            )));
        }

        let segments = Self::parse_load_segments(&elf);
        let prpsinfo = Self::find_note_descriptor_in_elf(&elf, &mmap, NT_PRPSINFO)?;
        Ok(command_line::from_core_image(
            &segments,
            &mmap,
            prpsinfo.as_deref(),
        ))
    }

    /// Open and parse a core file for memory reading.
    ///
    /// # Errors
    /// Returns an error if the core file cannot be opened, parsed, or is not a valid ELF core.
    pub fn open(core_path: &Path, lib_method: LibDiscoveryMethod) -> Result<Self> {
        let file = File::open(core_path).map_err(|e| {
            Error::Io(e).with_context(format!("cannot open core file '{}'", core_path.display()))
        })?;

        let mmap = unsafe { Mmap::map(&file) }.map_err(|e| {
            Error::Io(e).with_context(format!(
                "cannot memory map core file '{}'",
                core_path.display()
            ))
        })?;

        let (segments, program_headers, e_type, ctx) = {
            let elf = Elf::parse(&mmap).map_err(|source| Error::BinaryParse {
                format: ObjectFormat::ElfCore,
                path: Some(core_path.to_path_buf()),
                source,
            })?;

            let e_type = elf.header.e_type;
            let segments = Self::parse_load_segments(&elf);
            let program_headers = elf.program_headers.clone();
            let ctx = Ctx::new(
                elf.header
                    .container()
                    .map_err(|source| Error::BinaryParse {
                        format: ObjectFormat::ElfCore,
                        path: Some(core_path.to_path_buf()),
                        source,
                    })?,
                elf.header
                    .endianness()
                    .map_err(|source| Error::BinaryParse {
                        format: ObjectFormat::ElfCore,
                        path: Some(core_path.to_path_buf()),
                        source,
                    })?,
            );

            (segments, program_headers, e_type, ctx)
        };

        if e_type != ET_CORE {
            return Err(Error::InvalidData(format!(
                "'{}' is not a core file (e_type={}, expected ET_CORE={})",
                core_path.display(),
                e_type,
                ET_CORE
            )));
        }
        #[cfg(target_pointer_width = "64")]
        if !ctx.is_big() {
            return Err(Error::InvalidData(
                "Cannot read a 32-bit core file from a 64-bit build".into(),
            ));
        }
        if ctx.le != NATIVE_ENDIAN {
            return Err(Error::InvalidData(
                "Cannot read a core file with non-native endianness".into(),
            ));
        }

        let mut process = Self {
            source_path: core_path.to_path_buf(),
            mmap: Arc::new(mmap),
            ctx,
            program_headers,
            segments,
            shared_libs: Vec::new(),
            elf_cache: RefCell::new(HashMap::new()),
            executable_path: None,
        };

        process.extract_executable_path_from_nt_file()?;

        debug_log!(
            "Library discovery method",
            "Library discovery method: {:?}",
            lib_method
        );

        match lib_method {
            LibDiscoveryMethod::Auto => {
                if let Err(e) = process.find_shared_libraries() {
                    debug_log!(
                        "Rendezvous fallback",
                        "Rendezvous failed: {}, falling back to NT_FILE",
                        e
                    );
                    if let Err(e2) = process.find_shared_libraries_from_nt_file() {
                        debug_log!("NT_FILE fallback failed", "NT_FILE also failed: {}", e2);
                    }
                }
            }
            LibDiscoveryMethod::Rendezvous => {
                process.find_shared_libraries()?;
            }
            LibDiscoveryMethod::NtFile => {
                process.find_shared_libraries_from_nt_file()?;
            }
        }

        Ok(process)
    }

    fn parse_load_segments(elf: &Elf) -> Vec<ProgramHeader> {
        let mut segments: Vec<ProgramHeader> = elf
            .program_headers
            .iter()
            .filter(|ph| ph.p_type == PT_LOAD)
            .cloned()
            .collect();
        segments.sort_by_key(|s| s.p_vaddr);
        segments
    }
}

#[cfg(test)]
#[path = "corefile_tests.rs"]
mod tests;

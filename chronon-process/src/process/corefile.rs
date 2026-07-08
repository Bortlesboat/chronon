//! Core-file memory reader for reconstructing Python process state from Linux
//! core files.

mod command_line;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::File;
#[cfg(test)]
use std::os::unix::ffi::OsStrExt;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use goblin::container::Ctx;
use goblin::elf::dynamic::{Dyn, DT_DEBUG, DT_NULL};
use goblin::elf::header::ET_CORE;
use goblin::elf::note::{NT_FILE, NT_PRPSINFO, NT_PRSTATUS};
use goblin::elf::program_header::{ProgramHeader, PT_DYNAMIC, PT_LOAD, PT_PHDR};
use goblin::elf::Elf;
use libc::{AT_PAGESZ, AT_PHDR, AT_PHENT, AT_PHNUM, NT_AUXV};
#[cfg(target_arch = "x86_64")]
use libc::{RBP, RIP, RSP};
use memmap2::Mmap;
use scroll::{Endian, Pread};

#[cfg(target_endian = "little")]
const NATIVE_ENDIAN: Endian = scroll::LE;
#[cfg(target_endian = "big")]
const NATIVE_ENDIAN: Endian = scroll::BE;

use crate::debug_log;
use crate::types::address::{NativeThreadId, RemoteAddress};
use crate::types::error::{BinaryFormat, Error, Result};
#[cfg(target_arch = "aarch64")]
use crate::types::registers::Aarch64Regs;
use crate::types::registers::CapturedRegs;
#[cfg(target_arch = "x86_64")]
use crate::types::registers::X86_64Regs;

use super::ProcessMemory;

/// `NT_FILE` header size: count (u64) + file-offset unit (u64) = 16 bytes.
const NT_FILE_HEADER_SIZE: usize = 16;

/// `NT_FILE` entry size: start (u64) + end (u64) + `page_offset` (u64) = 24 bytes
const NT_FILE_ENTRY_SIZE: usize = 24;

const DEFAULT_CORE_PAGE_SIZE: u64 = 0x1000;
const MAX_CORE_PAGE_SIZE: u64 = 0x10000;

/// `elf_siginfo` - signal info embedded in prstatus
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct ElfSiginfo {
    signo: i32,
    code: i32,
    errno: i32,
}

/// prstatus timeval
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct PrTimeval {
    tv_sec: i64,
    tv_usec: i64,
}

/// `elf_prstatus` for `x86_64`
#[cfg(target_arch = "x86_64")]
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct ElfPrstatus {
    pr_info: ElfSiginfo,
    pr_cursig: i16,
    _pad1: [u8; 2],
    pr_sigpend: u64,
    pr_sighold: u64,
    pr_pid: i32,
    pr_ppid: i32,
    pr_pgrp: i32,
    pr_sid: i32,
    pr_utime: PrTimeval,
    pr_stime: PrTimeval,
    pr_cutime: PrTimeval,
    pr_cstime: PrTimeval,
    pr_reg: [u64; 27],
    pr_fpvalid: i32,
}

/// elf_prstatus for aarch64
#[cfg(target_arch = "aarch64")]
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct ElfPrstatus {
    pr_info: ElfSiginfo,
    pr_cursig: i16,
    _pad1: [u8; 2],
    pr_sigpend: u64,
    pr_sighold: u64,
    pr_pid: i32,
    pr_ppid: i32,
    pr_pgrp: i32,
    pr_sid: i32,
    pr_utime: PrTimeval,
    pr_stime: PrTimeval,
    pr_cutime: PrTimeval,
    pr_cstime: PrTimeval,
    pr_reg: [u64; 34],
    pr_fpvalid: i32,
}

const PRSTATUS_PR_PID_OFFSET: usize = std::mem::offset_of!(ElfPrstatus, pr_pid);
const PRSTATUS_PR_REG_OFFSET: usize = std::mem::offset_of!(ElfPrstatus, pr_reg);

#[cfg(target_arch = "x86_64")]
const X86_64_REG_RBP: usize = RBP as usize;
#[cfg(target_arch = "x86_64")]
const X86_64_REG_RIP: usize = RIP as usize;
#[cfg(target_arch = "x86_64")]
const X86_64_REG_RSP: usize = RSP as usize;

#[cfg(target_arch = "aarch64")]
const AARCH64_REG_FP: usize = 29;
#[cfg(target_arch = "aarch64")]
const AARCH64_REG_LR: usize = 30;
#[cfg(target_arch = "aarch64")]
const AARCH64_REG_SP: usize = 31;
#[cfg(target_arch = "aarch64")]
const AARCH64_REG_PC: usize = 32;

#[derive(Debug, Clone, Copy)]
struct ProgramHeaderInfo {
    phdr: u64,
    phnum: u64,
    phent: u64,
}

/// Method for discovering shared libraries in core files
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LibDiscoveryMethod {
    #[default]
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

/// Thread state extracted from `NT_PRSTATUS` notes in core files
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreThreadState {
    pub tid: NativeThreadId,
    pub regs: CapturedRegs,
}

struct CachedElf {
    mmap: Mmap,
    load_segments: Vec<ProgramHeader>,
}

#[cfg(target_pointer_width = "64")]
#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct RDebug {
    r_version: i32,
    _pad: i32,
    r_map: u64,
    r_brk: u64,
    r_state: i32,
    _pad2: i32,
    r_ldbase: u64,
}

#[cfg(target_pointer_width = "32")]
#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct RDebug {
    r_version: i32,
    r_map: u32,
    r_brk: u32,
    r_state: i32,
    r_ldbase: u32,
}

#[cfg(target_pointer_width = "64")]
#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct LinkMap {
    addr: u64,
    name: u64,
    ld: u64,
    next: u64,
    prev: u64,
}

#[cfg(target_pointer_width = "32")]
#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct LinkMap {
    addr: u32,
    name: u32,
    ld: u32,
    next: u32,
    prev: u32,
}

/// Core file process handle implementing `ProcessMemory`
pub struct CoreFileProcess {
    source_path: PathBuf,
    mmap: Arc<Mmap>,
    ctx: Ctx,
    program_headers: Vec<ProgramHeader>,
    segments: Vec<ProgramHeader>,
    pub shared_libs: Vec<SharedLibrary>,
    elf_cache: RefCell<HashMap<PathBuf, CachedElf>>,
    pub python_binary_path: Option<PathBuf>,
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
            python_binary_path: self.python_binary_path.clone(),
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

    /// Return the command line recorded in this core file, if present.
    pub fn command_line(&self) -> Result<Option<String>> {
        let prpsinfo = self.find_note_descriptor(NT_PRPSINFO)?;
        Ok(command_line::from_core_image(
            &self.segments,
            &self.mmap,
            prpsinfo.as_deref(),
        ))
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
            format: BinaryFormat::ElfCore,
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
                format: BinaryFormat::ElfCore,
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
                        format: BinaryFormat::ElfCore,
                        path: Some(core_path.to_path_buf()),
                        source,
                    })?,
                elf.header
                    .endianness()
                    .map_err(|source| Error::BinaryParse {
                        format: BinaryFormat::ElfCore,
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
        #[cfg(target_pointer_width = "32")]
        if ctx.is_big() {
            return Err(Error::InvalidData(
                "Cannot read a 64-bit core file from a 32-bit build".into(),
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
            python_binary_path: None,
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

        process.python_binary_path = process.find_python_library().map(|lib| lib.path.clone());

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

    fn find_shared_libraries(&mut self) -> Result<()> {
        let phdr_info = self.find_phdr_info_from_auxv()?;
        let phdr_size = ProgramHeader::size(self.ctx);
        if phdr_info.phent < phdr_size as u64 {
            return Err(Error::InvalidData(format!(
                "ELF program header size {} is smaller than expected {phdr_size}",
                phdr_info.phent
            )));
        }

        let mut pt_dynamic_vaddr = 0u64;
        let mut pt_phdr_vaddr = 0u64;
        let mut phdr_buf = [0u8; goblin::elf64::program_header::SIZEOF_PHDR];

        for i in 0..phdr_info.phnum {
            let phdr_offset = i
                .checked_mul(phdr_info.phent)
                .ok_or_else(|| Error::InvalidData("Program header offset overflow".into()))?;
            let phdr_addr = phdr_info
                .phdr
                .checked_add(phdr_offset)
                .ok_or_else(|| Error::InvalidData("Program header address overflow".into()))?;
            self.read_from_core(phdr_addr, &mut phdr_buf[..phdr_size])?;
            let phdr: ProgramHeader = phdr_buf[..phdr_size].pread_with(0, self.ctx).map_err(
                |source: goblin::error::Error| Error::CoreDataParse {
                    context: "program header".to_string(),
                    source: Box::new(source),
                },
            )?;

            if phdr.p_type == PT_PHDR {
                pt_phdr_vaddr = phdr.p_vaddr;
            } else if phdr.p_type == PT_DYNAMIC {
                pt_dynamic_vaddr = phdr.p_vaddr;
            }
        }

        if pt_dynamic_vaddr == 0 {
            return Err(Error::InvalidData("No PT_DYNAMIC found in memory".into()));
        }

        let relocation = if pt_phdr_vaddr != 0 {
            phdr_info
                .phdr
                .checked_sub(pt_phdr_vaddr)
                .ok_or_else(|| Error::InvalidData("Program header relocation underflow".into()))?
        } else {
            0
        };

        let dynamic_addr = pt_dynamic_vaddr
            .checked_add(relocation)
            .ok_or_else(|| Error::InvalidData("Dynamic section address overflow".into()))?;
        let dt_debug_ptr = self.find_dt_debug(dynamic_addr)?;

        if dt_debug_ptr == 0 {
            return Err(Error::InvalidData("DT_DEBUG is null".into()));
        }

        let r_debug = self.read_r_debug(dt_debug_ptr)?;
        self.shared_libs.extend(self.walk_link_map(r_debug.r_map)?);

        Ok(())
    }

    fn find_note_descriptor_in_bytes(bytes: &[u8], note_type: u32) -> Result<Option<Vec<u8>>> {
        let elf = Elf::parse(bytes).map_err(|source| Error::BinaryParse {
            format: BinaryFormat::ElfCore,
            path: None,
            source,
        })?;
        Self::find_note_descriptor_in_elf(&elf, bytes, note_type)
    }

    fn find_note_descriptor_in_elf(
        elf: &Elf<'_>,
        bytes: &[u8],
        note_type: u32,
    ) -> Result<Option<Vec<u8>>> {
        let Some(notes) = elf.iter_note_headers(bytes) else {
            return Ok(None);
        };

        for note in notes {
            let note = note.map_err(|source| Error::CoreNoteParse { source })?;
            if note.n_type == note_type && note.name == "CORE" {
                return Ok(Some(note.desc.to_vec()));
            }
        }
        Ok(None)
    }

    fn find_note_descriptor(&self, note_type: u32) -> Result<Option<Vec<u8>>> {
        Self::find_note_descriptor_in_bytes(&self.mmap, note_type)
    }

    fn find_shared_libraries_from_nt_file(&mut self) -> Result<()> {
        let desc_data = self
            .find_note_descriptor(NT_FILE)?
            .ok_or_else(|| Error::InvalidData("NT_FILE note not found".into()))?;
        self.parse_nt_file_content(&desc_data)
    }

    fn extract_executable_path_from_nt_file(&mut self) -> Result<()> {
        let Some(desc_data) = self.find_note_descriptor(NT_FILE)? else {
            return Ok(());
        };

        if desc_data.len() < NT_FILE_HEADER_SIZE {
            return Ok(());
        }

        let Ok(count) = desc_data.pread_with::<u64>(0, self.ctx.le) else {
            return Ok(());
        };
        let Ok(count) = usize::try_from(count) else {
            return Ok(());
        };
        if count == 0 {
            return Ok(());
        }

        let Some(entries_end) = count
            .checked_mul(NT_FILE_ENTRY_SIZE)
            .and_then(|size| NT_FILE_HEADER_SIZE.checked_add(size))
        else {
            return Ok(());
        };
        if entries_end >= desc_data.len() {
            return Ok(());
        }

        let str_end = desc_data[entries_end..]
            .iter()
            .position(|&b| b == 0)
            .map_or(desc_data.len(), |p| entries_end + p);

        let path = &desc_data[entries_end..str_end];
        if !path.is_empty() {
            self.executable_path = Some(PathBuf::from(OsString::from_vec(path.to_vec())));
        }
        Ok(())
    }

    fn parse_nt_file_content(&mut self, data: &[u8]) -> Result<()> {
        let nt_file_offset_unit = nt_file_offset_unit(data, self.ctx.le)?;
        let target_page_size = self.nt_file_mapping_page_size(nt_file_offset_unit)?;
        self.shared_libs
            .extend(Self::parse_shared_libraries_from_nt_file(
                data,
                nt_file_offset_unit,
                target_page_size,
                self.ctx.le,
            )?);
        Ok(())
    }

    fn parse_shared_libraries_from_nt_file(
        data: &[u8],
        nt_file_offset_unit: u64,
        target_page_size: u64,
        endian: Endian,
    ) -> Result<Vec<SharedLibrary>> {
        const MAX_NT_FILE_ENTRIES: usize = 65536;

        if data.len() < NT_FILE_HEADER_SIZE {
            return Err(Error::InvalidData("NT_FILE too small".into()));
        }

        let count = data
            .pread_with::<u64>(0, endian)
            .map_err(|source| Error::CoreDataParse {
                context: "NT_FILE header".to_string(),
                source: Box::new(source),
            })?;
        let count = usize::try_from(count)
            .map_err(|_| Error::InvalidData("NT_FILE count does not fit in usize".into()))?;

        if count > MAX_NT_FILE_ENTRIES {
            return Err(Error::InvalidData(format!(
                "NT_FILE count {count} exceeds maximum {MAX_NT_FILE_ENTRIES}"
            )));
        }

        let entries_size = count
            .checked_mul(NT_FILE_ENTRY_SIZE)
            .ok_or_else(|| Error::InvalidData("NT_FILE entries size overflow".into()))?;
        let entries_end = NT_FILE_HEADER_SIZE
            .checked_add(entries_size)
            .ok_or_else(|| Error::InvalidData("NT_FILE entries offset overflow".into()))?;
        if entries_end > data.len() {
            return Err(Error::InvalidData("NT_FILE entries truncated".into()));
        }

        let mut entries = Vec::with_capacity(count);
        let mut offset = NT_FILE_HEADER_SIZE;
        for i in 0..count {
            let start: u64 =
                data.gread_with(&mut offset, endian)
                    .map_err(|source| Error::CoreDataParse {
                        context: format!("NT_FILE entry {i} start"),
                        source: Box::new(source),
                    })?;
            let end: u64 =
                data.gread_with(&mut offset, endian)
                    .map_err(|source| Error::CoreDataParse {
                        context: format!("NT_FILE entry {i} end"),
                        source: Box::new(source),
                    })?;
            let page_offset: u64 =
                data.gread_with(&mut offset, endian)
                    .map_err(|source| Error::CoreDataParse {
                        context: format!("NT_FILE entry {i} page offset"),
                        source: Box::new(source),
                    })?;
            entries.push((start, end, page_offset));
        }

        // Emit one SharedLibrary per mapping (not deduplicated by path).
        // Each NT_FILE entry represents a single memory mapping with its own
        // file offset. Multiple mappings of the same file are kept separate
        // so that per-mapping bases can be computed correctly.
        let mut shared_libs = Vec::with_capacity(count);
        let mut str_offset = entries_end;

        for (start, end, page_offset) in entries {
            let str_end = data[str_offset..]
                .iter()
                .position(|&b| b == 0)
                .map_or(data.len(), |p| str_offset + p);

            let path = &data[str_offset..str_end];

            if !path.is_empty() {
                let file_off_start =
                    page_offset
                        .checked_mul(nt_file_offset_unit)
                        .ok_or_else(|| {
                            Error::InvalidData(format!(
                                "NT_FILE page offset 0x{page_offset:x} overflows file offset unit 0x{nt_file_offset_unit:x}"
                            ))
                        })?;

                shared_libs.push(SharedLibrary {
                    path: PathBuf::from(OsString::from_vec(path.to_vec())),
                    avma_start: start,
                    avma_end: end,
                    file_off_start,
                    page_size: target_page_size,
                    is_rendezvous: false,
                });
            }

            if str_end == data.len() {
                break;
            }
            str_offset = str_end + 1;
        }

        Ok(shared_libs)
    }

    fn nt_file_mapping_page_size(&self, nt_file_offset_unit: u64) -> Result<u64> {
        Ok(nt_file_target_page_size(
            nt_file_offset_unit,
            self.find_auxv_entry(AT_PAGESZ)?,
        ))
    }

    fn find_auxv_entry(&self, target_type: u64) -> Result<Option<u64>> {
        let Some(desc_data) = self.find_note_descriptor(NT_AUXV as u32)? else {
            return Ok(None);
        };
        Ok(Self::find_auxv_entry_in_descriptor(&desc_data, target_type))
    }

    fn find_auxv_entry_in_descriptor(desc_data: &[u8], target_type: u64) -> Option<u64> {
        crate::auxv::AuxvEntries::new(desc_data, 8)?
            .filter_map(|(entry_type, value)| (entry_type == target_type).then_some(value))
            .last()
    }

    fn find_phdr_info_from_auxv(&self) -> Result<ProgramHeaderInfo> {
        let desc_data = self
            .find_note_descriptor(NT_AUXV as u32)?
            .ok_or_else(|| Error::InvalidData("NT_AUXV note not found".into()))?;

        let at_phdr = Self::find_auxv_entry_in_descriptor(&desc_data, AT_PHDR);
        let at_phnum = Self::find_auxv_entry_in_descriptor(&desc_data, AT_PHNUM);
        let at_phent = Self::find_auxv_entry_in_descriptor(&desc_data, AT_PHENT);

        match (at_phdr, at_phnum, at_phent) {
            (Some(phdr), Some(phnum), Some(phent)) => Ok(ProgramHeaderInfo { phdr, phnum, phent }),
            (None, _, _) => Err(Error::InvalidData("AT_PHDR not found".into())),
            (_, None, _) => Err(Error::InvalidData("AT_PHNUM not found".into())),
            (_, _, None) => Err(Error::InvalidData("AT_PHENT not found".into())),
        }
    }

    fn find_dt_debug(&self, dynamic_addr: u64) -> Result<u64> {
        const MAX_DYNAMIC_ENTRIES: usize = 4096;
        let dyn_size = Dyn::size(self.ctx.container);
        let mut buf = [0u8; goblin::elf64::dynamic::SIZEOF_DYN];

        for index in 0..MAX_DYNAMIC_ENTRIES {
            let offset = u64::try_from(index)
                .ok()
                .and_then(|index| index.checked_mul(dyn_size as u64))
                .ok_or_else(|| Error::InvalidData("Dynamic entry offset overflow".into()))?;
            let addr = dynamic_addr
                .checked_add(offset)
                .ok_or_else(|| Error::InvalidData("Dynamic entry address overflow".into()))?;
            self.read_from_core(addr, &mut buf[..dyn_size])?;
            let dyn_entry: Dyn = buf[..dyn_size].pread_with(0, self.ctx).map_err(
                |source: goblin::error::Error| Error::CoreDataParse {
                    context: "dynamic entry".to_string(),
                    source: Box::new(source),
                },
            )?;

            if dyn_entry.d_tag == DT_NULL {
                break;
            }

            if dyn_entry.d_tag == DT_DEBUG {
                return Ok(dyn_entry.d_val);
            }
        }

        Err(Error::InvalidData("DT_DEBUG not found".into()))
    }

    fn read_r_debug(&self, addr: u64) -> Result<RDebug> {
        self.read_struct_from_core(addr)
    }

    fn walk_link_map(&self, mut link_map_ptr: u64) -> Result<Vec<SharedLibrary>> {
        const MAX_LINK_MAP_ENTRIES: usize = 4096;

        let mut is_first = true;
        let mut shared_libs = Vec::new();
        let mut visited = HashSet::new();

        while link_map_ptr != 0 {
            if visited.len() >= MAX_LINK_MAP_ENTRIES {
                return Err(Error::InvalidData("Too many link_map entries".into()));
            }
            if !visited.insert(link_map_ptr) {
                return Err(Error::InvalidData("link_map cycle detected".into()));
            }

            let link_map: LinkMap = self.read_struct_from_core(link_map_ptr)?;

            let name = if link_map.name != 0 {
                self.read_string_from_core(link_map.name)?
            } else {
                OsString::new()
            };

            let path = if name.is_empty() && is_first {
                self.executable_path.clone()
            } else if !name.is_empty() {
                Some(PathBuf::from(&name))
            } else {
                None
            };

            if let Some(p) = path {
                let avma_end = match self.compute_library_extent(&p, link_map.addr) {
                    Ok(avma_end) => avma_end,
                    Err(error) => {
                        debug_log!(
                            "Core library extent unavailable",
                            "Could not determine extent for '{}': {}",
                            p.display(),
                            error
                        );
                        0
                    }
                };
                shared_libs.push(SharedLibrary {
                    path: p,
                    avma_start: link_map.addr,
                    avma_end,
                    file_off_start: 0,
                    page_size: 0,
                    is_rendezvous: true,
                });
            }

            is_first = false;
            link_map_ptr = link_map.next;
        }

        Ok(shared_libs)
    }

    /// Compute a library's end address from its PT_LOAD segments on disk.
    fn compute_library_extent(&self, path: &Path, base_addr: u64) -> Result<u64> {
        self.with_cached_elf(path, |elf| {
            let mut max_vaddr_end: Option<u64> = None;
            for segment in &elf.load_segments {
                let end = segment
                    .p_vaddr
                    .checked_add(segment.p_memsz)
                    .ok_or_else(|| Error::CoreLibraryExtentOverflow {
                        path: path.to_path_buf(),
                    })?;
                max_vaddr_end = Some(max_vaddr_end.map_or(end, |maximum| maximum.max(end)));
            }
            let max_vaddr_end =
                max_vaddr_end.ok_or_else(|| Error::CoreLibraryHasNoLoadSegments {
                    path: path.to_path_buf(),
                })?;
            base_addr
                .checked_add(max_vaddr_end)
                .ok_or_else(|| Error::CoreLibraryExtentOverflow {
                    path: path.to_path_buf(),
                })
        })
    }

    fn read_string_from_core(&self, addr: u64) -> Result<OsString> {
        const CHUNK_SIZE: usize = 256;
        const MAX_STRING_LEN: usize = 4096;

        let mut result = Vec::with_capacity(CHUNK_SIZE);
        let mut current_addr = addr;

        while result.len() < MAX_STRING_LEN {
            let mut chunk = [0u8; CHUNK_SIZE];
            let remaining = MAX_STRING_LEN - result.len();
            let read_size = remaining.min(CHUNK_SIZE);

            match self.read_from_core(current_addr, &mut chunk[..read_size]) {
                Ok(()) => {
                    if let Some(null_pos) = chunk[..read_size].iter().position(|&b| b == 0) {
                        result.extend_from_slice(&chunk[..null_pos]);
                        break;
                    }
                    result.extend_from_slice(&chunk[..read_size]);
                    current_addr = current_addr
                        .checked_add(read_size as u64)
                        .ok_or_else(|| Error::InvalidData("String address overflow".into()))?;
                }
                Err(_) if !result.is_empty() => break,
                Err(e) => return Err(e),
            }
        }

        Ok(OsString::from_vec(result))
    }

    fn find_segment(&self, addr: u64) -> Option<&ProgramHeader> {
        let idx = self
            .segments
            .binary_search_by(|seg| seg.p_vaddr.cmp(&addr))
            .unwrap_or_else(|insert_pos| insert_pos.saturating_sub(1));

        self.segments.get(idx).filter(|seg| {
            addr.checked_sub(seg.p_vaddr)
                .is_some_and(|offset| offset < seg.p_memsz)
        })
    }

    fn segment_bytes<'a>(
        &'a self,
        segment: &ProgramHeader,
        addr: u64,
        len: usize,
    ) -> Option<&'a [u8]> {
        let offset = addr.checked_sub(segment.p_vaddr)?;
        let len = u64::try_from(len).ok()?;
        if offset.checked_add(len)? > segment.p_filesz {
            return None;
        }
        let start = usize::try_from(segment.p_offset.checked_add(offset)?).ok()?;
        let end = start.checked_add(usize::try_from(len).ok()?)?;
        self.mmap.get(start..end)
    }

    fn read_struct_from_core<T: bytemuck::Pod + bytemuck::Zeroable>(&self, addr: u64) -> Result<T> {
        let mut value = T::zeroed();
        self.read_from_core(addr, bytemuck::bytes_of_mut(&mut value))?;
        Ok(value)
    }

    // 64-bit only target: ELF u64 addresses and offsets fit in usize
    fn read_from_core(&self, addr: u64, buf: &mut [u8]) -> Result<()> {
        let segment = self.find_segment(addr).ok_or_else(|| Error::MemoryRead {
            address: addr as usize,
            size: buf.len(),
            source: std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Address not in any core segment",
            ),
        })?;

        let src = self
            .segment_bytes(segment, addr, buf.len())
            .ok_or_else(|| Error::MemoryRead {
                address: addr as usize,
                size: buf.len(),
                source: std::io::Error::new(std::io::ErrorKind::NotFound, "Address beyond filesz"),
            })?;
        buf.copy_from_slice(src);

        Ok(())
    }

    // 64-bit only target: ELF u64 addresses and offsets fit in usize
    fn read_impl(&self, addr: u64, buf: &mut [u8]) -> Result<()> {
        if let Some(segment) = self.find_segment(addr) {
            if let Some(src) = self.segment_bytes(segment, addr, buf.len()) {
                buf.copy_from_slice(src);
                return Ok(());
            }
        }

        self.read_from_elf_fallback(addr, buf)
    }

    // 64-bit only target: ELF u64 addresses fit in usize
    fn read_from_elf_fallback(&self, addr: u64, buf: &mut [u8]) -> Result<()> {
        let lib = self
            .shared_libs
            .iter()
            .find(|l| l.avma_end > 0 && addr >= l.avma_start && addr < l.avma_end)
            .ok_or_else(|| Error::MemoryRead {
                address: addr as usize,
                size: buf.len(),
                source: std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "Address not in any mapped library",
                ),
            })?;

        // NT_FILE entries carry a file_off_start for direct offset computation.
        // Rendezvous entries use base_addr-relative lookup through the library's
        // PT_LOAD segments.
        if !lib.is_rendezvous {
            let file_off = addr
                .checked_sub(lib.avma_start)
                .and_then(|offset| offset.checked_add(lib.file_off_start))
                .ok_or_else(|| Error::InvalidData("Library file offset overflow".into()))?;
            self.read_from_elf_file_at_offset(&lib.path, file_off, buf)
        } else {
            self.read_from_elf_file(&lib.path, lib.avma_start, addr, buf)
        }
    }

    fn with_cached_elf<T>(
        &self,
        path: &Path,
        f: impl FnOnce(&CachedElf) -> Result<T>,
    ) -> Result<T> {
        let mut cache = self.elf_cache.borrow_mut();

        if !cache.contains_key(path) {
            let elf = Self::load_elf_file(path)?;
            cache.insert(path.to_path_buf(), elf);
        }

        let elf = cache.get(path).ok_or_else(|| Error::ElfCacheEntryMissing {
            path: path.to_path_buf(),
        })?;
        f(elf)
    }

    // 64-bit only target: ELF u64 addresses and offsets fit in usize
    fn read_from_elf_file(
        &self,
        path: &Path,
        base_addr: u64,
        addr: u64,
        buf: &mut [u8],
    ) -> Result<()> {
        self.with_cached_elf(path, |elf| {
            let runtime_offset = addr
                .checked_sub(base_addr)
                .ok_or_else(|| Error::MemoryRead {
                    address: addr as usize,
                    size: buf.len(),
                    source: std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "Address precedes library base",
                    ),
                })?;

            for load_seg in &elf.load_segments {
                if runtime_offset
                    .checked_sub(load_seg.p_vaddr)
                    .is_some_and(|offset| offset < load_seg.p_filesz)
                {
                    let offset_in_seg = runtime_offset - load_seg.p_vaddr;
                    let Some(file_offset) = load_seg.p_offset.checked_add(offset_in_seg) else {
                        continue;
                    };
                    let Ok(start) = usize::try_from(file_offset) else {
                        continue;
                    };
                    let Some(end) = start.checked_add(buf.len()) else {
                        continue;
                    };

                    if let Some(src) = elf.mmap.get(start..end) {
                        buf.copy_from_slice(src);
                        return Ok(());
                    }
                }
            }

            Err(Error::MemoryRead {
                address: addr as usize,
                size: buf.len(),
                source: std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("Cannot find data in ELF file {}", path.display()),
                ),
            })
        })
    }

    /// Read from an ELF file at a known file offset (used by per-mapping NT_FILE entries).
    // 64-bit only target: ELF u64 addresses and offsets fit in usize
    fn read_from_elf_file_at_offset(
        &self,
        path: &Path,
        file_offset: u64,
        buf: &mut [u8],
    ) -> Result<()> {
        self.with_cached_elf(path, |elf| {
            let start = usize::try_from(file_offset).ok();
            let range = start.and_then(|start| start.checked_add(buf.len()).map(|end| start..end));

            if let Some(src) = range.and_then(|range| elf.mmap.get(range)) {
                buf.copy_from_slice(src);
                Ok(())
            } else {
                Err(Error::MemoryRead {
                    address: file_offset as usize,
                    size: buf.len(),
                    source: std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!(
                            "File offset 0x{:x} out of bounds in {}",
                            file_offset,
                            path.display()
                        ),
                    ),
                })
            }
        })
    }

    fn load_elf_file(path: &Path) -> Result<CachedElf> {
        let file = File::open(path).map_err(|e| {
            Error::Io(e).with_context(format!("cannot open ELF file '{}'", path.display()))
        })?;

        let mmap = unsafe { Mmap::map(&file) }.map_err(|e| {
            Error::Io(e).with_context(format!("cannot memory map ELF file '{}'", path.display()))
        })?;

        let elf = Elf::parse(&mmap).map_err(|source| Error::BinaryParse {
            format: BinaryFormat::Elf,
            path: Some(path.to_path_buf()),
            source,
        })?;

        let load_segments: Vec<ProgramHeader> = elf
            .program_headers
            .iter()
            .filter(|p| p.p_type == PT_LOAD)
            .cloned()
            .collect();

        Ok(CachedElf {
            mmap,
            load_segments,
        })
    }

    pub fn python_binary_path(&self) -> Option<&Path> {
        self.python_binary_path.as_deref()
    }

    /// Load and cache the ELF file at the given path.
    ///
    /// # Errors
    /// Returns an error if the ELF file cannot be opened or parsed.
    pub fn get_or_load_elf(&self, path: &Path) -> Result<()> {
        self.with_cached_elf(path, |_| Ok(()))
    }

    /// Find the Python runtime library or executable among the shared libs.
    ///
    /// Looks for `libpython<version>.so` first, then falls back to a
    /// `python<version>` executable name.
    pub fn find_python_library(&self) -> Option<&SharedLibrary> {
        let find_by = |pred: fn(&str) -> bool| {
            self.shared_libs.iter().find(move |lib| {
                lib.path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(pred)
            })
        };
        find_by(crate::startup::lib_name_matches_libpython)
            .or_else(|| find_by(crate::startup::is_python_executable_name))
    }

    /// Parse thread states from `NT_PRSTATUS` notes in the core file.
    ///
    /// # Errors
    /// Returns an error if the ELF notes cannot be parsed.
    pub fn parse_thread_states(&self) -> Result<Vec<CoreThreadState>> {
        let mut thread_states = Vec::new();

        let elf = Elf::parse(&self.mmap).map_err(|source| Error::BinaryParse {
            format: BinaryFormat::ElfCore,
            path: Some(self.source_path.clone()),
            source,
        })?;

        if let Some(notes) = elf.iter_note_headers(&self.mmap) {
            for note in notes {
                let note = note.map_err(|source| Error::CoreNoteParse { source })?;
                if note.n_type == NT_PRSTATUS && note.name == "CORE" {
                    thread_states.push(Self::parse_prstatus(note.desc, self.ctx.le)?);
                }
            }
        }

        Ok(thread_states)
    }

    #[cfg(target_arch = "x86_64")]
    fn parse_prstatus(data: &[u8], endian: Endian) -> Result<CoreThreadState> {
        let min_size = PRSTATUS_PR_REG_OFFSET + (X86_64_REG_RSP + 1) * 8;
        if data.len() < min_size {
            return Err(Error::InvalidData(format!(
                "NT_PRSTATUS too small: {} bytes",
                data.len()
            )));
        }

        let invalid = |source| Error::CoreThreadStateParse { source };
        let tid: i32 = data
            .pread_with(PRSTATUS_PR_PID_OFFSET, endian)
            .map_err(&invalid)?;
        if tid <= 0 {
            return Err(Error::InvalidCoreThreadId { tid });
        }
        let native_tid = u64::try_from(tid).map_err(|_| Error::InvalidCoreThreadId { tid })?;
        let native_tid =
            std::num::NonZeroU64::new(native_tid).ok_or(Error::InvalidCoreThreadId { tid })?;
        let rbp: u64 = data
            .pread_with(PRSTATUS_PR_REG_OFFSET + X86_64_REG_RBP * 8, endian)
            .map_err(&invalid)?;
        let rip: u64 = data
            .pread_with(PRSTATUS_PR_REG_OFFSET + X86_64_REG_RIP * 8, endian)
            .map_err(&invalid)?;
        let rsp: u64 = data
            .pread_with(PRSTATUS_PR_REG_OFFSET + X86_64_REG_RSP * 8, endian)
            .map_err(&invalid)?;

        Ok(CoreThreadState {
            tid: NativeThreadId::new(native_tid),
            regs: CapturedRegs::X86_64(X86_64Regs::new(rip, rsp, rbp)),
        })
    }

    #[cfg(target_arch = "aarch64")]
    fn parse_prstatus(data: &[u8], endian: Endian) -> Result<CoreThreadState> {
        let min_size = PRSTATUS_PR_REG_OFFSET + (AARCH64_REG_PC + 1) * 8;
        if data.len() < min_size {
            return Err(Error::InvalidData(format!(
                "NT_PRSTATUS too small: {} bytes",
                data.len()
            )));
        }

        let invalid = |source| Error::CoreThreadStateParse { source };
        let tid: i32 = data
            .pread_with(PRSTATUS_PR_PID_OFFSET, endian)
            .map_err(&invalid)?;
        if tid <= 0 {
            return Err(Error::InvalidCoreThreadId { tid });
        }
        let native_tid = u64::try_from(tid).map_err(|_| Error::InvalidCoreThreadId { tid })?;
        let native_tid =
            std::num::NonZeroU64::new(native_tid).ok_or(Error::InvalidCoreThreadId { tid })?;
        let fp: u64 = data
            .pread_with(PRSTATUS_PR_REG_OFFSET + AARCH64_REG_FP * 8, endian)
            .map_err(&invalid)?;
        let lr: u64 = data
            .pread_with(PRSTATUS_PR_REG_OFFSET + AARCH64_REG_LR * 8, endian)
            .map_err(&invalid)?;
        let sp: u64 = data
            .pread_with(PRSTATUS_PR_REG_OFFSET + AARCH64_REG_SP * 8, endian)
            .map_err(&invalid)?;
        let pc: u64 = data
            .pread_with(PRSTATUS_PR_REG_OFFSET + AARCH64_REG_PC * 8, endian)
            .map_err(&invalid)?;

        Ok(CoreThreadState {
            tid: NativeThreadId::new(native_tid),
            regs: CapturedRegs::Aarch64(Aarch64Regs::new(pc, sp, fp, lr)),
        })
    }
}

impl ProcessMemory for CoreFileProcess {
    fn read(&self, addr: RemoteAddress, buf: &mut [u8]) -> Result<()> {
        self.read_impl(addr.as_usize() as u64, buf)
    }

    fn write(&self, _addr: RemoteAddress, _data: &[u8]) -> Result<()> {
        Err(Error::CoreFileWriteUnsupported)
    }

    fn pid(&self) -> nix::unistd::Pid {
        // Core files do not have a live process ID.
        nix::unistd::Pid::from_raw(0)
    }
}

fn nt_file_target_page_size(nt_file_offset_unit: u64, auxv_page_size: Option<u64>) -> u64 {
    auxv_page_size
        .filter(|page_size| is_plausible_page_size(*page_size))
        .or_else(|| is_plausible_page_size(nt_file_offset_unit).then_some(nt_file_offset_unit))
        .unwrap_or(DEFAULT_CORE_PAGE_SIZE)
}

fn is_plausible_page_size(page_size: u64) -> bool {
    (DEFAULT_CORE_PAGE_SIZE..=MAX_CORE_PAGE_SIZE).contains(&page_size)
        && page_size.is_power_of_two()
}

fn nt_file_offset_unit(data: &[u8], endian: Endian) -> Result<u64> {
    if data.len() < NT_FILE_HEADER_SIZE {
        return Err(Error::InvalidData("NT_FILE too small".into()));
    }

    let unit = data
        .pread_with::<u64>(std::mem::size_of::<u64>(), endian)
        .map_err(|source| Error::CoreDataParse {
            context: "NT_FILE header".to_string(),
            source: Box::new(source),
        })?;
    if unit == 0 {
        return Err(Error::InvalidData(
            "NT_FILE file offset unit is zero".into(),
        ));
    }
    Ok(unit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use goblin::elf::program_header::PF_R;
    use memmap2::MmapMut;

    fn push_u64(data: &mut Vec<u8>, value: u64) {
        data.extend_from_slice(&value.to_ne_bytes());
    }

    #[test]
    fn duplicate_auxv_entries_preserve_last_value() {
        let mut data = Vec::new();
        push_u64(&mut data, AT_PAGESZ);
        push_u64(&mut data, 0x1000);
        push_u64(&mut data, AT_PAGESZ);
        push_u64(&mut data, 0x4000);
        push_u64(&mut data, libc::AT_NULL);
        push_u64(&mut data, 0);

        assert_eq!(
            CoreFileProcess::find_auxv_entry_in_descriptor(&data, AT_PAGESZ),
            Some(0x4000)
        );
    }

    fn single_nt_file_entry(offset_unit: u64, page_offset: u64, path: &str) -> Vec<u8> {
        let mut data = Vec::new();
        push_u64(&mut data, 1);
        push_u64(&mut data, offset_unit);
        push_u64(&mut data, 0x402000);
        push_u64(&mut data, 0x409000);
        push_u64(&mut data, page_offset);
        data.extend_from_slice(path.as_bytes());
        data.push(0);
        data
    }

    fn write_link_map(mmap: &mut MmapMut, offset: usize, link_map: LinkMap) {
        let bytes = bytemuck::bytes_of(&link_map);
        mmap[offset..offset + bytes.len()].copy_from_slice(bytes);
    }

    fn rendezvous_process_for_path(path: &Path) -> CoreFileProcess {
        const LINK_MAP_ADDR: u64 = 0x1000;
        const PATH_ADDR: u64 = 0x1100;

        let path_bytes = path.as_os_str().as_bytes();
        let mut mmap = MmapMut::map_anon(0x200).unwrap();
        write_link_map(
            &mut mmap,
            0,
            LinkMap {
                addr: 0x4000,
                name: PATH_ADDR as _,
                ld: 0,
                next: 0,
                prev: 0,
            },
        );
        mmap[0x100..0x100 + path_bytes.len()].copy_from_slice(path_bytes);
        let process_mmap = mmap.make_read_only().unwrap();
        let segment = ProgramHeader {
            p_type: PT_LOAD,
            p_flags: PF_R,
            p_offset: 0,
            p_vaddr: LINK_MAP_ADDR,
            p_paddr: 0,
            p_filesz: process_mmap.len() as u64,
            p_memsz: process_mmap.len() as u64,
            p_align: 0x1000,
        };
        CoreFileProcess {
            source_path: PathBuf::from("/tmp/test.core"),
            mmap: Arc::new(process_mmap),
            ctx: Ctx::new(goblin::container::CONTAINER, NATIVE_ENDIAN),
            program_headers: vec![segment.clone()],
            segments: vec![segment],
            shared_libs: Vec::new(),
            elf_cache: RefCell::new(HashMap::new()),
            python_binary_path: None,
            executable_path: None,
        }
    }

    #[test]
    fn nt_file_page_size_prefers_auxv_when_offset_unit_is_one() {
        assert_eq!(nt_file_target_page_size(1, Some(0x1000)), 0x1000);
    }

    #[test]
    fn nt_file_page_size_preserves_large_target_pages_from_auxv() {
        assert_eq!(nt_file_target_page_size(1, Some(0x10000)), 0x10000);
    }

    #[test]
    fn nt_file_page_size_uses_offset_unit_when_auxv_is_missing() {
        assert_eq!(nt_file_target_page_size(0x1000, None), 0x1000);
    }

    #[test]
    fn nt_file_page_size_falls_back_for_non_page_units() {
        assert_eq!(nt_file_target_page_size(1, None), DEFAULT_CORE_PAGE_SIZE);
        assert_eq!(nt_file_target_page_size(1, Some(1)), DEFAULT_CORE_PAGE_SIZE);
        assert_eq!(
            nt_file_target_page_size(0x200, None),
            DEFAULT_CORE_PAGE_SIZE
        );
        assert_eq!(
            nt_file_target_page_size(0x20000, None),
            DEFAULT_CORE_PAGE_SIZE
        );
    }

    #[test]
    fn nt_file_parse_keeps_offset_unit_separate_from_mapping_page_size() {
        let data = single_nt_file_entry(1, 0x2000, "/tmp/example_program");

        let libs =
            CoreFileProcess::parse_shared_libraries_from_nt_file(&data, 1, 0x10000, NATIVE_ENDIAN)
                .unwrap();

        assert_eq!(libs.len(), 1);
        assert_eq!(libs[0].file_off_start, 0x2000);
        assert_eq!(libs[0].page_size, 0x10000);
        assert_eq!(libs[0].avma_start, 0x402000);
        assert_eq!(libs[0].avma_end, 0x409000);
    }

    #[test]
    fn nt_file_parse_rejects_zero_offset_unit() {
        let data = single_nt_file_entry(0, 1, "/tmp/lib.so");

        let err = nt_file_offset_unit(&data, NATIVE_ENDIAN)
            .expect_err("zero offset unit must be rejected");

        assert!(matches!(err, Error::InvalidData(msg) if msg.contains("offset unit is zero")));
    }

    #[test]
    fn nt_file_parse_rejects_file_offset_overflow() {
        let data = single_nt_file_entry(2, u64::MAX, "/tmp/lib.so");

        let err =
            CoreFileProcess::parse_shared_libraries_from_nt_file(&data, 2, 0x1000, NATIVE_ENDIAN)
                .expect_err("file offset overflow must be rejected");

        assert!(matches!(err, Error::InvalidData(msg) if msg.contains("overflows")));
    }

    #[test]
    fn failed_rendezvous_walk_does_not_pollute_modules() {
        const FIRST_LINK_MAP: u64 = 0x1000;
        const SECOND_LINK_MAP: u64 = 0x1100;

        let mut mmap = MmapMut::map_anon(0x200).unwrap();
        write_link_map(
            &mut mmap,
            0,
            LinkMap {
                addr: 0x4000,
                name: 0,
                ld: 0,
                next: SECOND_LINK_MAP as _,
                prev: 0,
            },
        );
        write_link_map(
            &mut mmap,
            0x100,
            LinkMap {
                addr: 0x8000,
                name: 0,
                ld: 0,
                next: SECOND_LINK_MAP as _,
                prev: FIRST_LINK_MAP as _,
            },
        );
        let process_mmap = mmap.make_read_only().unwrap();
        let segment = ProgramHeader {
            p_type: PT_LOAD,
            p_flags: PF_R,
            p_offset: 0,
            p_vaddr: FIRST_LINK_MAP,
            p_paddr: 0,
            p_filesz: process_mmap.len() as u64,
            p_memsz: process_mmap.len() as u64,
            p_align: 0x1000,
        };
        let process = CoreFileProcess {
            source_path: PathBuf::from("/tmp/test.core"),
            mmap: Arc::new(process_mmap),
            ctx: Ctx::new(goblin::container::CONTAINER, NATIVE_ENDIAN),
            program_headers: vec![segment.clone()],
            segments: vec![segment],
            shared_libs: Vec::new(),
            elf_cache: RefCell::new(HashMap::new()),
            python_binary_path: None,
            executable_path: Some(PathBuf::from("/tmp/rendezvous-entry")),
        };

        let error = process
            .walk_link_map(FIRST_LINK_MAP)
            .expect_err("cyclic rendezvous must fail");
        assert!(matches!(error, Error::InvalidData(message) if message.contains("cycle")));

        assert!(process.shared_libs.is_empty());
    }

    #[test]
    fn rendezvous_walk_keeps_library_with_missing_backing_file() {
        const LINK_MAP_ADDR: u64 = 0x1000;
        let parent = tempfile::tempdir().unwrap();
        let missing_path = parent.path().join("missing-library.so");
        let process = rendezvous_process_for_path(&missing_path);

        let libraries = process.walk_link_map(LINK_MAP_ADDR).unwrap();

        assert_eq!(libraries.len(), 1);
        assert_eq!(libraries[0].path, missing_path);
        assert_eq!(libraries[0].avma_start, 0x4000);
        assert_eq!(libraries[0].avma_end, 0);
    }

    #[test]
    fn rendezvous_walk_keeps_library_with_unusable_backing_file() {
        const LINK_MAP_ADDR: u64 = 0x1000;
        let parent = tempfile::tempdir().unwrap();
        let unusable_path = parent.path().join("replaced-library.so");
        std::fs::write(&unusable_path, b"not an ELF image").unwrap();
        let process = rendezvous_process_for_path(&unusable_path);

        let libraries = process.walk_link_map(LINK_MAP_ADDR).unwrap();

        assert_eq!(libraries.len(), 1);
        assert_eq!(libraries[0].path, unusable_path);
        assert_eq!(libraries[0].avma_start, 0x4000);
        assert_eq!(libraries[0].avma_end, 0);
    }

    #[test]
    fn rendezvous_walk_preserves_non_utf8_library_path() {
        const LINK_MAP_ADDR: u64 = 0x1000;
        let parent = tempfile::tempdir().unwrap();
        let path = parent
            .path()
            .join(OsString::from_vec(b"lib-\xff.so".to_vec()));
        let process = rendezvous_process_for_path(&path);

        let libraries = process.walk_link_map(LINK_MAP_ADDR).unwrap();

        assert_eq!(libraries.len(), 1);
        assert_eq!(libraries[0].path, path);
        assert_eq!(libraries[0].avma_start, 0x4000);
        assert_eq!(libraries[0].avma_end, 0);
    }
}

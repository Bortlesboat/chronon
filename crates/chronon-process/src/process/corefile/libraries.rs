//! Shared-library discovery from rendezvous structures and `NT_FILE` notes.

use std::collections::HashSet;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use goblin::elf::dynamic::{Dyn, DT_DEBUG, DT_NULL};
use goblin::elf::note::NT_FILE;
use goblin::elf::program_header::{ProgramHeader, PT_DYNAMIC, PT_PHDR};
use libc::{AT_PAGESZ, AT_PHDR, AT_PHENT, AT_PHNUM, NT_AUXV};
use scroll::{Endian, Pread};

use crate::debug_log;
use crate::elf::{LinkMap, RDebug};
use crate::{Error, Result};

use super::{CoreFileProcess, SharedLibrary};

/// `NT_FILE` header size: count (u64) + file-offset unit (u64) = 16 bytes.
const NT_FILE_HEADER_SIZE: usize = 16;

/// `NT_FILE` entry size: start (u64) + end (u64) + `page_offset` (u64) = 24 bytes
const NT_FILE_ENTRY_SIZE: usize = 24;

pub(super) const DEFAULT_CORE_PAGE_SIZE: u64 = 0x1000;
const MAX_CORE_PAGE_SIZE: u64 = 0x10000;

struct ProgramHeaderInfo {
    phdr: u64,
    phnum: u64,
    phent: u64,
}

impl CoreFileProcess {
    /// Combine NT_FILE mappings with dynamic-linker metadata when available.
    pub(super) fn find_shared_libraries(&mut self) -> Result<()> {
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

        // Use the target's AT_PHENT stride. It can exceed the fields parsed here.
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

        // AT_PHDR is an AVMA. PT_PHDR supplies its SVMA when the image is relocated.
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

    pub(super) fn find_shared_libraries_from_nt_file(&mut self) -> Result<()> {
        let desc_data = self
            .find_note_descriptor(NT_FILE)?
            .ok_or_else(|| Error::InvalidData("NT_FILE note not found".into()))?;
        self.parse_nt_file_content(&desc_data)
    }

    pub(super) fn extract_executable_path_from_nt_file(&mut self) -> Result<()> {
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

        // Linux writes the main executable as the first NT_FILE path.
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

    /// Group NT_FILE mappings by path and infer one load bias per image.
    pub(super) fn parse_shared_libraries_from_nt_file(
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

        let mut shared_libs = Vec::with_capacity(count);
        let mut offset = NT_FILE_HEADER_SIZE;
        let mut str_offset = entries_end;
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

                shared_libs.push(SharedLibrary::Mapping {
                    path: PathBuf::from(OsString::from_vec(path.to_vec())),
                    avma_range: start..end,
                    file_offset: file_off_start,
                    page_size: target_page_size,
                });
            }

            // A missing final NUL keeps the last available path and ends parsing.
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

    pub(super) fn find_auxv_entry_in_descriptor(desc_data: &[u8], target_type: u64) -> Option<u64> {
        // The last duplicate determines the value, as it does for repeated
        // entries in the rest of the core reader.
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

    /// Follow the captured `link_map` list with cycle and size bounds.
    pub(super) fn walk_link_map(&self, mut link_map_ptr: u64) -> Result<Vec<SharedLibrary>> {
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

            let name = if link_map.l_name != 0 {
                self.read_string_from_core(link_map.l_name)?
            } else {
                OsString::new()
            };

            // The main executable normally has an empty first link_map name.
            let path = if name.is_empty() && is_first {
                self.executable_path.clone()
            } else if !name.is_empty() {
                Some(PathBuf::from(&name))
            } else {
                None
            };

            if let Some(p) = path {
                let avma_end = match self.compute_library_extent(&p, link_map.l_addr) {
                    Ok(avma_end) => Some(avma_end),
                    Err(error) => {
                        debug_log!(
                            "Core library extent unavailable",
                            "Could not determine extent for '{}': {}",
                            p.display(),
                            error
                        );
                        None
                    }
                };
                shared_libs.push(SharedLibrary::Rendezvous {
                    path: p,
                    load_bias: link_map.l_addr,
                    avma_end,
                });
            }

            is_first = false;
            link_map_ptr = link_map.l_next;
        }

        Ok(shared_libs)
    }

    /// Compute a library's end address from its PT_LOAD segments on disk.
    /// The result is exclusive.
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
                // Keep a readable prefix if the next core segment is absent.
                Err(_) if !result.is_empty() => break,
                Err(e) => return Err(e),
            }
        }

        Ok(OsString::from_vec(result))
    }
}

pub(super) fn nt_file_target_page_size(
    nt_file_offset_unit: u64,
    auxv_page_size: Option<u64>,
) -> u64 {
    // Prefer AT_PAGESZ, then a plausible offset unit, then the Linux default.
    auxv_page_size
        .filter(|page_size| is_plausible_page_size(*page_size))
        .or_else(|| is_plausible_page_size(nt_file_offset_unit).then_some(nt_file_offset_unit))
        .unwrap_or(DEFAULT_CORE_PAGE_SIZE)
}

fn is_plausible_page_size(page_size: u64) -> bool {
    (DEFAULT_CORE_PAGE_SIZE..=MAX_CORE_PAGE_SIZE).contains(&page_size)
        && page_size.is_power_of_two()
}

pub(super) fn nt_file_offset_unit(data: &[u8], endian: Endian) -> Result<u64> {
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

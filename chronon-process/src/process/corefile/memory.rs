//! Core-segment and mapped-library memory reads.

use std::fs::File;
use std::path::Path;

use goblin::elf::program_header::{ProgramHeader, PT_LOAD};
use goblin::elf::Elf;
use memmap2::Mmap;

use crate::types::address::RemoteAddress;
use crate::{Error, ObjectFormat, Result};

use super::super::ProcessMemory;
use super::{CoreFileProcess, SharedLibrary};

pub(super) struct CachedElf {
    pub(super) mmap: Mmap,
    pub(super) load_segments: Vec<ProgramHeader>,
}

impl CoreFileProcess {
    fn find_segment(&self, addr: u64) -> Option<&ProgramHeader> {
        // Core PT_LOAD entries are sorted by virtual address at open time.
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

    pub(super) fn read_struct_from_core<T: bytemuck::Pod + bytemuck::Zeroable>(
        &self,
        addr: u64,
    ) -> Result<T> {
        let mut value = T::zeroed();
        self.read_from_core(addr, bytemuck::bytes_of_mut(&mut value))?;
        Ok(value)
    }

    /// Read captured memory, including ranges spanning adjacent core segments.
    ///
    /// This never substitutes mapped-file bytes for omitted process state.
    ///
    /// # Errors
    /// Returns an error if any requested byte is absent from the core image.
    pub fn read_from_core(&self, mut addr: u64, mut buf: &mut [u8]) -> Result<()> {
        while !buf.is_empty() {
            let unavailable = || Error::MemoryRead {
                address: addr as usize,
                size: buf.len(),
                source: std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "Requested memory was not captured in the core",
                ),
            };
            let segment = self.find_segment(addr).ok_or_else(unavailable)?;
            let available = segment
                .p_filesz
                .min(segment.p_memsz)
                .checked_sub(addr - segment.p_vaddr)
                .filter(|size| *size > 0)
                .ok_or_else(unavailable)?;
            let count = available.min(buf.len() as u64) as usize;
            let src = self
                .segment_bytes(segment, addr, count)
                .ok_or_else(unavailable)?;
            let next_addr = addr.checked_add(count as u64).ok_or_else(unavailable)?;
            let (chunk, rest) = buf.split_at_mut(count);
            chunk.copy_from_slice(src);
            buf = rest;
            addr = next_addr;
        }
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

        // The dumped PT_LOAD bytes are authoritative. Use disk only when the
        // complete range is absent from the core file.
        self.read_from_elf_fallback(addr, buf)
    }

    // 64-bit only target: ELF u64 addresses fit in usize
    fn read_from_elf_fallback(&self, addr: u64, buf: &mut [u8]) -> Result<()> {
        let lib = self
            .shared_libs
            .iter()
            .find(|library| library.contains_address(addr))
            .ok_or_else(|| Error::MemoryRead {
                address: addr as usize,
                size: buf.len(),
                source: std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "Address not in any mapped library",
                ),
            })?;

        match lib {
            SharedLibrary::Mapping {
                path,
                avma_range,
                file_offset,
                ..
            } => {
                let file_off = addr
                    .checked_sub(avma_range.start)
                    .and_then(|offset| offset.checked_add(*file_offset))
                    .ok_or_else(|| Error::InvalidData("Library file offset overflow".into()))?;
                self.read_from_elf_file_at_offset(path, file_off, buf)
            }
            SharedLibrary::Rendezvous {
                path, load_bias, ..
            } => self.read_from_elf_file(path, *load_bias, addr, buf),
        }
    }

    pub(super) fn with_cached_elf<T>(
        &self,
        path: &Path,
        f: impl FnOnce(&CachedElf) -> Result<T>,
    ) -> Result<T> {
        let mut cache = self.elf_cache.borrow_mut();

        if let Some(elf) = cache.get(path) {
            return f(elf);
        }

        let elf = Self::load_elf_file(path)?;
        f(cache.entry(path.to_path_buf()).or_insert(elf))
    }

    // 64-bit only target: ELF u64 addresses and offsets fit in usize
    /// Fill a memory gap from the backing ELF segment when the core omitted it.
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
    /// Reads an `NT_FILE` mapping from its recorded file offset.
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

        // SAFETY: cached ELF data borrows this read-only map. The backing file
        // must not be modified in place while the cache entry exists.
        let mmap = unsafe { Mmap::map(&file) }.map_err(|e| {
            Error::Io(e).with_context(format!("cannot memory map ELF file '{}'", path.display()))
        })?;

        let elf = Elf::parse(&mmap).map_err(|source| Error::BinaryParse {
            format: ObjectFormat::Elf,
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
        // PID zero is the sentinel for a non-live process handle.
        nix::unistd::Pid::from_raw(0)
    }
}

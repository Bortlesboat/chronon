//! Shared ELF section extraction for DWARF unwinding.
//!
//! This module provides common functionality for loading ELF sections
//! needed by framehop for stack unwinding. Used by both `ModuleManager`
//! (live processes) and `CoreModuleLoader` (core files).

use super::types::{ElfSectionData, ElfSectionInfo, ModuleInfo};
use crate::error::{Error, Result};
use crate::{FramehopSectionData, ModuleImageBase};
use chronon_process::elf::{
    collect_load_segments, file_ranges_correlate, find_load_contribution_for_file_range,
    find_load_contribution_for_file_range_pagesz, LoadSegment,
};
use goblin::container::{Container, Ctx, Endian};
use goblin::elf::program_header::{ProgramHeader, PT_LOAD};
use goblin::elf::section_header::SectionHeader;
use goblin::elf::Elf;
use goblin::strtab::Strtab;
use memmap2::Mmap;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

fn elf_recovery(pid: i32, stage: &'static str, detail: impl Into<String>) -> Error {
    Error::ElfRecovery {
        pid,
        stage,
        detail: detail.into(),
        source: None,
    }
}

fn elf_recovery_with_source(
    pid: i32,
    stage: &'static str,
    detail: impl Into<String>,
    source: impl std::error::Error + Send + Sync + 'static,
) -> Error {
    Error::ElfRecovery {
        pid,
        stage,
        detail: detail.into(),
        source: Some(Box::new(source)),
    }
}

#[derive(Clone, Copy)]
struct SvmaFileRange {
    svma: u64,
    file_offset: u64,
    size: u64,
}

#[derive(Clone, Copy)]
enum ReferenceContribution<'a> {
    Segment(&'a LoadSegment),
    Text(SvmaFileRange),
}

impl ReferenceContribution<'_> {
    fn file_range(self) -> SvmaFileRange {
        match self {
            Self::Segment(seg) => contribution_from_segment(seg),
            Self::Text(range) => range,
        }
    }

    fn is_executable(self) -> bool {
        match self {
            Self::Segment(seg) => (seg.p_flags & 0x1) != 0,
            Self::Text(_) => true,
        }
    }
}

#[derive(Clone, Copy)]
/// The image base and permissions inferred for one process mapping.
pub(super) struct ResolvedElfMapping {
    pub(super) image_base: ModuleImageBase,
    pub(super) is_executable: bool,
}

/// Correlates mapping file ranges with an ELF image's PT_LOAD segments.
///
/// A match produces one image-wide AVMA/SVMA base. Ambiguous page overlap is
/// rejected. The `.text` section is used only when no PT_LOAD data exists.
pub(super) struct ElfImageLayout<'a> {
    info: &'a ElfSectionInfo,
}

impl<'a> ElfImageLayout<'a> {
    pub(super) fn new(info: &'a ElfSectionInfo) -> Self {
        Self { info }
    }

    #[must_use]
    pub(super) fn base_svma(&self) -> u64 {
        self.info.base_svma
    }

    #[must_use]
    pub(super) fn resolve_mapping(
        &self,
        mapping_start_file_offset: u64,
        mapping_start_avma: u64,
        mapping_span: u64,
    ) -> Option<ResolvedElfMapping> {
        self.resolve_mapping_impl(
            mapping_start_file_offset,
            mapping_start_avma,
            mapping_span,
            None,
        )
    }

    #[must_use]
    pub(super) fn resolve_mapping_with_page_size(
        &self,
        mapping_start_file_offset: u64,
        mapping_start_avma: u64,
        mapping_span: u64,
        page_size: u64,
    ) -> Option<ResolvedElfMapping> {
        self.resolve_mapping_impl(
            mapping_start_file_offset,
            mapping_start_avma,
            mapping_span,
            Some(page_size),
        )
    }

    fn resolve_mapping_impl(
        &self,
        mapping_start_file_offset: u64,
        mapping_start_avma: u64,
        mapping_span: u64,
        page_size: Option<u64>,
    ) -> Option<ResolvedElfMapping> {
        let reference =
            self.reference_contribution(mapping_start_file_offset, mapping_span, page_size)?;
        let image_base = resolve_image_base_from_reference(
            self.base_svma(),
            reference.file_range(),
            mapping_start_file_offset,
            mapping_start_avma,
        );

        Some(ResolvedElfMapping {
            image_base,
            is_executable: reference.is_executable(),
        })
    }

    fn reference_contribution(
        &self,
        mapping_start_file_offset: u64,
        mapping_span: u64,
        page_size: Option<u64>,
    ) -> Option<ReferenceContribution<'a>> {
        let segment = match page_size {
            Some(page_size) => find_load_contribution_for_file_range_pagesz(
                &self.info.load_segments,
                mapping_start_file_offset,
                mapping_span,
                page_size,
            ),
            None => find_load_contribution_for_file_range(
                &self.info.load_segments,
                mapping_start_file_offset,
                mapping_span,
            ),
        };

        segment.map(ReferenceContribution::Segment).or_else(|| {
            self.info
                .load_segments
                .is_empty()
                .then(|| self.text_reference(mapping_start_file_offset, mapping_span))
                .flatten()
        })
    }

    fn text_reference(
        &self,
        mapping_start_file_offset: u64,
        mapping_span: u64,
    ) -> Option<ReferenceContribution<'a>> {
        let (text_svma, text_file_range) = (
            self.info.text_svma.as_ref()?,
            self.info.text_file_range.as_ref()?,
        );
        let text = SvmaFileRange {
            svma: text_svma.start,
            file_offset: text_file_range.start,
            size: text_file_range.end.saturating_sub(text_file_range.start),
        };
        file_ranges_correlate(
            text.file_offset,
            text.size,
            mapping_start_file_offset,
            mapping_span,
        )
        .then_some(ReferenceContribution::Text(text))
    }
}

/// Map one ELF image and retain the unwind sections used by framehop.
pub(super) fn load_elf_sections_from_path(path: &Path) -> Result<ElfSectionInfo> {
    load_elf_sections_from_file(path, &std::fs::File::open(path)?)
}

pub(super) fn load_elf_sections_from_file(
    path: &Path,
    file: &std::fs::File,
) -> Result<ElfSectionInfo> {
    // SAFETY: section values retain the read-only map. Callers require the
    // object file to remain unchanged while its unwind data is in use.
    let mmap = Arc::new(unsafe { Mmap::map(file) }?);
    let bytes = &mmap[..];

    // Use lazy parsing rather than Elf::parse to avoid reading symbol tables
    // and relocation sections; on a cold page cache those can be several MB per
    // library and block the sample loop for seconds in CI containers.
    let parse_err = |source: goblin::error::Error| Error::ElfParse {
        path: path.to_path_buf(),
        source,
    };
    let header = Elf::parse_header(bytes).map_err(parse_err)?;
    let mut elf = Elf::lazy_parse(header).map_err(parse_err)?;

    let container = if elf.is_64 {
        Container::Big
    } else {
        Container::Little
    };
    let endian = if elf.little_endian {
        Endian::Little
    } else {
        Endian::Big
    };
    let ctx = Ctx::new(container, endian);

    elf.program_headers =
        ProgramHeader::parse(bytes, header.e_phoff as usize, header.e_phnum as usize, ctx)
            .map_err(parse_err)?;
    elf.section_headers =
        SectionHeader::parse(bytes, header.e_shoff as usize, header.e_shnum as usize, ctx)
            .map_err(parse_err)?;

    // Resolve the section-name string table, handling the SHN_XINDEX overflow case.
    let mut strtab_idx = header.e_shstrndx as usize;
    if strtab_idx == goblin::elf::section_header::SHN_XINDEX as usize {
        strtab_idx = elf
            .section_headers
            .first()
            .map_or(0, |sh| sh.sh_link as usize);
    }
    if let Some(shdr) = elf.section_headers.get(strtab_idx) {
        if let Ok(strtab) =
            Strtab::parse(bytes, shdr.sh_offset as usize, shdr.sh_size as usize, 0x0)
        {
            elf.shdr_strtab = strtab;
        }
    }

    let eh_frame = find_section_range_in_file(".eh_frame", &elf).and_then(|(addr, range)| {
        ElfSectionData::mmap(Arc::clone(&mmap), range).map(|data| (addr, data))
    });
    let eh_frame_hdr =
        find_section_range_in_file(".eh_frame_hdr", &elf).and_then(|(addr, range)| {
            ElfSectionData::mmap(Arc::clone(&mmap), range).map(|data| (addr, data))
        });

    Ok(ElfSectionInfo {
        base_svma: calculate_base_svma(&elf),
        text_svma: find_section_range(".text", &elf),
        text_file_range: find_section_file_range(".text", &elf),
        eh_frame_svma: eh_frame.as_ref().map(|(addr, _)| *addr),
        eh_frame: eh_frame.map(|(_, data)| data),
        eh_frame_hdr_svma: eh_frame_hdr.as_ref().map(|(addr, _)| *addr),
        eh_frame_hdr: eh_frame_hdr.map(|(_, data)| data),
        got_svma: find_section_range(".got", &elf),
        load_segments: collect_load_segments(&elf).into_boxed_slice(),
    })
}

/// A target object's ELF header and program headers, read back from its still-
/// mapped image. Section headers and `.symtab` aren't mapped, so only data
/// reachable via `PT_LOAD`/`PT_DYNAMIC`/`PT_NOTE`/`PT_GNU_EH_FRAME` is available.
struct MappedImage {
    process: chronon_process::LinuxProcess,
    elf: Elf<'static>,
    ctx: Ctx,
    /// AVMA = SVMA + `load_bias` for any address in this object.
    load_bias: u64,
    base_svma: u64,
}

impl MappedImage {
    fn map(process: &chronon_process::LinuxProcess, header_avma: u64) -> Result<Self> {
        use chronon_process::{ProcessMemory, RemoteAddress};
        let pid = process.pid().as_raw();
        let oops = |detail: String| elf_recovery(pid, "ELF", detail);
        let read = |avma: u64, len: u64| -> Result<Vec<u8>> {
            let len = usize::try_from(len).map_err(|_| oops("length overflow".into()))?;
            let address = usize::try_from(avma).map_err(|_| oops("address overflow".into()))?;
            address
                .checked_add(len)
                .ok_or_else(|| oops("read range overflow".into()))?;
            process
                .read_memory(RemoteAddress::new(address), len)
                .map_err(|source| {
                    elf_recovery_with_source(
                        pid,
                        "ELF",
                        format!("failed to read {len} bytes at 0x{avma:x}"),
                        source,
                    )
                })
        };

        // The program-header table can be far from the ELF header, in a later
        // PT_LOAD. Its mapped address is assumed to be header_avma + e_phoff.
        // Bytes between the header and table need not be readable.
        let header = Elf::parse_header(&read(header_avma, 64)?).map_err(|source| {
            elf_recovery_with_source(pid, "ELF", "failed to parse ELF header", source)
        })?;
        if header.e_phnum == 0 {
            return Err(oops("no program headers".into()));
        }
        let mut elf = Elf::lazy_parse(header).map_err(|source| {
            elf_recovery_with_source(pid, "ELF", "failed to parse ELF metadata", source)
        })?;
        let ctx = Ctx::new(
            if elf.is_64 {
                Container::Big
            } else {
                Container::Little
            },
            if elf.little_endian {
                Endian::Little
            } else {
                Endian::Big
            },
        );
        if usize::from(header.e_phentsize) != ProgramHeader::size(ctx) {
            return Err(oops("invalid program-header entry size".into()));
        }
        let phdr_avma = header_avma
            .checked_add(header.e_phoff)
            .ok_or_else(|| oops("program-header address overflow".into()))?;
        let phdr_size = u64::from(header.e_phnum) * u64::from(header.e_phentsize);
        let phdrs = read(phdr_avma, phdr_size)?;
        elf.program_headers = ProgramHeader::parse(&phdrs, 0, header.e_phnum as usize, ctx)
            .map_err(|source| {
                elf_recovery_with_source(pid, "ELF", "failed to parse program headers", source)
            })?;

        let base_svma = calculate_base_svma(&elf);
        let load_bias = header_avma.wrapping_sub(base_svma);
        Ok(Self {
            process: process.clone(),
            elf,
            ctx,
            load_bias,
            base_svma,
        })
    }

    fn read(&self, avma: u64, len: u64) -> Result<Vec<u8>> {
        use chronon_process::{ProcessMemory, RemoteAddress};
        let len = usize::try_from(len).map_err(|_| Error::IntegerOverflow("ELF read length"))?;
        self.process
            .read_memory(RemoteAddress::new(avma as usize), len)
            .map_err(|source| {
                elf_recovery_with_source(
                    self.process.pid().as_raw(),
                    "ELF",
                    format!("failed to read {len} bytes at 0x{avma:x}"),
                    source,
                )
            })
    }

    fn read_svma(&self, svma: u64, len: u64) -> Result<Vec<u8>> {
        self.read(svma.wrapping_add(self.load_bias), len)
    }
}

/// Reconstruct unwind sections from a still-mapped image whose on-disk file is
/// gone. `.text`/`.got` are unrecoverable (section headers aren't mapped) so
/// mapping resolution falls back to the recovered `PT_LOAD` segments.
pub(super) fn load_elf_sections_from_memory(
    process: &chronon_process::LinuxProcess,
    header_avma: u64,
) -> Result<ElfSectionInfo> {
    use chronon_process::ProcessMemory;
    use goblin::elf::program_header::PT_GNU_EH_FRAME;

    const MAX_SECTION: u64 = 64 * 1024 * 1024;

    let pid = process.pid().as_raw();
    let oops = |detail: String| elf_recovery(pid, "ELF", detail);
    let img = MappedImage::map(process, header_avma)?;
    let elf = &img.elf;

    let load_segments = collect_load_segments(elf);
    if load_segments.is_empty() {
        return Err(oops("no PT_LOAD segments".into()));
    }
    let base_svma = img.base_svma;

    let mut eh_frame_svma = None;
    let mut eh_frame = None;
    let mut eh_frame_hdr_svma = None;
    let mut eh_frame_hdr = None;
    if let Some(ph) = elf
        .program_headers
        .iter()
        .find(|ph| ph.p_type == PT_GNU_EH_FRAME)
    {
        let (hdr_svma, hdr_size) = (ph.p_vaddr, ph.p_filesz);
        if (5..=MAX_SECTION).contains(&hdr_size) {
            let hdr = img.read_svma(hdr_svma, hdr_size)?;
            if let Some(frame_svma) = decode_eh_frame_ptr(&hdr, hdr_svma, elf.little_endian) {
                // .eh_frame runs to the end of its enclosing PT_LOAD. Over-reading
                // is safe: framehop binary-searches via .eh_frame_hdr.
                let end = load_segments
                    .iter()
                    .find(|s| frame_svma >= s.p_vaddr && frame_svma < s.p_vaddr + s.p_filesz)
                    .map(|s| s.p_vaddr + s.p_filesz);
                if let Some(end) = end {
                    let len = end.saturating_sub(frame_svma).min(MAX_SECTION);
                    if len > 0 {
                        let bytes = img.read_svma(frame_svma, len)?;
                        eh_frame_svma = Some(frame_svma);
                        eh_frame = Some(ElfSectionData::owned(bytes));
                    }
                }
            }
            eh_frame_hdr_svma = Some(hdr_svma);
            eh_frame_hdr = Some(ElfSectionData::owned(hdr));
        }
    }

    if eh_frame.is_none() && eh_frame_hdr.is_none() {
        return Err(oops("no .eh_frame recoverable from memory".into()));
    }

    Ok(ElfSectionInfo {
        base_svma,
        text_svma: None,
        text_file_range: None,
        eh_frame_svma,
        eh_frame,
        eh_frame_hdr_svma,
        eh_frame_hdr,
        got_svma: None,
        load_segments: load_segments.into_boxed_slice(),
    })
}

pub(crate) struct MemFuncSym {
    pub(crate) address: Range<u64>,
    pub(crate) name: Range<u32>,
}

pub(crate) struct MemFuncSyms {
    pub(crate) funcs: Vec<MemFuncSym>,
    pub(crate) names: Box<[u8]>,
}

/// Recover exported function symbols from a deleted object's mapped `.dynsym`,
/// sizing the table from `DT_GNU_HASH` (or `DT_HASH`). The static `.symtab` is
/// gone with the file; this is the best we can do for naming native frames.
///
/// Hash metadata supplies the symbol count. Reads are capped at 16 MiB of
/// strings and two million symbols to bound corrupt target data.
pub(crate) fn load_dynamic_symbols_from_memory(
    process: &chronon_process::LinuxProcess,
    header_avma: u64,
) -> Result<MemFuncSyms> {
    use chronon_process::ProcessMemory;
    use goblin::elf::dynamic::{
        Dyn, DT_GNU_HASH, DT_HASH, DT_NULL, DT_STRSZ, DT_STRTAB, DT_SYMTAB,
    };
    use goblin::elf::program_header::PT_DYNAMIC;
    use goblin::elf::sym::{Sym, Symtab};
    use scroll::ctx::SizeWith;
    use scroll::Pread;

    const MAX_DYNSTR: u64 = 16 * 1024 * 1024;
    const MAX_SYMS: usize = 2_000_000;

    let pid = process.pid().as_raw();
    let oops = |detail: String| elf_recovery(pid, "dynamic symbol", detail);
    let img = MappedImage::map(process, header_avma)?;
    let ctx = img.ctx;

    // A d_ptr is either a link-time SVMA (small, file-relative) or an AVMA the
    // loader already rebased. Anything at/above the load base is an AVMA.
    let to_avma = |p: u64| {
        if p >= header_avma {
            p
        } else {
            p.wrapping_add(img.load_bias)
        }
    };

    let dyn_ph = img
        .elf
        .program_headers
        .iter()
        .find(|ph| ph.p_type == PT_DYNAMIC)
        .ok_or_else(|| oops("no PT_DYNAMIC segment".into()))?;
    let dyn_bytes = img.read_svma(dyn_ph.p_vaddr, dyn_ph.p_memsz)?;

    let mut symtab_avma = None;
    let mut strtab_avma = None;
    let mut strsz = None;
    let mut gnu_hash_avma = None;
    let mut hash_avma = None;
    let dyn_size = Dyn::size_with(&ctx);
    let mut off = 0usize;
    while off + dyn_size <= dyn_bytes.len() {
        let entry: Dyn =
            dyn_bytes
                .gread_with(&mut off, ctx)
                .map_err(|source: goblin::error::Error| {
                    elf_recovery_with_source(
                        pid,
                        "dynamic symbol",
                        "failed to parse dynamic entry",
                        source,
                    )
                })?;
        match entry.d_tag {
            DT_NULL => break,
            DT_SYMTAB => symtab_avma = Some(to_avma(entry.d_val)),
            DT_STRTAB => strtab_avma = Some(to_avma(entry.d_val)),
            DT_STRSZ => strsz = Some(entry.d_val),
            DT_GNU_HASH => gnu_hash_avma = Some(to_avma(entry.d_val)),
            DT_HASH => hash_avma = Some(to_avma(entry.d_val)),
            _ => {}
        }
    }
    let symtab_avma = symtab_avma.ok_or_else(|| oops("no DT_SYMTAB".into()))?;
    let strtab_avma = strtab_avma.ok_or_else(|| oops("no DT_STRTAB".into()))?;

    // Number of entries in `.dynsym`. DT_HASH stores it directly (nchain);
    // DT_GNU_HASH requires walking the bucket/chain arrays for the highest index.
    let sym_count = if let Some(hash) = hash_avma {
        // DT_HASH layout: [nbucket: u32, nchain: u32, ...]; nchain == count.
        img.read(hash + 4, 4)?
            .pread_with::<u32>(0, scroll::LE)
            .map_err(|source| {
                elf_recovery_with_source(
                    pid,
                    "dynamic symbol",
                    "failed to parse DT_HASH symbol count",
                    source,
                )
            })? as usize
    } else if let Some(gh) = gnu_hash_avma {
        gnu_hash_symbol_count(&img, gh, pid)?
    } else {
        return Err(oops("no DT_HASH or DT_GNU_HASH".into()));
    };
    if sym_count == 0 || sym_count > MAX_SYMS {
        return Err(oops(format!("implausible dynsym count {sym_count}")));
    }

    let syment = Sym::size_with(&ctx) as u64;
    let symtab_bytes = img.read(symtab_avma, syment * sym_count as u64)?;
    let syms = Symtab::parse(&symtab_bytes, 0, sym_count, ctx).map_err(|source| {
        elf_recovery_with_source(
            pid,
            "dynamic symbol",
            "failed to parse symbol table",
            source,
        )
    })?;

    let strsz = strsz.unwrap_or(MAX_DYNSTR).min(MAX_DYNSTR);
    let strtab_bytes = img.read(strtab_avma, strsz)?;

    let recovered_count = syms
        .iter()
        .filter(|sym| dynamic_function_name(sym, &strtab_bytes).is_some())
        .count();
    let mut out = Vec::with_capacity(recovered_count);
    for sym in syms.iter() {
        let Some(name) = dynamic_function_name(&sym, &strtab_bytes) else {
            continue;
        };
        out.push(MemFuncSym {
            address: sym.st_value..sym.st_value.saturating_add(sym.st_size),
            name,
        });
    }
    Ok(MemFuncSyms {
        funcs: out,
        names: strtab_bytes.into_boxed_slice(),
    })
}

fn dynamic_function_name(sym: &goblin::elf::sym::Sym, strings: &[u8]) -> Option<Range<u32>> {
    // Undefined imports cannot be sampled frame bodies.
    if !sym.is_function() || sym.st_value == 0 || sym.st_shndx == 0 {
        return None;
    }
    let tail = strings.get(sym.st_name..)?;
    let end = tail.iter().position(|byte| *byte == 0)?;
    if end == 0 || std::str::from_utf8(&tail[..end]).is_err() {
        return None;
    }
    let start = u32::try_from(sym.st_name).ok()?;
    Some(start..start.checked_add(u32::try_from(end).ok()?)?)
}

/// A GNU build ID recovered from memory, with the object's byte order so callers
/// can derive a `DebugId` the same way wholesym would for the on-disk file.
pub(crate) struct RecoveredBuildId {
    pub(crate) bytes: Vec<u8>,
    pub(crate) little_endian: bool,
}

/// Recover an object's GNU build ID from a still-mapped `PT_NOTE` segment. With
/// it in hand wholesym fetches the matching debug file (local `.build-id` tree
/// or debuginfod) exactly as for a present file.
///
/// A malformed note ends the scan of that segment and can produce a missing-ID
/// error even when later bytes contain another note.
pub(crate) fn load_build_id_from_memory(
    process: &chronon_process::LinuxProcess,
    header_avma: u64,
) -> Result<RecoveredBuildId> {
    use chronon_process::ProcessMemory;
    use goblin::elf::note::Note;
    use goblin::elf::program_header::PT_NOTE;
    use scroll::Pread;

    const NT_GNU_BUILD_ID: u32 = 3;

    let pid = process.pid().as_raw();
    let oops = |detail: String| elf_recovery(pid, "build ID", detail);
    let img = MappedImage::map(process, header_avma)?;
    let little_endian = img.elf.little_endian;
    let ctx = img.ctx;

    for ph in img
        .elf
        .program_headers
        .iter()
        .filter(|ph| ph.p_type == PT_NOTE)
    {
        let notes = img.read_svma(ph.p_vaddr, ph.p_filesz)?;
        let mut off = 0usize;
        while off < notes.len() {
            let Ok(note): goblin::error::Result<Note> = notes.gread_with(&mut off, (4, ctx)) else {
                break;
            };
            if note.n_type == NT_GNU_BUILD_ID && note.name == "GNU" && !note.desc.is_empty() {
                return Ok(RecoveredBuildId {
                    bytes: note.desc.to_vec(),
                    little_endian,
                });
            }
        }
    }
    Err(oops("no NT_GNU_BUILD_ID note".into()))
}

/// Size a `.dynsym` from `.gnu.hash`: highest bucket index, then walk that
/// chain until the low bit of a chain word marks the terminator.
fn gnu_hash_symbol_count(img: &MappedImage, gnu_hash_avma: u64, pid: i32) -> Result<usize> {
    use scroll::Pread;

    let oops = |detail: String| elf_recovery(pid, "dynamic symbol", detail);
    let u32_at = |b: &[u8], i: usize| -> Result<u32> {
        b.pread_with::<u32>(i, scroll::LE).map_err(|source| {
            elf_recovery_with_source(pid, "dynamic symbol", "failed to parse GNU hash", source)
        })
    };

    // Header: nbuckets, symoffset, bloom_size, bloom_shift (4 x u32).
    let head = img.read(gnu_hash_avma, 16)?;
    let nbuckets = u64::from(u32_at(&head, 0)?);
    let symoffset = u32_at(&head, 4)?;
    let bloom_size = u64::from(u32_at(&head, 8)?);
    if nbuckets == 0 {
        return Ok(symoffset as usize);
    }

    let word = if img.elf.is_64 { 8 } else { 4 };
    let buckets_avma = gnu_hash_avma + 16 + bloom_size * word;
    let buckets = img.read(buckets_avma, nbuckets * 4)?;
    let mut last = symoffset;
    for i in 0..nbuckets as usize {
        last = last.max(u32_at(&buckets, i * 4)?);
    }
    if last < symoffset {
        return Ok(symoffset as usize);
    }

    // Walk the chain for the highest-indexed bucket until the terminator bit.
    // Reads are clamped to the enclosing PT_LOAD: over-reading into the
    // PROT_NONE hole after a short segment (64KiB-aligned objects) fails.
    let chains_avma = buckets_avma + nbuckets * 4;
    let chains_svma = chains_avma.wrapping_sub(img.load_bias);
    let chain_bytes_available = img
        .elf
        .program_headers
        .iter()
        .filter(|ph| ph.p_type == goblin::elf::program_header::PT_LOAD)
        .find(|ph| (ph.p_vaddr..ph.p_vaddr + ph.p_filesz).contains(&chains_svma))
        .map(|ph| ph.p_vaddr + ph.p_filesz - chains_svma);
    let mut idx = last;
    let mut word_pos = u64::from(last - symoffset);
    loop {
        let len = match chain_bytes_available {
            Some(available) => available.saturating_sub(word_pos * 4).min(4096) & !3,
            None => 4096,
        };
        if len == 0 {
            return Err(oops("GNU hash: chain ran past its segment".into()));
        }
        let block = img.read(chains_avma + word_pos * 4, len)?;
        let n = block.len() / 4;
        if n == 0 {
            return Err(oops("GNU hash: empty chain read".into()));
        }
        for k in 0..n {
            let chain = u32_at(&block, k * 4)?;
            idx += 1;
            if chain & 1 != 0 {
                return Ok(idx as usize);
            }
            if idx as usize > 5_000_000 {
                return Err(oops("GNU hash: runaway chain".into()));
            }
        }
        word_pos += n as u64;
    }
}

/// Decode the `eh_frame_ptr` field of a `.eh_frame_hdr` mapped at `hdr_svma` to
/// the SVMA of `.eh_frame`, using gimli's DWARF EH pointer decoder.
fn decode_eh_frame_ptr(hdr: &[u8], hdr_svma: u64, little_endian: bool) -> Option<u64> {
    use gimli::{BaseAddresses, EhFrameHdr, RunTimeEndian};

    let endian = if little_endian {
        RunTimeEndian::Little
    } else {
        RunTimeEndian::Big
    };
    let bases = BaseAddresses::default().set_eh_frame_hdr(hdr_svma);
    EhFrameHdr::new(hdr, endian)
        .parse(&bases, std::mem::size_of::<usize>() as u8)
        .ok()?
        .eh_frame_ptr()
        .direct()
        .ok()
}

/// Calculate the base SVMA from `PT_LOAD` segments.
///
/// This matches the relative-address base of the object itself: the virtual
/// address of the first `PT_LOAD` segment.
fn calculate_base_svma(elf: &Elf) -> u64 {
    elf.program_headers
        .iter()
        .find(|ph| ph.p_type == PT_LOAD)
        .map_or(0, |ph| ph.p_vaddr)
}

/// Find a section header by name.
fn find_section_header<'a>(name: &str, elf: &'a Elf) -> Option<&'a goblin::elf::SectionHeader> {
    elf.section_headers.iter().find(|sh| {
        elf.shdr_strtab
            .get_at(sh.sh_name)
            .is_some_and(|n| n == name)
    })
}

fn find_section_range_in_file(name: &str, elf: &Elf) -> Option<(u64, Range<usize>)> {
    let sh = find_section_header(name, elf)?;
    let start = sh.sh_offset.try_into().ok()?;
    let size: usize = sh.sh_size.try_into().ok()?;
    Some((sh.sh_addr, start..start.checked_add(size)?))
}

/// Return the half-open ELF virtual-address range for `name`.
///
/// A section whose address plus size overflows `u64` is rejected.
pub(super) fn find_section_range(name: &str, elf: &Elf) -> Option<Range<u64>> {
    let section = find_section_header(name, elf)?;
    let end = section.sh_addr.checked_add(section.sh_size)?;
    Some(section.sh_addr..end)
}

/// Find a section by name and return its file-offset range.
fn find_section_file_range(name: &str, elf: &Elf) -> Option<Range<u64>> {
    find_section_header(name, elf).map(|sh| sh.sh_offset..(sh.sh_offset + sh.sh_size))
}

fn contribution_from_segment(seg: &chronon_process::elf::LoadSegment) -> SvmaFileRange {
    SvmaFileRange {
        svma: seg.p_vaddr,
        file_offset: seg.p_offset,
        size: seg.p_filesz,
    }
}

fn resolve_image_base_from_reference(
    base_svma: u64,
    reference: SvmaFileRange,
    mapping_start_file_offset: u64,
    mapping_start_avma: u64,
) -> ModuleImageBase {
    let image_bias = chronon_process::elf::compute_vma_bias(
        reference.file_offset,
        reference.svma,
        mapping_start_file_offset,
        mapping_start_avma,
    );
    ModuleImageBase::new(base_svma.wrapping_add(image_bias), base_svma)
}

/// Convert a `ModuleInfo` to a framehop Module.
///
/// Uses one image-wide `base_avma` / `base_svma` pair together with the
/// mapping-specific `avma_range`.
///
/// This is the shared conversion logic used by both `ModuleManager`
/// and `CoreModuleLoader`.
///
/// Returns `None` until both the image base and section data are available.
pub(super) fn module_to_framehop(
    module: &ModuleInfo,
) -> Option<framehop::Module<FramehopSectionData>> {
    let section_info = module.section_info.as_ref()?;
    module_to_framehop_with_section_info(module, section_info)
}

#[inline]
fn svma_range(svma: Option<u64>, data: Option<&ElfSectionData>) -> Option<Range<u64>> {
    let addr = svma?;
    let len = data?.len() as u64;
    Some(addr..addr + len)
}

pub(super) fn module_to_framehop_with_section_info(
    module: &ModuleInfo,
    section_info: &ElfSectionInfo,
) -> Option<framehop::Module<FramehopSectionData>> {
    let image_base = module.image_base?;

    let explicit_info = framehop::ExplicitModuleSectionInfo {
        base_svma: image_base.svma,
        text_svma: section_info.text_svma.clone(),
        text: None,
        stubs_svma: None,
        stub_helper_svma: None,
        got_svma: section_info.got_svma.clone(),
        unwind_info: None,
        eh_frame_svma: svma_range(section_info.eh_frame_svma, section_info.eh_frame.as_ref()),
        eh_frame: section_info.eh_frame.clone(),
        eh_frame_hdr_svma: svma_range(
            section_info.eh_frame_hdr_svma,
            section_info.eh_frame_hdr.as_ref(),
        ),
        eh_frame_hdr: section_info.eh_frame_hdr.clone(),
        debug_frame: None,
        text_segment_svma: None,
        text_segment: None,
    };

    Some(framehop::Module::new(
        module.name.clone(),
        module.avma_range.clone(),
        image_base.avma,
        explicit_info,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux::test_fixtures::fake_hard_case_section_info;

    #[test]
    fn mapped_program_headers_skip_an_unreadable_gap() {
        use chronon_process::{
            LinuxMemoryReader, LinuxProcess, ProcessAttachOptions, ProcessMemory, RemoteAddress,
        };
        use goblin::elf::header::Header;
        use goblin::elf::program_header::{PF_R, PT_NOTE, PT_PHDR};
        use memmap2::MmapMut;
        use scroll::{ctx::IntoCtx, Pwrite};

        // SAFETY: sysconf has no pointer arguments or side effects on memory.
        let page_size = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap();
        let phdr_offset = 2 * page_size;
        let process = LinuxProcess::with_options(
            i32::try_from(std::process::id()).unwrap(),
            ProcessAttachOptions::default().with_memory_reader(LinuxMemoryReader::ProcessVmReadv),
        )
        .unwrap();

        for container in [Container::Little, Container::Big] {
            for endian in [Endian::Little, Endian::Big] {
                let ctx = Ctx::new(container, endian);
                let file = tempfile::NamedTempFile::new().unwrap();
                file.as_file().set_len((3 * page_size) as u64).unwrap();
                // SAFETY: this test owns the file and does not resize it while mapped.
                let mut bytes = unsafe { MmapMut::map_mut(file.as_file()) }.unwrap();
                let mut header = Header::new(ctx);
                header.e_phoff = phdr_offset as u64;
                header.e_phnum = 4;
                let table_size = u64::from(header.e_phnum) * u64::from(header.e_phentsize);
                let note_offset = phdr_offset + table_size as usize;
                header.into_ctx(&mut bytes[..64], ctx);
                bytes[note_offset..note_offset + 20].copy_from_slice(&build_id_note(endian));
                let base_svma = 0x40_0000;
                let headers = [
                    ProgramHeader {
                        p_type: PT_LOAD,
                        p_flags: PF_R,
                        p_vaddr: base_svma,
                        p_filesz: page_size as u64,
                        p_memsz: page_size as u64,
                        ..ProgramHeader::default()
                    },
                    ProgramHeader {
                        p_type: PT_LOAD,
                        p_flags: PF_R,
                        p_offset: phdr_offset as u64,
                        p_vaddr: base_svma + phdr_offset as u64,
                        p_filesz: page_size as u64,
                        p_memsz: page_size as u64,
                        ..ProgramHeader::default()
                    },
                    ProgramHeader {
                        p_type: PT_PHDR,
                        p_flags: PF_R,
                        p_offset: phdr_offset as u64,
                        p_vaddr: base_svma + phdr_offset as u64,
                        p_filesz: table_size,
                        p_memsz: table_size,
                        ..ProgramHeader::default()
                    },
                    ProgramHeader {
                        p_type: PT_NOTE,
                        p_flags: PF_R,
                        p_offset: note_offset as u64,
                        p_vaddr: base_svma + note_offset as u64,
                        p_filesz: 20,
                        p_memsz: 20,
                        ..ProgramHeader::default()
                    },
                ];
                for (index, phdr) in headers.iter().enumerate() {
                    bytes
                        .pwrite_with(
                            phdr.clone(),
                            phdr_offset + index * ProgramHeader::size(ctx),
                            ctx,
                        )
                        .unwrap();
                }
                let header_avma = bytes.as_ptr() as u64;
                // SAFETY: the range is one complete page inside this owned map.
                // No Rust reference to that page is used after this call.
                assert_eq!(
                    unsafe {
                        libc::mprotect(
                            bytes.as_mut_ptr().add(page_size).cast(),
                            page_size,
                            libc::PROT_NONE,
                        )
                    },
                    0
                );
                assert!(process
                    .read_memory(RemoteAddress::new(header_avma as usize + page_size), 1)
                    .is_err());

                let image = MappedImage::map(&process, header_avma).unwrap();
                assert_eq!(image.elf.program_headers, headers);
                assert_eq!(image.base_svma, base_svma);
                assert_eq!(image.load_bias, header_avma.wrapping_sub(base_svma));
                let linked = load_build_id_from_memory(&process, header_avma).unwrap();
                assert_eq!(linked.bytes, b"test");
                assert_eq!(linked.little_endian, endian == Endian::Little);
                file.close().unwrap();
                let unlinked = load_build_id_from_memory(&process, header_avma).unwrap();
                assert_eq!(unlinked.bytes, linked.bytes);
                assert_eq!(unlinked.little_endian, linked.little_endian);
            }
        }
    }

    #[test]
    fn mapped_program_headers_reject_address_overflow() {
        use goblin::elf::header::Header;
        use scroll::ctx::IntoCtx;

        let process =
            chronon_process::LinuxProcess::new(i32::try_from(std::process::id()).unwrap()).unwrap();
        let ctx = Ctx::new(Container::Big, Endian::Little);
        let mut bytes = [0; 64];
        let header_avma = bytes.as_ptr() as u64;
        for (offset, expected) in [
            (u64::MAX, "program-header address overflow"),
            (usize::MAX as u64 - header_avma, "read range overflow"),
        ] {
            let mut header = Header::new(ctx);
            header.e_phoff = offset;
            header.e_phnum = 1;
            header.into_ctx(&mut bytes, ctx);

            let error = MappedImage::map(&process, header_avma).err().unwrap();
            assert!(
                matches!(error, Error::ElfRecovery { stage: "ELF", detail, .. } if detail == expected)
            );
        }
    }

    #[test]
    fn mapped_program_headers_reject_invalid_entry_sizes() {
        use goblin::elf::header::Header;
        use scroll::ctx::IntoCtx;

        let process =
            chronon_process::LinuxProcess::new(i32::try_from(std::process::id()).unwrap()).unwrap();
        for container in [Container::Little, Container::Big] {
            let ctx = Ctx::new(container, Endian::Little);
            let size = ProgramHeader::size(ctx) as u16;
            for entry_size in [0, size - 1, size + 1, u16::MAX] {
                let mut bytes = [0; 64];
                let mut header = Header::new(ctx);
                header.e_phoff = 64;
                header.e_phnum = 1;
                header.e_phentsize = entry_size;
                header.into_ctx(&mut bytes, ctx);

                let error = MappedImage::map(&process, bytes.as_ptr() as u64)
                    .err()
                    .unwrap();
                assert!(
                    matches!(error, Error::ElfRecovery { stage: "ELF", detail, .. }
                    if detail == "invalid program-header entry size")
                );
            }
        }
    }

    #[test]
    fn mapped_program_headers_reject_a_truncated_table() {
        use chronon_process::{LinuxMemoryReader, LinuxProcess, ProcessAttachOptions};
        use goblin::elf::header::Header;
        use memmap2::MmapMut;
        use scroll::ctx::IntoCtx;

        // SAFETY: sysconf has no pointer arguments or side effects on memory.
        let page_size = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap();
        let ctx = Ctx::new(Container::Big, Endian::Little);
        let mut bytes = MmapMut::map_anon(2 * page_size).unwrap();
        let mut header = Header::new(ctx);
        header.e_phoff = (page_size - ProgramHeader::size(ctx) / 2) as u64;
        header.e_phnum = 1;
        header.into_ctx(&mut bytes[..64], ctx);
        let header_avma = bytes.as_ptr() as u64;
        // SAFETY: the range is one complete page inside this owned map.
        // No Rust reference to that page is used after this call.
        assert_eq!(
            unsafe {
                libc::mprotect(
                    bytes.as_mut_ptr().add(page_size).cast(),
                    page_size,
                    libc::PROT_NONE,
                )
            },
            0
        );
        let process = LinuxProcess::with_options(
            i32::try_from(std::process::id()).unwrap(),
            ProcessAttachOptions::default().with_memory_reader(LinuxMemoryReader::ProcessVmReadv),
        )
        .unwrap();

        let error = MappedImage::map(&process, header_avma).err().unwrap();
        assert!(
            matches!(error, Error::ElfRecovery { stage: "ELF", detail, source: Some(_), .. }
            if detail == format!("failed to read 56 bytes at 0x{:x}", header_avma + header.e_phoff))
        );
    }

    fn build_id_note(endian: Endian) -> [u8; 20] {
        use scroll::Pwrite;

        let mut note = [0; 20];
        note.pwrite_with(4u32, 0, endian).unwrap();
        note.pwrite_with(4u32, 4, endian).unwrap();
        note.pwrite_with(3u32, 8, endian).unwrap();
        note[12..16].copy_from_slice(b"GNU\0");
        note[16..20].copy_from_slice(b"test");
        note
    }

    #[test]
    fn test_extract_sections_from_libc() {
        // Test with libc which should always be available
        let libc_paths = [
            "/lib/x86_64-linux-gnu/libc.so.6",
            "/lib/aarch64-linux-gnu/libc.so.6",
            "/lib64/libc.so.6",
            "/usr/lib/libc.so.6",
        ];

        let result = libc_paths
            .iter()
            .find_map(|path| load_elf_sections_from_path(Path::new(path)).ok());
        let Some(result) = result else {
            eprintln!("No libc found, skipping test");
            return;
        };
        assert!(result.text_svma.is_some(), "libc should have .text section");
        assert!(
            result.eh_frame.is_some() || result.eh_frame_hdr.is_some(),
            "libc should have .eh_frame or .eh_frame_hdr"
        );
    }

    #[test]
    #[allow(clippy::manual_is_multiple_of)]
    fn test_calculate_base_svma_from_real_elf() {
        use std::fs::File;

        let paths = [
            "/lib/x86_64-linux-gnu/libc.so.6",
            "/lib/aarch64-linux-gnu/libc.so.6",
            "/lib64/libc.so.6",
            "/usr/lib/libc.so.6",
            "/bin/ls",
            "/usr/bin/ls",
        ];

        for path in &paths {
            if let Ok(file) = File::open(path) {
                // SAFETY: the test does not modify or truncate this executable
                // while the read-only map exists.
                if let Ok(mmap) = unsafe { Mmap::map(&file) } {
                    if let Ok(elf) = Elf::parse(&mmap) {
                        let base = calculate_base_svma(&elf);
                        let first_load = elf
                            .program_headers
                            .iter()
                            .find(|ph| ph.p_type == PT_LOAD)
                            .map(|ph| ph.p_vaddr)
                            .unwrap_or(0);
                        assert!(
                            base == first_load,
                            "base_svma {base:#x} should match first PT_LOAD {first_load:#x} for {path}",
                        );
                        return;
                    }
                }
            }
        }
        eprintln!("No ELF binary found, skipping test");
    }

    #[test]
    fn test_resolve_mapping_matches_samply_hard_case() {
        let section_info = fake_hard_case_section_info();

        let resolved = ElfImageLayout::new(&section_info)
            .resolve_mapping(0x14bd000, 0x55d605384000, 0xf5d000)
            .map(|resolved| resolved.image_base);
        assert_eq!(resolved, Some(ModuleImageBase::new(0x55d603ec6000, 0)));
    }

    #[test]
    fn test_resolve_mapping_falls_back_to_text_section() {
        let section_info = ElfSectionInfo {
            base_svma: 0,
            text_svma: Some(0x4000..0x5000),
            text_file_range: Some(0x3000..0x4000),
            eh_frame_svma: None,
            eh_frame: None,
            eh_frame_hdr_svma: None,
            eh_frame_hdr: None,
            got_svma: None,
            load_segments: Box::default(),
        };

        let resolved = ElfImageLayout::new(&section_info)
            .resolve_mapping(0x3000, 0x7f00_1000, 0x1000)
            .map(|resolved| resolved.image_base);
        assert_eq!(resolved, Some(ModuleImageBase::new(0x7eff_d000, 0)));
    }

    #[test]
    fn test_resolve_mapping_does_not_guess_from_page_overlap() {
        let section_info = ElfSectionInfo {
            base_svma: 0,
            text_svma: Some(0x23c10..0x24c10),
            text_file_range: Some(0x13c10..0x14c10),
            eh_frame_svma: None,
            eh_frame: None,
            eh_frame_hdr_svma: None,
            eh_frame_hdr: None,
            got_svma: None,
            load_segments: vec![chronon_process::elf::LoadSegment {
                p_offset: 0x13c10,
                p_filesz: 0x1000,
                p_memsz: 0x1000,
                p_vaddr: 0x23c10,
                p_flags: 0x5,
            }]
            .into_boxed_slice(),
        };

        let resolved = ElfImageLayout::new(&section_info)
            .resolve_mapping(0x13000, 0x5555_5556_8000, 0x800)
            .map(|resolved| resolved.image_base);
        assert_eq!(resolved, None);
    }

    #[test]
    fn test_missing_section_returns_none() {
        use std::fs::File;

        let paths = ["/bin/ls", "/usr/bin/ls"];

        for path in &paths {
            if let Ok(file) = File::open(path) {
                // SAFETY: the test does not modify or truncate this executable
                // while the read-only map exists.
                if let Ok(mmap) = unsafe { Mmap::map(&file) } {
                    if let Ok(elf) = Elf::parse(&mmap) {
                        // .nonexistent_section_xyz should not exist
                        let missing = find_section_range_in_file(".nonexistent_section_xyz", &elf);
                        assert!(
                            missing.is_none(),
                            "nonexistent section file range should return None"
                        );

                        let missing_range = find_section_range(".nonexistent_section_xyz", &elf);
                        assert!(
                            missing_range.is_none(),
                            "nonexistent section range should return None"
                        );
                        return;
                    }
                }
            }
        }
        eprintln!("No ELF binary found, skipping test");
    }

    #[test]
    fn test_load_elf_sections_from_nonexistent_path() {
        let result = load_elf_sections_from_path(Path::new("/nonexistent/path/to/binary"));
        assert!(result.is_err(), "nonexistent path should return error");
    }

    #[test]
    fn test_load_elf_sections_from_non_elf() {
        // /etc/passwd is definitely not an ELF file
        #[cfg(unix)]
        {
            let result = load_elf_sections_from_path(Path::new("/etc/passwd"));
            assert!(result.is_err(), "non-ELF file should return error");
        }
    }
}

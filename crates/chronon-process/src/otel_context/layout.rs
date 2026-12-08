//! glibc and musl thread layouts for the publisher's architecture.

use goblin::elf::header::{EM_AARCH64, EM_X86_64};
use goblin::elf::program_header::PT_LOAD;
use goblin::elf::section_header::SHN_UNDEF;
use goblin::elf::sym::{Sym, STT_FUNC, STT_OBJECT};
use goblin::elf::Elf;

use super::mapped_image;
use super::tls::TlsAccess;
use crate::auxv::AuxvEntries;
use crate::proc_maps::ProcMapEntry;
use crate::ProcessMemory;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Architecture {
    X86_64,
    Aarch64,
}

impl Architecture {
    pub(super) fn from_elf(elf: &Elf<'_>) -> Option<Self> {
        if !elf.is_64 || !elf.little_endian {
            return None;
        }
        match elf.header.e_machine {
            EM_X86_64 => Some(Self::X86_64),
            EM_AARCH64 => Some(Self::Aarch64),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Libc {
    Glibc,
    Musl,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ThreadLayout {
    pub(super) arch: Architecture,
    pub(super) libc: Libc,
    /// Add this to CPython's pthread handle to obtain the hardware thread pointer.
    pub(super) pthread_to_tp: u64,
}

impl ThreadLayout {
    pub(super) fn detect(
        memory: &impl ProcessMemory,
        entries: &[ProcMapEntry],
        arch: Architecture,
        access: TlsAccess,
    ) -> Option<Self> {
        // Identify the loader that actually initialized TLS. Its mapped file can
        // be named libc.so even when PT_INTERP names ld-musl-*.so.1.
        let auxv = std::fs::read(format!("/proc/{}/auxv", memory.pid())).ok()?;
        let aux =
            |key| AuxvEntries::new(&auxv, 8)?.find_map(|(tag, val)| (tag == key).then_some(val));
        let base = aux(libc::AT_BASE)?;
        let address = if base == 0 { aux(libc::AT_PHDR)? } else { base };
        let entry = entries
            .iter()
            .find(|e| e.address_range.contains(&(address as usize)))?;
        let image = mapped_image(memory, entry)?;
        let elf = Elf::parse(&image).ok()?;
        if Architecture::from_elf(&elf)? != arch {
            return None;
        }
        // Without an interpreter the executable owns its initial TLS block.
        // Only a local-exec access can use the common static layout below.
        let static_executable =
            base == 0 && elf.interpreter.is_none() && matches!(access, TlsAccess::LocalExec { .. });
        let libc = match elf.soname.unwrap_or_default() {
            name if name.starts_with("ld-linux-") => Libc::Glibc,
            name if name.starts_with("libc.musl-") => Libc::Musl,
            _ if defined_symbol(&elf, "__dls3", STT_FUNC).is_some() => Libc::Musl,
            _ if !static_executable => return None,
            _ if defined_symbol(&elf, PTHREAD_SIZE, STT_OBJECT).is_some() => Libc::Glibc,
            _ => Libc::Musl,
        };
        let pthread_to_tp = match (arch, libc) {
            (Architecture::X86_64, _) => 0,
            (Architecture::Aarch64, Libc::Musl) => {
                musl_pthread_offset(symbol_bytes(&elf, &image, "pthread_self", STT_FUNC)?)?
            }
            (Architecture::Aarch64, Libc::Glibc) => entries.iter().find_map(|e| {
                let image = mapped_image(memory, e)?;
                glibc_pthread_size(&image)
            })?,
        };
        Some(Self {
            arch,
            libc,
            pthread_to_tp,
        })
    }

    pub(super) fn dtv_offset(self) -> i64 {
        match (self.arch, self.libc) {
            (Architecture::X86_64, _) => 8,
            (Architecture::Aarch64, Libc::Glibc) => 0,
            (Architecture::Aarch64, Libc::Musl) => -8,
        }
    }
}

const PTHREAD_SIZE: &str = "_thread_db_sizeof_pthread";

fn defined_symbol(elf: &Elf<'_>, name: &str, kind: u8) -> Option<Sym> {
    elf.dynsyms.iter().find(|sym| {
        sym.st_type() == kind
            && sym.st_shndx != SHN_UNDEF as usize
            && elf.dynstrtab.get_at(sym.st_name) == Some(name)
    })
}

// A stripped libc can omit section headers. Use the file-backed load segment.
fn symbol_bytes<'a>(elf: &Elf<'_>, image: &'a [u8], name: &str, kind: u8) -> Option<&'a [u8]> {
    let sym = defined_symbol(elf, name, kind)?;
    let size = usize::try_from(sym.st_size).ok()?;
    elf.program_headers
        .iter()
        .filter(|ph| ph.p_type == PT_LOAD)
        .find_map(|ph| {
            let offset = usize::try_from(sym.st_value.checked_sub(ph.p_vaddr)?).ok()?;
            let start = usize::try_from(ph.p_offset).ok()?;
            let len = usize::try_from(ph.p_filesz).ok()?;
            let segment = image.get(start..)?.get(..len)?;
            segment.get(offset..)?.get(..size)
        })
}

fn glibc_pthread_size(image: &[u8]) -> Option<u64> {
    let elf = Elf::parse(image).ok()?;
    if Architecture::from_elf(&elf)? != Architecture::Aarch64
        || !(matches!(elf.soname, Some("libpthread.so.0" | "libc.so.6"))
            || elf.interpreter.is_some()
            || elf.header.e_type == goblin::elf::header::ET_EXEC)
    {
        return None;
    }
    let bytes = symbol_bytes(&elf, image, PTHREAD_SIZE, STT_OBJECT)?;
    let size = u32::from_le_bytes(bytes.try_into().ok()?);
    (size != 0).then_some(u64::from(size))
}

// On AArch64 musl's pthread_self returns TP - sizeof(struct pthread).
// That size is private to the target build. Read the adjustment from its
// implementation and require that the same register feeds the subtraction.
fn musl_pthread_offset(code: &[u8]) -> Option<u64> {
    let (instructions, _) = code.as_chunks::<4>();
    let mut words = instructions.iter().map(|&w| u32::from_le_bytes(w));
    let mrs = words.find(|&w| !matches!(w, 0xd503201f | 0xd503245f | 0xd50324df))?;
    let reg = mrs & 31;
    if mrs & !31 != 0xd53bd040 || reg == 31 {
        // mrs xN, tpidr_el0
        return None;
    }
    let sub = words.next()?;
    if sub & 0xff8003ff != (0xd1000000 | reg << 5) || words.next()? != 0xd65f03c0 {
        return None; // sub x0, xN, #imm; ret
    }
    let imm = u64::from((sub >> 10) & 0xfff);
    let shift = if sub & (1 << 22) != 0 { 12 } else { 0 };
    (imm != 0).then_some(imm << shift)
}

#[cfg(test)]
mod tests {
    use super::musl_pthread_offset;

    #[test]
    fn reads_the_pthread_adjustment_from_target_code() {
        let decode = |words: &[u32]| {
            let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            musl_pthread_offset(&bytes)
        };
        let mrs = 0xd53bd040; // mrs x0, tpidr_el0
        let sub = 0xd1032000; // sub x0, x0, #200
        let ret = 0xd65f03c0;
        assert_eq!(decode(&[mrs, sub, ret]), Some(200));
        assert_eq!(
            decode(&[0xd503245f, mrs | 8, 0xd102e100, ret]), // sub x0, x8, #184
            Some(184)
        );
        assert_eq!(decode(&[mrs | 8, sub, ret]), None);
        assert_eq!(decode(&[mrs, sub | 1, ret]), None);
        assert_eq!(decode(&[mrs, sub]), None);
    }
}

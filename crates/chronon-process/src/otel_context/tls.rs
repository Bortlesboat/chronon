//! ELF access models and x86-64 glibc TLS locations.

use std::num::NonZeroU16;
use std::ops::Range;

use goblin::elf::header::{EM_X86_64, ET_EXEC};
use goblin::elf::program_header::PT_TLS;
use goblin::elf::reloc::{R_X86_64_DTPMOD64, R_X86_64_TLSDESC, R_X86_64_TPOFF64};
use goblin::elf::section_header::SHN_UNDEF;
use goblin::elf::sym::STT_TLS;
use goblin::elf::Elf;

use super::read;
use crate::ProcessMemory;

const THREAD_CONTEXT_SYMBOL: &str = "otel_thread_ctx_v1";

/// `tcbhead_t.dtv` in glibc's x86-64 thread control block.
const TCB_DTV_OFFSET: u64 = 8;
const DTV_ENTRY_LEN: u64 = 16;
const DTV_UNALLOCATED: u64 = u64::MAX;

/// Where the TLS variable lives relative to a thread.
#[derive(Clone, Copy, Debug)]
pub(super) enum TlsLocation {
    /// Offset from the thread pointer into the static TLS block.
    Static(i64),
    /// Offset into a module's block, found through the thread's DTV.
    Dynamic { module_id: NonZeroU16, offset: u64 },
}

/// How code reaches the variable, in order of preference.
#[derive(Clone, Copy)]
pub(super) enum TlsAccess {
    /// The GOT slot holds the TP-relative offset.
    InitialExec { slot: u64 },
    /// The slot holds a TLS descriptor `{resolver, argument}`.
    TlsDesc { slot: u64, addend: u64 },
    /// The slot holds a `tls_index {module_id, offset}`.
    GeneralDynamic { slot: u64 },
    /// The slot holds only the module ID; the offset is static.
    LocalDynamic { slot: u64, offset: u64 },
    /// No relocation: the executable's own block sits below the thread pointer.
    LocalExec { offset: i64 },
}

impl TlsAccess {
    /// Find how `elf` reaches its own definition of the thread context variable.
    pub(super) fn find(elf: &Elf<'_>) -> Option<Self> {
        if elf.header.e_machine != EM_X86_64 {
            return None;
        }
        let (index, symbol) = elf.dynsyms.iter().enumerate().find(|(_, symbol)| {
            symbol.st_type() == STT_TLS
                && symbol.st_shndx != SHN_UNDEF as usize
                && symbol.st_size == 8
                && elf.dynstrtab.get_at(symbol.st_name) == Some(THREAD_CONTEXT_SYMBOL)
        })?;
        let value = symbol.st_value;
        // A relocation without a symbol refers to this module, and its addend
        // locates the variable inside it.
        elf.dynrelas
            .iter()
            .chain(elf.pltrelocs.iter())
            .filter_map(|reloc| {
                let named = reloc.r_sym == index;
                let anonymous = reloc.r_sym == 0;
                let addend = reloc.r_addend.unwrap_or(0) as u64;
                let slot = reloc.r_offset;
                Some(match reloc.r_type {
                    R_X86_64_TPOFF64 if named || (anonymous && addend == value) => {
                        Self::InitialExec { slot }
                    }
                    R_X86_64_TLSDESC if named => Self::TlsDesc { slot, addend: 0 },
                    R_X86_64_TLSDESC if anonymous && addend <= value => Self::TlsDesc {
                        slot,
                        addend: value - addend,
                    },
                    R_X86_64_DTPMOD64 if named => Self::GeneralDynamic { slot },
                    R_X86_64_DTPMOD64 if anonymous => Self::LocalDynamic {
                        slot,
                        offset: value,
                    },
                    _ => return None,
                })
            })
            .min_by_key(|access| match access {
                Self::InitialExec { .. } => 0,
                Self::TlsDesc { .. } => 1,
                Self::GeneralDynamic { .. } => 2,
                Self::LocalDynamic { .. } => 3,
                Self::LocalExec { .. } => 4,
            })
            .or_else(|| Self::local_exec(elf, value))
    }

    fn local_exec(elf: &Elf<'_>, value: u64) -> Option<Self> {
        if elf.interpreter.is_none() && elf.header.e_type != ET_EXEC {
            return None;
        }
        let tls = elf
            .program_headers
            .iter()
            .find(|header| header.p_type == PT_TLS)?;
        let block = tls.p_memsz.next_multiple_of(tls.p_align.max(1));
        Some(Self::LocalExec {
            offset: value.wrapping_sub(block) as i64,
        })
    }

    /// Read the loader's relocated slot and turn it into a location.
    pub(super) fn locate<P: ProcessMemory>(
        self,
        memory: &P,
        bias: u64,
        image: Range<u64>,
    ) -> Option<TlsLocation> {
        match self {
            Self::LocalExec { offset } => Some(TlsLocation::Static(offset)),
            Self::InitialExec { slot } => {
                // Static TLS sits below the thread pointer, so anything else is an
                // unapplied relocation.
                let offset: i64 = read(memory, bias.wrapping_add(slot))?;
                (offset < 0).then_some(TlsLocation::Static(offset))
            }
            Self::TlsDesc { slot, addend } => {
                let [resolver, argument]: [u64; 2] = read(memory, bias.wrapping_add(slot))?;
                // Before glibc 2.34 an unused descriptor stays bound to the
                // image's own lazy trampoline.
                if resolver == 0 || image.contains(&resolver) {
                    return None;
                }
                // A static offset is negative, while a pointer to a `tls_index` never is.
                if (argument as i64) < 0 {
                    return Some(TlsLocation::Static(argument.wrapping_add(addend) as i64));
                }
                let [module_id, offset]: [u64; 2] = read(memory, argument)?;
                TlsLocation::dynamic(module_id, offset.wrapping_add(addend))
            }
            Self::GeneralDynamic { slot } => {
                let [module_id, offset]: [u64; 2] = read(memory, bias.wrapping_add(slot))?;
                TlsLocation::dynamic(module_id, offset)
            }
            Self::LocalDynamic { slot, offset } => {
                TlsLocation::dynamic(read(memory, bias.wrapping_add(slot))?, offset)
            }
        }
    }
}

impl TlsLocation {
    fn dynamic(module_id: u64, offset: u64) -> Option<Self> {
        // Zero is an unapplied relocation; IDs are small sequential integers.
        let module_id = NonZeroU16::new(u16::try_from(module_id).ok()?)?;
        Some(Self::Dynamic { module_id, offset })
    }

    pub(super) fn variable_address<P: ProcessMemory>(
        self,
        memory: &P,
        thread_pointer: u64,
    ) -> Option<u64> {
        match self {
            Self::Static(offset) => Some(thread_pointer.wrapping_add_signed(offset)),
            Self::Dynamic { module_id, offset } => {
                let module_id = u64::from(module_id.get());
                // The TCB points at dtv[0]; dtv[-1] holds the slot count. A thread
                // that never touched the module has a short DTV or no block yet.
                let dtv: u64 = read(memory, thread_pointer.wrapping_add(TCB_DTV_OFFSET))?;
                let slots: u64 = read(memory, dtv.wrapping_sub(DTV_ENTRY_LEN))?;
                if module_id > slots {
                    return None;
                }
                let block: u64 = read(memory, dtv.wrapping_add(module_id * DTV_ENTRY_LEN))?;
                (block != 0 && block != DTV_UNALLOCATED).then(|| block.wrapping_add(offset))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::protocol::read_record;
    use super::*;
    use crate::TraceContext;

    fn own_process() -> crate::LinuxProcess {
        crate::LinuxProcess::new(std::process::id() as i32).unwrap()
    }

    fn address<T>(value: &T) -> u64 {
        std::ptr::from_ref(value) as u64
    }

    #[test]
    fn follows_dtv_to_valid_record() {
        let mut record = [0xab_u8; 25];
        record[16..24].fill(0xcd);
        record[24] = 1;
        let block = [0, address(&record)];
        // 16-byte entries: dtv[-1] is the slot count, dtv[0] the generation,
        // and dtv[1] module 1's block.
        let dtv = [1, 0, 0, 0, address(&block), 0];
        let tcb = [0, address(&dtv[2])];
        let location = TlsLocation::dynamic(1, 8).unwrap();
        let process = own_process();

        let variable = location.variable_address(&process, address(&tcb)).unwrap();

        assert_eq!(
            read_record(&process, variable),
            Some(TraceContext {
                trace_id: [0xab; 16],
                span_id: [0xcd; 8],
            })
        );
    }
}

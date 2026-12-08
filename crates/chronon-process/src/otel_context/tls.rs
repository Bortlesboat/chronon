//! ELF access models and libc TLS locations on x86-64 and AArch64.

use std::num::NonZeroU16;
use std::ops::Range;

use goblin::elf::header::ET_EXEC;
use goblin::elf::program_header::PT_TLS;
use goblin::elf::reloc::{
    R_AARCH64_TLSDESC, R_AARCH64_TLS_DTPMOD, R_AARCH64_TLS_TPREL, R_X86_64_DTPMOD64,
    R_X86_64_TLSDESC, R_X86_64_TPOFF64,
};
use goblin::elf::section_header::SHN_UNDEF;
use goblin::elf::sym::STT_TLS;
use goblin::elf::Elf;

use super::layout::{Architecture, Libc, ThreadLayout};
use super::read;
use crate::ProcessMemory;

const THREAD_CONTEXT_SYMBOL: &str = "otel_thread_ctx_v1";

// Static AArch64 resolvers return the argument at descriptor + 8. A loader
// can prefix the two instructions with a BTI landing pad or a NOP.
fn aarch64_static_resolver(memory: &impl ProcessMemory, resolver: u64) -> Option<bool> {
    const LOAD_ARG: u32 = 0xf9400400; // ldr x0, [x0, #8]
    const RET: u32 = 0xd65f03c0;
    match read::<[u32; 2]>(memory, resolver)? {
        [LOAD_ARG, RET] => Some(true),
        [0xd503245f | 0xd503201f, LOAD_ARG] => {
            Some(read::<u32>(memory, resolver.checked_add(8)?)? == RET)
        }
        _ => Some(false),
    }
}

/// Where the TLS variable lives relative to a thread.
#[derive(Clone, Copy, Debug)]
pub(super) enum TlsLocation {
    /// Offset from the thread pointer into the static TLS block.
    Static(i64),
    /// Offset into a module's block, found through the thread's DTV.
    Dynamic {
        module_id: NonZeroU16,
        offset: u64,
        /// glibc's TLSDESC generation. Plain tls_index relocations have no minimum.
        min_generation: u64,
    },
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
    /// No relocation: the executable's TLS block has a fixed offset from TP.
    LocalExec { offset: i64 },
}

impl TlsAccess {
    /// Find how `elf` reaches its own definition of the thread context variable.
    pub(super) fn find(elf: &Elf<'_>, arch: Architecture) -> Option<Self> {
        let (tpoff, tlsdesc, dtpmod) = match arch {
            Architecture::X86_64 => (R_X86_64_TPOFF64, R_X86_64_TLSDESC, R_X86_64_DTPMOD64),
            Architecture::Aarch64 => (R_AARCH64_TLS_TPREL, R_AARCH64_TLSDESC, R_AARCH64_TLS_DTPMOD),
        };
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
                    kind if kind == tpoff && (named || (anonymous && addend == value)) => {
                        Self::InitialExec { slot }
                    }
                    kind if kind == tlsdesc && named && addend == 0 => {
                        Self::TlsDesc { slot, addend: 0 }
                    }
                    kind if kind == tlsdesc && anonymous && addend <= value => Self::TlsDesc {
                        slot,
                        addend: value - addend,
                    },
                    kind if kind == dtpmod && named => Self::GeneralDynamic { slot },
                    kind if kind == dtpmod && anonymous => Self::LocalDynamic {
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
            .or_else(|| Self::local_exec(elf, value, arch))
    }

    fn local_exec(elf: &Elf<'_>, value: u64, arch: Architecture) -> Option<Self> {
        if elf.interpreter.is_none() && elf.header.e_type != ET_EXEC {
            return None;
        }
        let tls = elf
            .program_headers
            .iter()
            .find(|header| header.p_type == PT_TLS)?;
        let align = tls.p_align.max(1);
        if !align.is_power_of_two() || value.checked_add(8)? > tls.p_memsz {
            return None;
        }
        let offset = match arch {
            Architecture::X86_64 => {
                let padding = tls.p_vaddr.wrapping_add(tls.p_memsz).wrapping_neg() & (align - 1);
                let block = tls.p_memsz.checked_add(padding)?;
                i64::try_from(block.checked_sub(value)?)
                    .ok()?
                    .checked_neg()?
            }
            Architecture::Aarch64 => {
                // Place the executable's first TLS byte after the 16-byte TCB,
                // preserving the alignment of its PT_TLS segment.
                let padding = tls.p_vaddr.wrapping_sub(16) & (align - 1);
                i64::try_from(16_u64.checked_add(padding)?.checked_add(value)?).ok()?
            }
        };
        Some(Self::LocalExec { offset })
    }

    /// Read the loader's relocated slot and turn it into a location.
    pub(super) fn locate<P: ProcessMemory>(
        self,
        memory: &P,
        bias: u64,
        image: Range<u64>,
        layout: ThreadLayout,
    ) -> Option<TlsLocation> {
        match self {
            Self::LocalExec { offset } => Some(TlsLocation::Static(offset)),
            Self::InitialExec { slot } => {
                // Zero is an unapplied relocation.
                let offset: i64 = read(memory, bias.wrapping_add(slot))?;
                TlsLocation::static_offset(layout.arch, offset)
            }
            Self::TlsDesc { slot, addend } => {
                let [resolver, argument]: [u64; 2] = read(memory, bias.wrapping_add(slot))?;
                // Before glibc 2.34 an unused descriptor stays bound to the
                // image's own lazy trampoline.
                if resolver == 0 || image.contains(&resolver) {
                    return None;
                }
                let is_static = match layout.arch {
                    Architecture::X86_64 => (argument as i64) < 0,
                    Architecture::Aarch64 => aarch64_static_resolver(memory, resolver)?,
                };
                if is_static {
                    let offset = (argument as i64).checked_add_unsigned(addend)?;
                    return TlsLocation::static_offset(layout.arch, offset);
                }
                let [module_id, offset, generation] = match layout.libc {
                    Libc::Glibc => read(memory, argument)?,
                    Libc::Musl => {
                        let [module_id, offset]: [u64; 2] = read(memory, argument)?;
                        [module_id, offset, 0]
                    }
                };
                TlsLocation::dynamic(module_id, offset.checked_add(addend)?, generation)
            }
            Self::GeneralDynamic { slot } => {
                let [module_id, offset]: [u64; 2] = read(memory, bias.wrapping_add(slot))?;
                TlsLocation::dynamic(module_id, offset, 0)
            }
            Self::LocalDynamic { slot, offset } => {
                TlsLocation::dynamic(read(memory, bias.wrapping_add(slot))?, offset, 0)
            }
        }
    }
}

impl TlsLocation {
    fn static_offset(arch: Architecture, offset: i64) -> Option<Self> {
        match arch {
            Architecture::X86_64 if offset < 0 => Some(Self::Static(offset)),
            Architecture::Aarch64 if offset >= 16 => Some(Self::Static(offset)),
            _ => None,
        }
    }

    fn dynamic(module_id: u64, offset: u64, min_generation: u64) -> Option<Self> {
        // Zero is an unapplied relocation; IDs are small sequential integers.
        let module_id = NonZeroU16::new(u16::try_from(module_id).ok()?)?;
        Some(Self::Dynamic {
            module_id,
            offset,
            min_generation,
        })
    }

    pub(super) fn variable_address<P: ProcessMemory>(
        self,
        memory: &P,
        thread_pointer: u64,
        layout: ThreadLayout,
    ) -> Option<u64> {
        match self {
            Self::Static(offset) => thread_pointer.checked_add_signed(offset),
            Self::Dynamic {
                module_id,
                offset,
                min_generation,
            } => {
                let module_id = u64::from(module_id.get());
                let dtv: u64 = read(
                    memory,
                    thread_pointer.checked_add_signed(layout.dtv_offset())?,
                )?;
                let (slots, stride) = match layout.libc {
                    Libc::Glibc => {
                        // dtv[-1] holds the capacity; dtv[0] holds the generation.
                        let [slots, _, generation]: [u64; 3] = read(memory, dtv.checked_sub(16)?)?;
                        if generation < min_generation {
                            return None;
                        }
                        (slots, 16)
                    }
                    // musl stores the module count followed by one pointer per module.
                    Libc::Musl => (read::<u64>(memory, dtv)?, 8),
                };
                if module_id > slots {
                    return None;
                }
                let block: u64 = read(memory, dtv.checked_add(module_id * stride)?)?;
                if block == 0 || block == u64::MAX {
                    return None;
                }
                block.checked_add(offset)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn own_process() -> crate::LinuxProcess {
        crate::LinuxProcess::new(std::process::id() as i32).unwrap()
    }

    fn address<T>(value: &T) -> u64 {
        std::ptr::from_ref(value) as u64
    }

    #[test]
    fn dynamic_descriptor_rejects_missing_blocks_and_stale_glibc_slots() {
        let process = own_process();
        // Word 3 is the minimum generation on glibc and an unrelated link on musl.
        let argument = [2_u64, 24, 5];
        let descriptor = [1, address(&argument)];
        let access = TlsAccess::TlsDesc {
            slot: address(&descriptor),
            addend: 8,
        };
        let valid = Some(0x3020);
        for (slots, generation, block, glibc_result, musl_result) in [
            (1, 5, 0x3000, None, None),
            (2, 4, 0x3000, None, valid),
            (2, 5, 0, None, None),
            (2, 5, 0x3000, valid, valid),
        ] {
            let glibc_dtv: [u64; 8] = [slots, 0, generation, 0, 0, 0, block, 0];
            let musl_dtv = [slots, 0, block];
            for (libc, dtv, expected) in [
                (Libc::Glibc, address(&glibc_dtv[2]), glibc_result),
                (Libc::Musl, address(&musl_dtv[0]), musl_result),
            ] {
                let layout = ThreadLayout {
                    arch: Architecture::X86_64,
                    libc,
                    pthread_to_tp: 0,
                };
                let location = access.locate(&process, 0, 0..0, layout).unwrap();
                let tcb = [0, dtv]; // Both x86-64 layouts store the DTV at TP + 8.
                assert_eq!(
                    location.variable_address(&process, address(&tcb), layout),
                    expected,
                    "{libc:?}: slots={slots}, generation={generation}, block={block:#x}"
                );
            }
        }
    }

    #[test]
    fn aarch64_recognizes_the_static_tlsdesc_resolver() {
        let process = own_process();
        let load_arg = 0xf9400400_u32;
        let ret = 0xd65f03c0;
        for (code, expected) in [
            ([load_arg, ret, 0], true),
            ([0xd503245f, load_arg, ret], true),
            ([0xd503201f, load_arg, ret], true),
            ([0xd503201f, 0xa9be0be1, 0xa90113e3], false),
        ] {
            assert_eq!(
                aarch64_static_resolver(&process, address(&code)),
                Some(expected)
            );
        }
    }
}

//! ELF core-note parsing and thread-state extraction.

use goblin::elf::note::NT_PRSTATUS;
use goblin::elf::Elf;

#[cfg(target_arch = "aarch64")]
use crate::types::registers::CapturedRegs;
use crate::{Error, ObjectFormat, Result};

#[cfg(target_arch = "aarch64")]
use super::thread_state::parse_arm_code_pointer_mask;
use super::thread_state::parse_prstatus;
use super::{CoreFileProcess, CoreThreadState};

#[cfg(target_arch = "aarch64")]
const NT_ARM_PAC_MASK: u32 = 0x406;

impl CoreFileProcess {
    fn find_note_descriptor_in_bytes(bytes: &[u8], note_type: u32) -> Result<Option<Vec<u8>>> {
        let elf = Elf::parse(bytes).map_err(|source| Error::BinaryParse {
            format: ObjectFormat::ElfCore,
            path: None,
            source,
        })?;
        Self::find_note_descriptor_in_elf(&elf, bytes, note_type)
    }

    pub(super) fn find_note_descriptor_in_elf(
        elf: &Elf<'_>,
        bytes: &[u8],
        note_type: u32,
    ) -> Result<Option<Vec<u8>>> {
        let Some(notes) = elf.iter_note_headers(bytes) else {
            return Ok(None);
        };

        // Note order is significant here: return the first matching CORE note.
        for note in notes {
            let note = note.map_err(|source| Error::CoreNoteParse { source })?;
            if note.n_type == note_type && note.name == "CORE" {
                return Ok(Some(note.desc.to_vec()));
            }
        }
        Ok(None)
    }

    pub(super) fn find_note_descriptor(&self, note_type: u32) -> Result<Option<Vec<u8>>> {
        Self::find_note_descriptor_in_bytes(&self.mmap, note_type)
    }

    /// Parse thread states from `NT_PRSTATUS` notes in the core file.
    ///
    /// # Errors
    /// Returns an error if the ELF notes cannot be parsed.
    pub fn parse_thread_states(&self) -> Result<Vec<CoreThreadState>> {
        let mut thread_states = Vec::new();
        #[cfg(target_arch = "aarch64")]
        let mut code_pointer_mask = None;

        let elf = Elf::parse(&self.mmap).map_err(|source| Error::BinaryParse {
            format: ObjectFormat::ElfCore,
            path: Some(self.source_path.clone()),
            source,
        })?;

        if let Some(notes) = elf.iter_note_headers(&self.mmap) {
            for note in notes {
                let note = note.map_err(|source| Error::CoreNoteParse { source })?;
                if note.n_type == NT_PRSTATUS && note.name == "CORE" {
                    thread_states.push(parse_prstatus(note.desc, self.ctx.le)?);
                }
                #[cfg(target_arch = "aarch64")]
                if note.n_type == NT_ARM_PAC_MASK {
                    code_pointer_mask = Some(parse_arm_code_pointer_mask(note.desc, self.ctx.le)?);
                }
            }
        }

        #[cfg(target_arch = "aarch64")]
        if let Some(code_pointer_mask) = code_pointer_mask {
            for thread_state in &mut thread_states {
                if let CapturedRegs::Aarch64(regs) = &mut thread_state.regs {
                    regs.code_pointer_mask = code_pointer_mask;
                }
            }
        }

        Ok(thread_states)
    }
}

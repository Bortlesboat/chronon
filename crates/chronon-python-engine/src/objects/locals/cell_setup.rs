//! Recognize CPython's straight-line cell initialization prefix.

use super::{CO_FAST_CELL, CO_FAST_FREE};
use crate::objects::capture::CaptureBudget;
use crate::objects::remote::{RemoteCodeObject, RemoteInterpreterFrame};
use crate::offsets::PyDebugOffsets;
use crate::{CodeObjectAddr, Error, Result};
use chronon_process::{ProcessMemory, RemoteAddress};

/// The instruction pointer identifies an opcode before its body runs. Equality
/// therefore cannot prove whether MAKE_CELL/COPY_FREE_VARS changed the slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CellState {
    Before,
    During,
    After,
}

pub(super) struct CellSetup {
    initializers: Vec<Option<usize>>,
    code_units: usize,
}

struct Opcodes {
    make: u8,
    copy: u8,
    extend: u8,
    generator: u8,
    pop: u8,
    resume: &'static [u8],
}

impl Opcodes {
    fn for_minor(minor: u32) -> Option<Self> {
        // Include/opcode_ids.h for the supported CPython releases.
        match minor {
            13 => Some(Self {
                make: 94,
                copy: 62,
                extend: 71,
                generator: 35,
                pop: 32,
                resume: &[149, 207, 236],
            }),
            14 => Some(Self {
                make: 97,
                copy: 60,
                extend: 69,
                generator: 34,
                pop: 31,
                resume: &[128, 196, 245],
            }),
            15 => Some(Self {
                make: 96,
                copy: 58,
                extend: 67,
                generator: 32,
                pop: 29,
                resume: &[128, 200, 201, 244],
            }),
            _ => None,
        }
    }
}

impl CellSetup {
    pub(super) fn read<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        code: &RemoteCodeObject,
        code_addr: CodeObjectAddr,
        kinds: &[u8],
        budget: &CaptureBudget,
    ) -> Result<Option<Self>> {
        if !kinds
            .iter()
            .any(|kind| kind & (CO_FAST_CELL | CO_FAST_FREE) != 0)
        {
            return Ok(None);
        }
        let Some(opcodes) = Opcodes::for_minor(offsets.minor_version()) else {
            return Ok(None);
        };
        let size_address = crate::types::checked_remote_add(
            code_addr.as_remote(),
            offsets.pyobject.size.as_usize(),
        )?;
        let code_units = usize::try_from(handle.read_value::<isize>(size_address)?)
            .map_err(|_| Error::InvalidData("negative bytecode length".into()))?;
        if !budget.reserve_storage(
            kinds
                .len()
                .saturating_mul(std::mem::size_of::<Option<usize>>()),
        ) {
            return Err(Error::InvalidData(
                "cell setup exceeds capture storage".into(),
            ));
        }
        let base = code.addr_code_adaptive()?;
        parse_prefix(kinds, code_units, opcodes, |index| {
            let address = crate::types::checked_remote_add(base, index * 2)?;
            let mut unit = [0; 2];
            handle.read(address, &mut unit)?;
            Ok(unit)
        })
    }

    pub(super) fn state<P: ProcessMemory>(
        &self,
        handle: &P,
        offsets: &PyDebugOffsets,
        frame: &RemoteInterpreterFrame,
        code_addr: CodeObjectAddr,
        index: usize,
    ) -> Result<CellState> {
        let setup = self
            .initializers
            .get(index)
            .copied()
            .flatten()
            .ok_or_else(|| Error::InvalidData("cell initialization is unknown".into()))?;
        let base = active_bytecode_base(handle, offsets, frame, code_addr)?;
        let position = frame
            .instr_ptr()?
            .as_usize()
            .checked_sub(base.as_usize())
            .filter(|position| position % 2 == 0 && position / 2 < self.code_units)
            .ok_or_else(|| Error::InvalidData("frame instruction is outside bytecode".into()))?
            / 2;
        Ok(match position.cmp(&setup) {
            std::cmp::Ordering::Less => CellState::Before,
            std::cmp::Ordering::Equal => CellState::During,
            std::cmp::Ordering::Greater => CellState::After,
        })
    }
}

fn active_bytecode_base<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    frame: &RemoteInterpreterFrame,
    code_addr: CodeObjectAddr,
) -> Result<RemoteAddress> {
    let index = if offsets.free_threaded {
        frame.tlbc_index()?
    } else {
        0
    };
    if index == 0 {
        return crate::types::checked_remote_add(
            code_addr.as_remote(),
            offsets.code_object.co_code_adaptive.as_usize(),
        );
    }
    let index =
        usize::try_from(index).map_err(|_| Error::InvalidData("negative TLBC index".into()))?;
    let offset = offsets
        .code_object
        .co_tlbc
        .ok_or_else(|| Error::InvalidData("TLBC address unavailable".into()))?;
    let array = handle.read_ptr(crate::types::checked_remote_add(
        code_addr.as_remote(),
        offset.as_usize(),
    )?)?;
    let count = handle.read_value::<isize>(array)?;
    if count <= 0 || index >= count as usize {
        return Err(Error::InvalidData("TLBC index exceeds array".into()));
    }
    let byte_offset = index
        .checked_add(1)
        .and_then(|index| index.checked_mul(std::mem::size_of::<usize>()))
        .ok_or_else(|| Error::InvalidData("TLBC index overflow".into()))?;
    let base = handle.read_ptr(crate::types::checked_remote_add(array, byte_offset)?)?;
    if base.is_null() {
        return Err(Error::InvalidData("null TLBC bytecode".into()));
    }
    Ok(base)
}

fn parse_prefix(
    kinds: &[u8],
    code_units: usize,
    opcodes: Opcodes,
    mut read: impl FnMut(usize) -> Result<[u8; 2]>,
) -> Result<Option<CellSetup>> {
    #[derive(PartialEq, Eq)]
    enum GeneratorStart {
        Absent,
        NeedsPop,
        Complete,
    }

    let mut initializers = vec![None; kinds.len()];
    let free_count = kinds
        .iter()
        .filter(|kind| **kind & CO_FAST_FREE != 0)
        .count();
    let mut argument = 0usize;
    let mut extensions = 0;
    let mut generator = GeneratorStart::Absent;
    let mut copied = false;
    // At most three EXTENDED_ARG units per initializer, plus the fixed prefix.
    let bound = kinds
        .len()
        .saturating_mul(4)
        .saturating_add(8)
        .min(code_units);
    for index in 0..bound {
        let [opcode, byte_argument] = read(index)?;
        argument = (argument << 8) | usize::from(byte_argument);
        if opcode == opcodes.extend {
            extensions += 1;
            if extensions > 3 {
                return Ok(None);
            }
            continue;
        }
        if opcodes.resume.contains(&opcode) {
            if argument != 0
                || generator == GeneratorStart::NeedsPop
                || initializers.iter().zip(kinds).any(|(setup, kind)| {
                    kind & (CO_FAST_CELL | CO_FAST_FREE) != 0 && setup.is_none()
                })
            {
                return Ok(None);
            }
            return Ok(Some(CellSetup {
                initializers,
                code_units,
            }));
        } else if opcode == opcodes.copy
            && !copied
            && generator == GeneratorStart::Absent
            && initializers.iter().all(Option::is_none)
        {
            if argument != free_count {
                return Ok(None);
            }
            for (setup, kind) in initializers.iter_mut().zip(kinds) {
                if kind & CO_FAST_FREE != 0 {
                    *setup = Some(index);
                }
            }
            copied = true;
        } else if opcode == opcodes.make && generator == GeneratorStart::Absent {
            let Some(kind) = kinds.get(argument) else {
                return Ok(None);
            };
            if kind & CO_FAST_CELL == 0 || initializers[argument].is_some() {
                return Ok(None);
            }
            initializers[argument] = Some(index);
        } else if opcode == opcodes.generator
            && generator == GeneratorStart::Absent
            && argument == 0
            && extensions == 0
        {
            generator = GeneratorStart::NeedsPop;
        } else if opcode == opcodes.pop
            && generator == GeneratorStart::NeedsPop
            && argument == 0
            && extensions == 0
        {
            generator = GeneratorStart::Complete;
        } else {
            return Ok(None);
        }
        argument = 0;
        extensions = 0;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(minor: u32, kinds: &[u8], units: &[[u8; 2]]) -> Option<CellSetup> {
        parse_prefix(
            kinds,
            units.len(),
            Opcodes::for_minor(minor).unwrap(),
            |index| Ok(units[index]),
        )
        .unwrap()
    }

    #[test]
    fn cell_and_free_initializers_are_recorded_for_every_supported_version() {
        for minor in 13..=15 {
            let op = Opcodes::for_minor(minor).unwrap();
            let setup = parse(
                minor,
                &[CO_FAST_CELL, CO_FAST_FREE],
                &[[op.copy, 1], [op.make, 0], [op.resume[0], 0]],
            )
            .unwrap();
            assert_eq!(setup.initializers, vec![Some(1), Some(0)]);
        }
    }

    #[test]
    fn generator_prefix_and_extended_cell_indices_are_supported() {
        let mut kinds = vec![0; 257];
        kinds[256] = CO_FAST_CELL;
        let setup = parse(14, &kinds, &[[69, 1], [97, 0], [34, 0], [31, 0], [128, 0]]).unwrap();
        assert_eq!(setup.initializers[256], Some(1));
    }

    #[test]
    fn instruction_position_distinguishes_before_during_and_after_make_cell() {
        use crate::constants::SIZEOF_INTERP_FRAME;
        use chronon_process::StructOffset;
        use chronon_test_support::MockProcess;
        let mut offsets = crate::offsets::test_offsets();
        offsets.code_object.co_code_adaptive = StructOffset::new(128);
        offsets.interpreter_frame.instr_ptr = StructOffset::new(16);
        let setup = parse(
            14,
            &[CO_FAST_CELL, CO_FAST_FREE],
            &[[60, 1], [97, 0], [128, 0]],
        )
        .unwrap();
        let mock = MockProcess::new(1);
        for (instruction, expected) in [
            (0, CellState::Before),
            (1, CellState::During),
            (2, CellState::After),
        ] {
            let mut bytes = [0; SIZEOF_INTERP_FRAME];
            bytes[16..24].copy_from_slice(&(0x1000usize + 128 + instruction * 2).to_ne_bytes());
            let frame = RemoteInterpreterFrame::from_buffer(bytes, &offsets);
            assert_eq!(
                setup
                    .state(&mock, &offsets, &frame, CodeObjectAddr::new(0x1000), 0)
                    .unwrap(),
                expected
            );
        }
    }

    #[test]
    fn free_threaded_instruction_uses_the_active_bytecode_array() {
        use crate::constants::SIZEOF_INTERP_FRAME;
        use chronon_process::StructOffset;
        use chronon_test_support::MockProcess;
        let mut offsets = crate::offsets::test_offsets();
        offsets.free_threaded = true;
        offsets.code_object.co_tlbc = Some(StructOffset::new(32));
        offsets.interpreter_frame.tlbc_index = Some(StructOffset::new(8));
        offsets.interpreter_frame.instr_ptr = StructOffset::new(16);
        let mock = MockProcess::new(1);
        mock.set_memory(0x1020, &0x2000usize.to_ne_bytes());
        mock.set_memory(
            0x2000,
            &[
                2usize.to_ne_bytes(),
                0usize.to_ne_bytes(),
                0x3000usize.to_ne_bytes(),
            ]
            .concat(),
        );
        let mut bytes = [0; SIZEOF_INTERP_FRAME];
        bytes[8..12].copy_from_slice(&1i32.to_ne_bytes());
        bytes[16..24].copy_from_slice(&0x3002usize.to_ne_bytes());
        let frame = RemoteInterpreterFrame::from_buffer(bytes, &offsets);
        let setup = parse(14, &[CO_FAST_CELL], &[[97, 0], [128, 0]]).unwrap();
        assert_eq!(
            setup
                .state(&mock, &offsets, &frame, CodeObjectAddr::new(0x1000), 0)
                .unwrap(),
            CellState::After
        );
    }

    #[test]
    fn unsupported_or_incomplete_prologues_do_not_prove_initialization() {
        for units in [
            &[[97, 0]][..],
            &[[128, 0]][..],
            &[[97, 0], [97, 0], [128, 0]][..],
            &[[34, 0], [128, 0]][..],
            &[[97, 0], [34, 0], [128, 0]][..],
            &[[97, 0], [31, 0], [128, 0]][..],
            &[[97, 0], [34, 0], [31, 0], [31, 0], [128, 0]][..],
            &[[97, 0], [34, 0], [34, 0], [31, 0], [128, 0]][..],
        ] {
            assert!(parse(14, &[CO_FAST_CELL], units).is_none());
        }
    }
}

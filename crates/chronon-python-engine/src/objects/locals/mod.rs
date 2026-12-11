//! Bounded capture of local variables, independent of display layout.

mod cell_setup;
mod layout;
mod values;

use crate::objects::capture::{reserve_hash_entries, CaptureBudget, CaptureMemory};
use crate::objects::remote::{RemoteCodeObject, RemoteInterpreterFrame};
use crate::offsets::{PyDebugOffsets, PY_TAG_BITS};
use crate::preview::{
    CapturedPart, CapturedValue, MissingData, PythonString, SimpleValue, StopReason, ValueStatus,
};
use crate::{CodeObjectAddr, FrameAddr, Result};
use chronon_process::{ProcessMemory, RemoteAddress};
use rustc_hash::FxHashMap as HashMap;
use std::mem::size_of;

use values::{read_mapping_bindings, read_tuple_items, read_tuple_len, ValueCache, ValuePolicy};
pub use values::{LocalRenderMode, Variable};

const MAX_LOCALS: usize = 1024;
const CO_OPTIMIZED: u32 = 0x01;
const CO_VARARGS: u32 = 0x04;
const CO_VARKEYWORDS: u32 = 0x08;
const CO_FAST_LOCAL: u8 = 0x20;
const CO_FAST_CELL: u8 = 0x40;
const CO_FAST_FREE: u8 = 0x80;
const CO_FAST_HIDDEN: u8 = 0x10;

/// Namespace that capture identified for a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameScope {
    Locals,
    Globals,
    /// Capture stopped before it could report the namespace.
    Unknown,
}

/// Captured frame data with read-only access to its variables.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct FrameVariables {
    scope: FrameScope,
    coverage: MissingData,
    variables: Vec<Variable>,
}

impl Default for FrameVariables {
    fn default() -> Self {
        Self {
            scope: FrameScope::Locals,
            coverage: MissingData::None,
            variables: Vec::new(),
        }
    }
}

impl FrameVariables {
    #[must_use]
    pub fn variables(&self) -> &[Variable] {
        &self.variables
    }

    /// Return true only for a known global namespace. Use [`Self::scope`] to
    /// distinguish function locals from an unknown namespace.
    #[must_use]
    pub const fn is_globals_namespace(&self) -> bool {
        matches!(self.scope, FrameScope::Globals)
    }
    #[must_use]
    pub const fn scope(&self) -> FrameScope {
        self.scope
    }
    #[must_use]
    pub const fn truncated(&self) -> bool {
        self.coverage.is_some()
    }
    #[must_use]
    pub const fn coverage(&self) -> MissingData {
        self.coverage
    }
    #[must_use]
    pub const fn unavailable(reason: StopReason) -> Self {
        Self {
            coverage: MissingData::Unverified(reason),
            scope: FrameScope::Unknown,
            variables: Vec::new(),
        }
    }

    #[must_use]
    pub fn new(
        is_globals_namespace: bool,
        coverage: MissingData,
        variables: Vec<Variable>,
    ) -> Self {
        Self {
            scope: if is_globals_namespace {
                FrameScope::Globals
            } else {
                FrameScope::Locals
            },
            coverage,
            variables,
        }
    }
}

/// One capture's layout and type caches. Use the same budget throughout that
/// capture and drop this reader before starting a capture with a fresh budget.
#[derive(Default)]
pub struct LocalsReader {
    layouts: HashMap<(CodeObjectAddr, LocalRenderMode), LocalsLayout>,
    values: ValueCache,
}

struct LocalsLayout {
    arguments: usize,
    names: Vec<CapturedPart<PythonString>>,
    kinds: Vec<u8>,
    optimized: bool,
    coverage: MissingData,
    cell_setup: Option<cell_setup::CellSetup>,
}

impl LocalsReader {
    /// The caller owns one budget across every frame and thread in a dump.
    pub fn read_frame<P: ProcessMemory>(
        &mut self,
        handle: &P,
        offsets: &PyDebugOffsets,
        frame: &RemoteInterpreterFrame,
        frame_addr: FrameAddr,
        mode: LocalRenderMode,
        budget: &CaptureBudget,
    ) -> FrameVariables {
        let policy = ValuePolicy::for_mode(mode);
        budget.begin_frame(policy.frame_limits());
        let memory = CaptureMemory::new(handle, budget);
        let result = self.capture_frame(&memory, offsets, frame, frame_addr, policy, budget);
        match result {
            Ok(frame) => frame,
            Err(_) => {
                FrameVariables::unavailable(budget.take_denial().unwrap_or(StopReason::ReadError))
            }
        }
    }

    fn capture_frame<P: ProcessMemory>(
        &mut self,
        handle: &P,
        offsets: &PyDebugOffsets,
        frame: &RemoteInterpreterFrame,
        frame_addr: FrameAddr,
        policy: ValuePolicy,
        budget: &CaptureBudget,
    ) -> Result<FrameVariables> {
        let code_addr = frame.executable()?;
        let key = (code_addr, policy.render_mode);
        if !self.layouts.contains_key(&key) {
            let layout = read_locals_layout(handle, offsets, code_addr, &policy, budget)?;
            reserve_hash_entries(&mut self.layouts, 1, budget).map_err(|_| {
                crate::Error::InvalidData("locals layout cache storage exhausted".into())
            })?;
            self.layouts.insert(key, layout);
        }
        let layout = &self.layouts[&key];
        if !layout.optimized {
            return read_frame_mapping_bindings(
                handle,
                offsets,
                frame,
                &policy,
                &mut self.values,
                budget,
            );
        }
        let slots = read_localsplus_slots(handle, offsets, frame_addr, layout.names.len(), budget)?;
        reserve_storage(
            budget,
            layout.names.len().saturating_mul(size_of::<Variable>()),
        )?;
        let mut variables = Vec::with_capacity(layout.names.len());
        let mut reader = self.values.reader(handle, offsets, policy, &slots, budget);
        let mut coverage = layout.coverage;
        for (index, (name, raw)) in layout.names.iter().zip(slots.iter().copied()).enumerate() {
            let kind = layout.kinds[index];
            if raw.is_null() || kind & CO_FAST_HIDDEN != 0 {
                continue;
            }
            if kind & (CO_FAST_LOCAL | CO_FAST_CELL | CO_FAST_FREE) == 0 {
                continue;
            }
            let address = if kind & (CO_FAST_CELL | CO_FAST_FREE) != 0 {
                match layout
                    .cell_setup
                    .as_ref()
                    .ok_or_else(|| crate::Error::InvalidData("cell setup unavailable".into()))
                    .and_then(|setup| setup.state(handle, offsets, frame, code_addr, index))
                {
                    Ok(cell_setup::CellState::Before) if kind & CO_FAST_FREE == 0 => Ok(Some(raw)),
                    Ok(cell_setup::CellState::After) => {
                        values::cell_value(handle, offsets, raw, budget)
                    }
                    _ => Err(crate::Error::InvalidData(
                        "cell initialization is not proven".into(),
                    )),
                }
            } else {
                Ok(Some(raw))
            };
            let result = match address {
                Ok(None) => continue,
                Ok(Some(address)) => reader.capture(address),
                Err(_) => capture_unknown(budget),
            };
            let value = match result {
                Ok(value) => value,
                Err(reason) => {
                    coverage = MissingData::Unverified(reason);
                    break;
                }
            };
            if !budget.reserve_storage(name.value.len().saturating_mul(size_of::<u32>())) {
                coverage = MissingData::Unverified(StopReason::StorageLimit);
                break;
            }
            variables.push(Variable::new(name.clone(), value, index < layout.arguments));
        }
        Ok(FrameVariables::new(false, coverage, variables))
    }
}

fn reserve_storage(budget: &CaptureBudget, bytes: usize) -> Result<()> {
    if budget.reserve_storage(bytes) {
        Ok(())
    } else {
        Err(crate::Error::InvalidData(
            "locals exceed capture storage".into(),
        ))
    }
}

fn capture_unknown(budget: &CaptureBudget) -> std::result::Result<CapturedValue, StopReason> {
    let reason = budget.take_denial().unwrap_or(StopReason::ReadError);
    if !budget.reserve_storage(size_of::<crate::preview::ValueEntry>()) {
        return Err(StopReason::StorageLimit);
    }
    if !budget.reserve_occurrences(1) {
        return Err(StopReason::OccurrenceLimit);
    }
    Ok(CapturedValue::simple(SimpleValue::Status(
        ValueStatus::Unavailable(reason),
    )))
}

fn read_locals_layout<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    code_addr: CodeObjectAddr,
    policy: &ValuePolicy,
    budget: &CaptureBudget,
) -> Result<LocalsLayout> {
    let code = RemoteCodeObject::read(handle, code_addr, offsets)?;
    let flags = code.locals_flags()?;
    if flags & CO_OPTIMIZED == 0 {
        return Ok(LocalsLayout {
            arguments: 0,
            names: Vec::new(),
            kinds: Vec::new(),
            optimized: false,
            coverage: MissingData::None,
            cell_setup: None,
        });
    }
    let nonnegative = |value: i32| {
        usize::try_from(value)
            .map_err(|_| crate::Error::InvalidData("negative code argument count".into()))
    };
    let arguments = nonnegative(code.argcount()?)?
        .checked_add(nonnegative(code.kwonlyargcount()?)?)
        .and_then(|count| {
            count.checked_add(
                usize::from(flags & CO_VARARGS != 0) + usize::from(flags & CO_VARKEYWORDS != 0),
            )
        })
        .ok_or_else(|| crate::Error::InvalidData("code argument count overflow".into()))?;
    let names_address = code.localsplusnames()?;
    let total = if names_address.is_null() {
        0
    } else {
        read_tuple_len(handle, offsets, names_address)?
    };
    if arguments > total {
        return Err(crate::Error::InvalidData(
            "argument slots exceed local names".into(),
        ));
    }
    let count = total.min(MAX_LOCALS);
    let mut names = Vec::new();
    reserve_storage(
        budget,
        count.saturating_mul(size_of::<CapturedPart<PythonString>>()),
    )?;
    names.reserve_exact(count);
    for (index, address) in read_tuple_items(handle, offsets, names_address, count, budget)?
        .into_iter()
        .enumerate()
    {
        let name = crate::objects::unicode::read_py_unicode_preview(
            handle,
            offsets,
            address,
            policy.max_name_chars,
            budget,
        );
        let name = match name {
            Ok(name) => name,
            Err(_) => {
                reserve_storage(budget, 128)?;
                CapturedPart::partial(
                    PythonString::from(format!("local_{index}")),
                    MissingData::Unverified(StopReason::ReadError),
                )
            }
        };
        names.push(name);
    }
    let kinds = crate::objects::reading::read_py_bytes_raw(
        handle,
        offsets,
        code.localspluskinds()?,
        count,
    )?;
    if kinds.len() != count {
        return Err(crate::Error::InvalidData(
            "local kind/name count mismatch".into(),
        ));
    }
    let cell_setup = cell_setup::CellSetup::read(handle, offsets, &code, code_addr, &kinds, budget)
        .ok()
        .flatten();
    Ok(LocalsLayout {
        arguments,
        names,
        kinds,
        cell_setup,
        optimized: true,
        coverage: if total > count {
            MissingData::Unverified(StopReason::ScanLimit)
        } else {
            MissingData::None
        },
    })
}

fn read_frame_mapping_bindings<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    frame: &RemoteInterpreterFrame,
    policy: &ValuePolicy,
    state: &mut ValueCache,
    budget: &CaptureBudget,
) -> Result<FrameVariables> {
    let Some(mapping) = frame.locals_mapping(offsets)? else {
        return Ok(FrameVariables::unavailable(StopReason::InvalidData));
    };
    let (variables, coverage) =
        read_mapping_bindings(handle, offsets, mapping.addr, policy, state, budget)?;
    Ok(FrameVariables::new(mapping.is_globals, coverage, variables))
}

fn read_localsplus_slots<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    frame: FrameAddr,
    count: usize,
    budget: &CaptureBudget,
) -> Result<Vec<RemoteAddress>> {
    if count == 0 {
        return Ok(Vec::new());
    }
    let pointer_bytes = size_of::<usize>();
    reserve_storage(budget, count.saturating_mul(size_of::<RemoteAddress>()))?;
    let base = crate::types::checked_remote_add(
        frame.as_remote(),
        offsets.interpreter_frame.localsplus.as_usize(),
    )?;
    let bytes = handle.read_memory(base, count.saturating_mul(pointer_bytes))?;
    let mut slots = Vec::with_capacity(count);
    for index in 0..count {
        slots.push(
            RemoteAddress::new(crate::buffer::get_member_usize(
                &bytes,
                index * pointer_bytes,
            )?)
            .clear_low_bits(PY_TAG_BITS),
        );
    }
    Ok(slots)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::{SIZEOF_CODE_OBJ, SIZEOF_INTERP_FRAME};
    use crate::objects::capture::CaptureLimits;
    use chronon_process::StructOffset;
    use chronon_test_support::MockProcess;

    fn fixture(
        count: usize,
        flags: u32,
        positional: i32,
        keyword: i32,
    ) -> (MockProcess, PyDebugOffsets) {
        let mock = MockProcess::new(1);
        let mut offsets = crate::offsets::test_offsets();
        offsets.code_object.argcount = StructOffset::new(32);
        offsets.code_object.firstlineno = StructOffset::new(48);
        offsets.code_object.localsplusnames = StructOffset::new(64);
        offsets.code_object.localspluskinds = StructOffset::new(72);
        offsets.code_object.co_code_adaptive = StructOffset::new(128);
        offsets.tuple_object.size = crate::offsets::RemoteStructSize::from_wire(32).unwrap();
        offsets.bytes_object.size = crate::offsets::RemoteStructSize::from_wire(40).unwrap();
        offsets.unicode_object.size = crate::offsets::RemoteStructSize::from_wire(80).unwrap();
        offsets.tuple_object.ob_size = StructOffset::new(16);
        offsets.tuple_object.ob_item = StructOffset::new(24);
        offsets.bytes_object.ob_size = StructOffset::new(16);
        offsets.bytes_object.ob_sval = StructOffset::new(32);
        offsets.unicode_object.length = StructOffset::new(16);
        offsets.unicode_object.state = StructOffset::new(32);
        offsets.unicode_object.asciiobject_size = StructOffset::new(48);
        let mut code = [0; SIZEOF_CODE_OBJ];
        code[28..32].copy_from_slice(&flags.to_ne_bytes());
        code[32..36].copy_from_slice(&positional.to_ne_bytes());
        code[40..44].copy_from_slice(&keyword.to_ne_bytes());
        code[64..72].copy_from_slice(&0x2000usize.to_ne_bytes());
        code[72..80].copy_from_slice(&0x8000usize.to_ne_bytes());
        mock.set_memory(0x1000, &code);
        let mut names = vec![0; (24 + count * 8).max(offsets.tuple_object.size.as_usize())];
        names[16..24].copy_from_slice(&count.to_ne_bytes());
        for index in 0..count {
            names[24 + index * 8..32 + index * 8].copy_from_slice(&0x6000usize.to_ne_bytes());
        }
        mock.set_memory(0x2000, &names);
        let mut name = vec![0; offsets.unicode_object.size.as_usize().max(80)];
        name[16..24].copy_from_slice(&1isize.to_ne_bytes());
        name[32..36].copy_from_slice(&100u32.to_ne_bytes());
        name[48] = b'x';
        mock.set_memory(0x6000, &name);
        let mut kinds = vec![0; (32 + count).max(crate::constants::SIZEOF_BYTES_OBJ)];
        kinds[16..24].copy_from_slice(&(count as isize).to_ne_bytes());
        kinds[32..32 + count].fill(CO_FAST_LOCAL);
        mock.set_memory(0x8000, &kinds);
        (mock, offsets)
    }

    #[test]
    fn argument_boundary_includes_keyword_only_and_variadic_slots() {
        let (mock, offsets) = fixture(6, CO_OPTIMIZED | CO_VARARGS | CO_VARKEYWORDS, 1, 2);
        let budget = CaptureBudget::new(CaptureLimits::NORMAL_DUMP);
        let memory = CaptureMemory::new(&mock, &budget);
        let layout = read_locals_layout(
            &memory,
            &offsets,
            CodeObjectAddr::new(0x1000),
            &ValuePolicy::for_mode(LocalRenderMode::Normal),
            &budget,
        )
        .unwrap();
        assert!(layout.optimized);
        assert_eq!(layout.arguments, 5);
        assert_eq!(layout.names.len(), 6);
    }

    #[test]
    fn code_flags_select_scope_even_when_local_kinds_exist() {
        let (mock, offsets) = fixture(2, 0, 0, 0);
        let budget = CaptureBudget::new(CaptureLimits::NORMAL_DUMP);
        let layout = read_locals_layout(
            &mock,
            &offsets,
            CodeObjectAddr::new(0x1000),
            &ValuePolicy::for_mode(LocalRenderMode::Normal),
            &budget,
        )
        .unwrap();
        assert!(!layout.optimized);
        assert!(layout.names.is_empty());
    }

    #[test]
    fn locals_cap_does_not_claim_an_unknown_tail_contains_bound_values() {
        for count in [1023, 1024, 1025] {
            let (mock, offsets) = fixture(count, CO_OPTIMIZED, 0, 0);
            let budget = CaptureBudget::new(CaptureLimits::NORMAL_DUMP);
            let memory = CaptureMemory::new(&mock, &budget);
            let layout = read_locals_layout(
                &memory,
                &offsets,
                CodeObjectAddr::new(0x1000),
                &ValuePolicy::for_mode(LocalRenderMode::Normal),
                &budget,
            )
            .unwrap();
            assert_eq!(layout.names.len(), count.min(1024));
            assert_eq!(
                layout.coverage,
                if count > 1024 {
                    MissingData::Unverified(StopReason::ScanLimit)
                } else {
                    MissingData::None
                }
            );
        }
    }

    #[test]
    fn cell_valued_argument_is_not_unwrapped_before_make_cell() {
        use crate::preview::ValueEntry;
        let (mock, mut offsets) = fixture(2, CO_OPTIMIZED, 1, 0);
        offsets.pyobject.size = crate::offsets::RemoteStructSize::from_wire(16).unwrap();
        offsets.pyobject.ob_type = StructOffset::new(8);
        offsets.type_object.tp_name = StructOffset::new(24);
        offsets.type_object.tp_flags = StructOffset::new(40);
        offsets.type_object.tp_basicsize = Some(StructOffset::new(32));
        offsets.type_object.tp_dictoffset = Some(StructOffset::new(48));
        offsets.interpreter_frame.instr_ptr = StructOffset::new(16);
        offsets.interpreter_frame.localsplus = StructOffset::new(64);
        offsets.long_object.lv_tag = StructOffset::new(16);
        offsets.long_object.ob_digit = StructOffset::new(24);
        let mut code = mock
            .read_memory(RemoteAddress::new(0x1000), SIZEOF_CODE_OBJ)
            .unwrap();
        code[16..24].copy_from_slice(&3isize.to_ne_bytes());
        let (copy, make, resume) = match offsets.minor_version() {
            13 => (62, 94, 149),
            14 => (60, 97, 128),
            15 => (58, 96, 128),
            _ => panic!("unsupported test runtime"),
        };
        code[128..134].copy_from_slice(&[copy, 1, make, 0, resume, 0]);
        mock.set_memory(0x1000, &code);
        let mut kinds = mock
            .read_memory(
                RemoteAddress::new(0x8000),
                crate::constants::SIZEOF_BYTES_OBJ,
            )
            .unwrap();
        kinds[32] = CO_FAST_LOCAL | CO_FAST_CELL;
        kinds[33] = CO_FAST_FREE;
        mock.set_memory(0x8000, &kinds);
        for (address, name_address, name, flags) in [
            (0x9000, 0xa000usize, "cell", 0u64),
            (
                0xb000,
                0xc000,
                "int",
                crate::offsets::PY_TPFLAGS_LONG_SUBCLASS,
            ),
        ] {
            let mut ty = vec![0; 512];
            ty[24..32].copy_from_slice(&name_address.to_ne_bytes());
            ty[32..40].copy_from_slice(&24isize.to_ne_bytes());
            ty[40..48].copy_from_slice(&flags.to_ne_bytes());
            mock.set_memory(address, &ty);
            let mut bytes = vec![0; 128];
            bytes[..name.len()].copy_from_slice(name.as_bytes());
            mock.set_memory(name_address, &bytes);
        }
        let mut argument_cell = vec![0; 64];
        argument_cell[8..16].copy_from_slice(&0x9000usize.to_ne_bytes());
        argument_cell[16..24].copy_from_slice(&0xe000usize.to_ne_bytes());
        mock.set_memory(0xd000, &argument_cell);
        let mut outer_cell = argument_cell.clone();
        outer_cell[16..24].copy_from_slice(&0xd000usize.to_ne_bytes());
        mock.set_memory(0xd100, &outer_cell);
        let mut integer = vec![0; 64];
        integer[8..16].copy_from_slice(&0xb000usize.to_ne_bytes());
        integer[16..24].copy_from_slice(&8usize.to_ne_bytes());
        integer[24..28].copy_from_slice(&42u32.to_ne_bytes());
        mock.set_memory(0xe000, &integer);
        for (position, raw) in [(0, 0xd000usize), (1, 0xd000), (2, 0xd100)] {
            let mut bytes = [0; SIZEOF_INTERP_FRAME];
            bytes[offsets.interpreter_frame.executable.as_usize()
                ..offsets.interpreter_frame.executable.as_usize() + 8]
                .copy_from_slice(&0x1000usize.to_ne_bytes());
            bytes[16..24].copy_from_slice(&(0x1080usize + position * 2).to_ne_bytes());
            bytes[64..72].copy_from_slice(&raw.to_ne_bytes());
            mock.set_memory(0xf000, &bytes);
            let frame = RemoteInterpreterFrame::from_buffer(bytes, &offsets);
            let result = LocalsReader::default().read_frame(
                &mock,
                &offsets,
                &frame,
                FrameAddr::new(0xf000),
                LocalRenderMode::Normal,
                &CaptureBudget::new(CaptureLimits::NORMAL_DUMP),
            );
            assert_eq!(result.scope(), FrameScope::Locals);
            assert_eq!(result.variables.len(), 1);
            let value = result.variables()[0].value();
            match value.entry(value.root()).unwrap() {
                ValueEntry::Simple(SimpleValue::Status(ValueStatus::Unavailable(_)))
                    if position == 1 => {}
                ValueEntry::Simple(SimpleValue::Addr { type_name, addr }) if position != 1 => {
                    assert_eq!(type_name.value, b"cell");
                    assert_eq!(*addr, 0xd000);
                }
                ValueEntry::Children { type_name, .. } if position != 1 => {
                    assert_eq!(type_name.value, b"cell")
                }
                other => panic!("position {position} captured {other:?}"),
            }
        }
    }

    #[test]
    fn failed_layout_read_is_an_unavailable_frame() {
        let mock = MockProcess::new(1);
        let offsets = crate::offsets::test_offsets();
        let frame = RemoteInterpreterFrame::from_buffer([0; SIZEOF_INTERP_FRAME], &offsets);
        let result = LocalsReader::default().read_frame(
            &mock,
            &offsets,
            &frame,
            FrameAddr::new(0x2000),
            LocalRenderMode::Normal,
            &CaptureBudget::new(CaptureLimits::NORMAL_DUMP),
        );
        assert_eq!(result.scope(), FrameScope::Unknown);
        assert!(result.variables.is_empty());
        assert_eq!(
            result.coverage(),
            MissingData::Unverified(StopReason::ReadError)
        );
    }
}

use std::hash::Hash;

use crate::{Error, ErrorContext, Result};
use chronon_process::{ProcessMemory, RemoteAddress, StructOffset};
use rustc_hash::FxHashSet;

use crate::buffer::{
    get_member_i32, get_member_i64, get_member_u32, get_member_u64, get_member_usize,
    RemoteStructReadSize,
};
use crate::offsets::{GCOffsets, InterpreterStateOffsets, PyDebugOffsets};
use crate::{FrameAddr, InterpreterStateAddr, PythonRuntime, RemoteThreadState, ThreadStateAddr};

const MAX_THREADS_PER_INTERPRETER: usize = 4096;

/// A parsed `PyInterpreterState` read from a remote process.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct RemoteInterpreterState {
    /// Address from which this state was read.
    pub address: InterpreterStateAddr,
    /// CPython interpreter identifier.
    pub interpreter_id: i64,
    /// Active garbage-collection frame, or NULL when unavailable or disabled.
    pub gc_frame: FrameAddr,
    /// Whether this interpreter is currently collecting garbage.
    pub gc_collecting: bool,
    /// Whether this interpreter's GIL is locked.
    pub gil_locked: bool,
    /// Thread state recorded as the current GIL holder.
    pub gil_holder: ThreadStateAddr,
    /// Head of this interpreter's thread-state list.
    pub threads_head: ThreadStateAddr,
    /// Main thread when the runtime exports `threads_main`.
    pub main_thread: Option<ThreadStateAddr>,
    /// Next interpreter in the runtime list.
    pub next: InterpreterStateAddr,
    /// Code-object generation counter when exported by the runtime.
    pub code_object_generation: Option<u64>,
    /// Thread-local bytecode generation counter when relevant to this runtime.
    pub tlbc_generation: Option<u32>,
}

/// Cached description of the `PyInterpreterState` prefix required by Chronon.
#[derive(Clone, Copy)]
pub struct RemoteInterpreterStateReadSpec {
    read_len: usize,
    interpreter: InterpreterStateOffsets,
    gc_frame_offset: Option<StructOffset>,
    gc_collecting_offset: StructOffset,
    /// Patched 3.12 generation counter that lies beyond the bounded prefix read.
    extended_code_object_generation: Option<StructOffset>,
    read_tlbc_generation: bool,
}

impl RemoteInterpreterStateReadSpec {
    /// Build a read specification for a runtime and sampling policy.
    pub fn new(offsets: &PyDebugOffsets, runtime: PythonRuntime, gc_enabled: bool) -> Result<Self> {
        let interpreter = offsets.interpreter_state;
        let gc_frame_offset = offsets
            .gc
            .frame
            .filter(|_| gc_enabled)
            .map(|frame| combine_offsets(interpreter.gc, frame))
            .transpose()?;
        let gc_collecting_offset = combine_offsets(interpreter.gc, offsets.gc.collecting)?;
        let extended_code_object_generation = interpreter
            .code_object_generation
            .filter(|_| offsets.minor_version() == 12);
        let read_tlbc_generation = runtime.should_check_tlbc_generation(offsets);
        let read_len = required_interpreter_state_bytes(
            interpreter,
            offsets.gc,
            gc_frame_offset,
            extended_code_object_generation.is_none(),
            read_tlbc_generation,
        )?;

        Ok(Self {
            read_len,
            interpreter,
            gc_frame_offset,
            gc_collecting_offset,
            extended_code_object_generation,
            read_tlbc_generation,
        })
    }

    /// Number of remote bytes required by this specification.
    #[must_use]
    pub const fn byte_len(self) -> usize {
        self.read_len
    }

    /// Parse an interpreter-state prefix previously read with this specification.
    ///
    /// # Errors
    /// Returns an error when `buffer` is shorter than [`Self::byte_len`].
    pub fn parse(
        self,
        address: InterpreterStateAddr,
        buffer: &[u8],
    ) -> Result<RemoteInterpreterState> {
        if buffer.len() < self.read_len {
            return Err(Error::BufferBoundsError {
                offset: 0,
                size: self.read_len,
                buffer_len: buffer.len(),
                context: "PyInterpreterState read",
            });
        }

        let interpreter = self.interpreter;
        let gil_locked =
            get_member_i32(buffer, interpreter.gil_runtime_state_locked.as_usize())? != 0;
        let gil_holder = if gil_locked {
            ThreadStateAddr::new(get_member_usize(
                buffer,
                interpreter.gil_runtime_state_holder.as_usize(),
            )?)
        } else {
            ThreadStateAddr::NULL
        };

        Ok(RemoteInterpreterState {
            address,
            interpreter_id: get_member_i64(buffer, interpreter.id.as_usize())?,
            gc_frame: match self.gc_frame_offset {
                Some(offset) => FrameAddr::new(get_member_usize(buffer, offset.as_usize())?),
                None => FrameAddr::NULL,
            },
            gc_collecting: get_member_i32(buffer, self.gc_collecting_offset.as_usize())? != 0,
            gil_locked,
            gil_holder,
            threads_head: ThreadStateAddr::new(get_member_usize(
                buffer,
                interpreter.threads_head.as_usize(),
            )?),
            main_thread: interpreter
                .threads_main
                .map(|offset| get_member_usize(buffer, offset.as_usize()).map(ThreadStateAddr::new))
                .transpose()?,
            next: InterpreterStateAddr::new(get_member_usize(buffer, interpreter.next.as_usize())?),
            code_object_generation: interpreter
                .code_object_generation
                .filter(|_| self.extended_code_object_generation.is_none())
                .map(|offset| get_member_u64(buffer, offset.as_usize()))
                .transpose()?,
            tlbc_generation: self
                .read_tlbc_generation
                .then_some(interpreter.tlbc_generation)
                .flatten()
                .map(|offset| get_member_u32(buffer, offset.as_usize()))
                .transpose()?,
        })
    }

    /// Parse a snapshot and resolve a shared GIL through `ceval.gil`.
    /// The embedded GIL can belong to this interpreter even when it uses another one's GIL.
    pub fn parse_with_gil<P: ProcessMemory>(
        self,
        process: &P,
        address: InterpreterStateAddr,
        buffer: &[u8],
    ) -> Result<RemoteInterpreterState> {
        let gil = RemoteAddress::new(get_member_usize(
            buffer,
            self.interpreter.ceval_gil.as_usize(),
        )?);
        let embedded = crate::types::checked_remote_offset(
            address.as_remote(),
            self.interpreter.gil_runtime_state,
        )?;
        if gil == embedded {
            return self.parse(address, buffer);
        }
        let mut state = self.parse(address, buffer)?;
        state.gil_locked = false;
        state.gil_holder = ThreadStateAddr::NULL;
        if !gil.is_null() {
            let member = |offset: StructOffset| -> Result<RemoteAddress> {
                let relative = offset
                    .as_usize()
                    .checked_sub(self.interpreter.gil_runtime_state.as_usize())
                    .ok_or_else(|| {
                        Error::InvalidData("GIL member precedes its structure".into())
                    })?;
                crate::types::checked_remote_add(gil, relative)
            };
            let mut locked = [0; 4];
            process.read(
                member(self.interpreter.gil_runtime_state_locked)?,
                &mut locked,
            )?;
            state.gil_locked = i32::from_ne_bytes(locked) != 0;
            if state.gil_locked {
                state.gil_holder = ThreadStateAddr::new(
                    process
                        .read_ptr(member(self.interpreter.gil_runtime_state_holder)?)?
                        .as_usize(),
                );
            }
        }
        Ok(state)
    }

    /// Read and parse one interpreter state.
    ///
    /// # Errors
    /// Returns an error when the remote prefix cannot be read or parsed.
    pub fn read<P: ProcessMemory>(
        self,
        process: &P,
        address: InterpreterStateAddr,
    ) -> Result<RemoteInterpreterState> {
        let buffer = process
            .read_memory(address.as_remote(), self.read_len)
            .with_context(|| {
                format!(
                    "failed to read interpreter state at 0x{:x}",
                    address.as_usize()
                )
            })?;
        self.parse_with_gil(process, address, &buffer)
    }

    /// Address of a code-object generation counter that [`Self::parse`] leaves
    /// unread because it lies beyond the prefix (patched 3.12 only).
    ///
    /// # Errors
    /// Returns an error when the counter address overflows.
    pub fn extended_code_object_generation_address(
        self,
        address: InterpreterStateAddr,
    ) -> Result<Option<RemoteAddress>> {
        self.extended_code_object_generation
            .map(|offset| crate::types::checked_remote_offset(address.as_remote(), offset))
            .transpose()
    }

    /// Read the counter named by [`Self::extended_code_object_generation_address`].
    ///
    /// Returns `None` without reading when this runtime has no such counter.
    ///
    /// # Errors
    /// Returns an error when the counter cannot be read.
    pub fn read_extended_code_object_generation<P: ProcessMemory>(
        self,
        process: &P,
        address: InterpreterStateAddr,
    ) -> Result<Option<u64>> {
        let Some(generation_address) = self.extended_code_object_generation_address(address)?
        else {
            return Ok(None);
        };
        process
            .read_u64(generation_address)
            .map(Some)
            .with_context(|| {
                format!(
                    "failed to read the Python 3.12 code-object generation counter from interpreter at 0x{:x}",
                    address.as_usize()
                )
            })
    }
}

fn required_interpreter_state_bytes(
    interpreter: InterpreterStateOffsets,
    gc: GCOffsets,
    gc_frame_offset: Option<StructOffset>,
    read_code_object_generation: bool,
    read_tlbc_generation: bool,
) -> Result<usize> {
    let interpreter_size = interpreter.size.as_usize();
    let mut read_size = RemoteStructReadSize::new(Some(interpreter.size), interpreter_size);
    read_size
        .include::<i64>(interpreter.id)
        .include::<usize>(interpreter.ceval_gil)
        .include::<i32>(interpreter.gil_runtime_state_locked)
        .include::<usize>(interpreter.gil_runtime_state_holder)
        .include::<usize>(interpreter.threads_head)
        .include_optional_offset::<usize>(interpreter.threads_main)
        .include::<usize>(interpreter.next);
    if read_code_object_generation {
        read_size.include_optional_offset::<u64>(interpreter.code_object_generation);
    }
    if read_tlbc_generation {
        read_size.include_optional_offset::<u32>(interpreter.tlbc_generation);
    }
    if let Some(offset) = gc_frame_offset {
        read_size.include::<usize>(offset);
    }
    read_size.include::<i32>(combine_offsets(interpreter.gc, gc.collecting)?);
    read_size.finish()
}

fn combine_offsets(base: StructOffset, nested: StructOffset) -> Result<StructOffset> {
    base.as_usize()
        .checked_add(nested.as_usize())
        .map(StructOffset::new)
        .ok_or(Error::IntegerOverflow("nested structure offset"))
}

/// Read the head of `_PyRuntime`'s interpreter list.
///
/// # Errors
/// Returns an error when the remote pointer cannot be read.
pub fn read_interpreters_head<P: ProcessMemory>(
    process: &P,
    runtime_address: RemoteAddress,
    offsets: &PyDebugOffsets,
) -> Result<InterpreterStateAddr> {
    let head_address = crate::types::checked_remote_add(
        runtime_address,
        offsets.runtime_state.interpreters_head.as_usize(),
    )?;
    process
        .read_ptr(head_address)
        .map(|address| InterpreterStateAddr::new(address.as_usize()))
        .with_context(|| {
            format!(
                "failed to read interpreter state address at runtime 0x{:x}",
                runtime_address.as_usize()
            )
        })
}

/// Find interpreter ID zero without reading other interpreters' thread or GC state.
pub fn find_main_interpreter<P: ProcessMemory>(
    process: &P,
    head: InterpreterStateAddr,
    offsets: &PyDebugOffsets,
) -> Result<InterpreterStateAddr> {
    let mut walk = InterpreterStateWalk::default();
    let mut next = head;
    while let Some(address) = walk
        .visit(next)
        .map_err(|error| linked_list_error("interpreter", error))?
    {
        let id_address =
            crate::types::checked_remote_offset(address.as_remote(), offsets.interpreter_state.id)?;
        let mut id = [0; 8];
        process.read(id_address, &mut id)?;
        if i64::from_ne_bytes(id) == 0 {
            return Ok(address);
        }
        next = InterpreterStateAddr::new(
            process
                .read_ptr(crate::types::checked_remote_offset(
                    address.as_remote(),
                    offsets.interpreter_state.next,
                )?)?
                .as_usize(),
        );
    }
    Err(Error::NotPython(
        "main interpreter is not present in the runtime list".into(),
    ))
}

/// Failure while validating a bounded CPython linked-list traversal.
#[derive(Debug, thiserror::Error)]
pub enum LinkedListWalkError {
    /// An address appeared more than once in the same traversal.
    #[error("cycle at {address}")]
    Cycle { address: RemoteAddress },
    /// The list exceeded its structural safety limit.
    #[error("more than {limit} entries")]
    LimitExceeded { limit: usize },
}

/// Cycle and length guard for a typed CPython linked list.
pub struct LinkedListWalk<A> {
    seen: FxHashSet<A>,
    limit: Option<usize>,
}

impl<A: Copy + Eq + Hash + Into<RemoteAddress>> LinkedListWalk<A> {
    fn new(limit: Option<usize>) -> Self {
        Self {
            seen: FxHashSet::default(),
            limit,
        }
    }

    /// Clear the traversal while retaining its allocated storage.
    pub fn reset(&mut self) {
        self.seen.clear();
    }

    /// Validate the next address and return it, or `None` at the list terminator.
    pub fn visit(&mut self, address: A) -> std::result::Result<Option<A>, LinkedListWalkError> {
        let remote = address.into();
        if remote.is_null() {
            return Ok(None);
        }
        if !self.seen.insert(address) {
            return Err(LinkedListWalkError::Cycle { address: remote });
        }
        if let Some(limit) = self.limit {
            if self.seen.len() > limit {
                return Err(LinkedListWalkError::LimitExceeded { limit });
            }
        }
        Ok(Some(address))
    }
}

/// Cycle guard for the CPython interpreter-state list.
pub type InterpreterStateWalk = LinkedListWalk<InterpreterStateAddr>;

impl Default for InterpreterStateWalk {
    fn default() -> Self {
        Self::new(Some(4096))
    }
}

/// Cycle and length guard for a CPython thread-state list.
pub type ThreadStateWalk = LinkedListWalk<ThreadStateAddr>;

impl Default for ThreadStateWalk {
    fn default() -> Self {
        Self::new(Some(MAX_THREADS_PER_INTERPRETER))
    }
}

/// Clear frame-cache markers through cycle-checked interpreter and bounded thread walks.
///
/// # Errors
/// Returns an error for remote reads or writes, cycles, or excessive list length.
pub fn clear_last_profiled_frames<P: ProcessMemory>(
    process: &P,
    first: InterpreterStateAddr,
    offsets: &PyDebugOffsets,
) -> Result<()> {
    if offsets.thread_state.last_profiled_frame.is_none() {
        return Ok(());
    }
    let read_spec = RemoteInterpreterStateReadSpec::new(
        offsets,
        PythonRuntime::from_debug_offsets(offsets),
        false,
    )?;
    let mut interpreters = InterpreterStateWalk::default();
    let mut next_interpreter = first;
    while let Some(interpreter_addr) = interpreters
        .visit(next_interpreter)
        .map_err(|error| linked_list_error("interpreter", error))?
    {
        let interpreter = read_spec.read(process, interpreter_addr)?;
        next_interpreter = interpreter.next;
        let mut threads = ThreadStateWalk::default();
        let mut next_thread = interpreter.threads_head;
        while let Some(thread_addr) = threads
            .visit(next_thread)
            .map_err(|error| linked_list_error("thread", error))?
        {
            let thread = RemoteThreadState::read(process, thread_addr, offsets)?;
            next_thread = thread.next()?;
            // A changing or corrupt remote list can expose a thread owned by a
            // different interpreter. Do not write through that stale link.
            if thread.interp()? == interpreter_addr {
                thread.clear_last_profiled_frame(process, thread_addr)?;
            }
        }
    }
    Ok(())
}

fn linked_list_error(kind: &str, error: LinkedListWalkError) -> Error {
    Error::InvalidData(format!("corrupted CPython {kind} list: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gil_resolution_uses_the_selected_gil() -> Result<()> {
        let mut offsets = crate::offsets::test_offsets();
        offsets.interpreter_state.size = crate::offsets::RemoteStructSize::from_wire(128)
            .expect("nonzero interpreter-state test size");
        offsets.interpreter_state.ceval_gil = StructOffset::new(24);
        offsets.interpreter_state.gil_runtime_state = StructOffset::new(64);
        offsets.interpreter_state.gil_runtime_state_locked = StructOffset::new(64);
        offsets.interpreter_state.gil_runtime_state_holder = StructOffset::new(72);
        let spec = RemoteInterpreterStateReadSpec::new(&offsets, PythonRuntime::Gil, false)?;
        let address = InterpreterStateAddr::new(0x1000);
        let mock = chronon_test_support::MockProcess::new(1);
        let mut buffer = vec![0; spec.byte_len()];
        buffer[64..68].copy_from_slice(&1_i32.to_ne_bytes());
        buffer[72..80].copy_from_slice(&0x2000_usize.to_ne_bytes());

        // The embedded GIL needs no remote reads: the mock has no memory yet.
        buffer[24..32].copy_from_slice(&0x1040_usize.to_ne_bytes());
        let state = spec.parse_with_gil(&mock, address, &buffer)?;
        assert!(state.gil_locked);
        assert_eq!(state.gil_holder, ThreadStateAddr::new(0x2000));

        buffer[24..32].copy_from_slice(&0x9000_usize.to_ne_bytes());
        mock.set_value(0x9000, 1_i32);
        mock.set_value(0x9008, 0x3000_usize);
        let state = spec.parse_with_gil(&mock, address, &buffer)?;
        assert!(state.gil_locked);
        assert_eq!(state.gil_holder, ThreadStateAddr::new(0x3000));

        mock.set_value(0x9000, 0_i32);
        let state = spec.parse_with_gil(&mock, address, &buffer)?;
        assert!(!state.gil_locked);
        assert_eq!(state.gil_holder, ThreadStateAddr::NULL);

        buffer[24..32].fill(0);
        let state = spec.parse_with_gil(&mock, address, &buffer)?;
        assert!(!state.gil_locked);
        assert_eq!(state.gil_holder, ThreadStateAddr::NULL);
        Ok(())
    }

    #[test]
    fn interpreter_read_spec_rejects_short_buffers() -> Result<()> {
        let mut offsets = crate::offsets::test_offsets();
        offsets.interpreter_state.size = crate::offsets::RemoteStructSize::from_wire(128)
            .expect("nonzero interpreter-state test size");
        offsets.interpreter_state.next = chronon_process::StructOffset::new(64);
        let spec = RemoteInterpreterStateReadSpec::new(&offsets, PythonRuntime::Gil, false)?;

        assert!(matches!(
            spec.parse(InterpreterStateAddr::new(0x1000), &[0; 64]),
            Err(Error::BufferBoundsError { .. })
        ));
        Ok(())
    }

    #[test]
    fn free_threaded_interpreter_read_spec_uses_exported_structure_size() -> Result<()> {
        let mut offsets = crate::offsets::test_offsets();
        offsets.interpreter_state.size = crate::offsets::RemoteStructSize::from_wire(246_720)
            .expect("nonzero interpreter-state test size");
        offsets.interpreter_state.tlbc_generation =
            Some(chronon_process::StructOffset::new(17_628));
        let spec =
            RemoteInterpreterStateReadSpec::new(&offsets, PythonRuntime::FreeThreaded, false)?;

        assert_eq!(spec.byte_len(), 17_632);

        let mut buffer = vec![0; spec.byte_len()];
        buffer[17_628..17_632].copy_from_slice(&42_u32.to_ne_bytes());
        let state = spec.parse(InterpreterStateAddr::new(0x1000), &buffer)?;
        assert_eq!(state.tlbc_generation, Some(42));

        offsets.interpreter_state.size = crate::offsets::RemoteStructSize::from_wire(17_631)
            .expect("nonzero short interpreter-state test size");
        assert!(matches!(
            RemoteInterpreterStateReadSpec::new(&offsets, PythonRuntime::FreeThreaded, false),
            Err(Error::BufferBoundsError { .. })
        ));
        Ok(())
    }

    #[test]
    fn patched_312_read_spec_excludes_extended_generation_offset() -> Result<()> {
        let mut offsets = crate::offsets::test_offsets();
        offsets.version = crate::offsets::PyVersion::new(3, 12);
        offsets.interpreter_state.size = crate::offsets::RemoteStructSize::from_wire(0x20_000)
            .expect("nonzero interpreter-state test size");
        offsets.interpreter_state.code_object_generation =
            Some(chronon_process::StructOffset::new(0x10_000));

        let spec = RemoteInterpreterStateReadSpec::new(&offsets, PythonRuntime::Gil, false)?;

        assert!(spec.byte_len() < 0x10_000);
        let state = spec.parse(
            InterpreterStateAddr::new(0x1_000),
            &vec![0; spec.byte_len()],
        )?;
        assert_eq!(state.code_object_generation, None);

        let mock = chronon_test_support::MockProcess::new(1);
        let interpreter = InterpreterStateAddr::new(0x1_000);
        mock.set_value(interpreter.as_usize() + 0x10_000, 73_u64);
        assert_eq!(
            spec.extended_code_object_generation_address(interpreter)?,
            Some(RemoteAddress::new(0x11_000))
        );
        assert_eq!(
            spec.read_extended_code_object_generation(&mock, interpreter)?,
            Some(73)
        );

        // Later runtimes read the counter as part of the prefix.
        offsets.version = crate::offsets::PyVersion::new(3, 13);
        let spec = RemoteInterpreterStateReadSpec::new(&offsets, PythonRuntime::Gil, false)?;
        assert_eq!(
            spec.extended_code_object_generation_address(interpreter)?,
            None
        );
        assert_eq!(
            spec.read_extended_code_object_generation(&mock, interpreter)?,
            None
        );
        let mut buffer = vec![0; spec.byte_len()];
        buffer[0x10_000..0x10_008].copy_from_slice(&73_u64.to_ne_bytes());
        let state = spec.parse(interpreter, &buffer)?;
        assert_eq!(state.code_object_generation, Some(73));
        Ok(())
    }

    #[test]
    fn linked_list_walk_rejects_non_adjacent_cycles() {
        let mut walk = ThreadStateWalk::default();
        assert_eq!(
            walk.visit(ThreadStateAddr::new(0x1000)).unwrap(),
            Some(ThreadStateAddr::new(0x1000))
        );
        assert_eq!(
            walk.visit(ThreadStateAddr::new(0x2000)).unwrap(),
            Some(ThreadStateAddr::new(0x2000))
        );
        assert!(matches!(
            walk.visit(ThreadStateAddr::new(0x1000)),
            Err(LinkedListWalkError::Cycle { address })
                if address == RemoteAddress::new(0x1000)
        ));
    }

    #[test]
    fn linked_list_walk_reset_reuses_storage() {
        let mut walk = ThreadStateWalk::default();
        for address in 1..=64 {
            walk.visit(ThreadStateAddr::new(address)).unwrap();
        }
        let capacity = walk.seen.capacity();

        walk.reset();

        assert!(walk.seen.is_empty());
        assert_eq!(walk.seen.capacity(), capacity);
        assert_eq!(
            walk.visit(ThreadStateAddr::new(1)).unwrap(),
            Some(ThreadStateAddr::new(1))
        );
    }

    #[test]
    fn interpreter_walk_has_no_process_policy_limit() -> std::result::Result<(), LinkedListWalkError>
    {
        let mut walk = InterpreterStateWalk::default();
        for address in 1..=128 {
            assert_eq!(
                walk.visit(InterpreterStateAddr::new(address))?,
                Some(InterpreterStateAddr::new(address))
            );
        }
        Ok(())
    }
}

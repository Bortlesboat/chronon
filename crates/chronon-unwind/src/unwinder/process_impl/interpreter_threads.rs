//! Join interpreter segments before capturing or accounting for an OS thread.

use chronon_native_engine::ThreadCapture;
use chronon_process::{state::CpuState, NativeThreadId, Process};
use chronon_python_engine::{
    InterpreterStateAddr, InterpreterStateWalk, ThreadStateAddr, ThreadStateWalk,
};
use rustc_hash::FxHashMap;

use super::{
    thread_sample_context, threads, CaptureOptions, Initialized, InterpreterRead,
    OwnedThreadSample, RemoteUnwinder, ThreadSampleEvent,
};
use crate::{Error, FrameInfo, FrameList, Result, ThreadInfo, ThreadSelection, ThreadStatus};

struct ThreadState {
    interpreter: InterpreterStateAddr,
    interpreter_id: i64,
    address: ThreadStateAddr,
}

struct ThreadGroup {
    id: NativeThreadId,
    states: Vec<ThreadState>,
    has_active_state: bool,
}

impl<C: ThreadCapture> RemoteUnwinder<Process, C, Initialized> {
    pub(super) fn capture_all_interpreters(
        &mut self,
        options: CaptureOptions,
        sink: &mut impl FnMut(ThreadSampleEvent) -> Result<()>,
    ) -> Result<()> {
        let mut walk = std::mem::take(&mut self.state.interpreter_walk);
        walk.reset();
        self.state.seen_interpreters.clear();
        let result = (|| {
            let head = chronon_python_engine::read_interpreters_head(
                &self.state.handle,
                self.state.runtime_start_address,
                &self.state.debug_offsets,
            )?;
            if let Some(address) =
                walk.visit(head)
                    .map_err(|source| Error::InvalidPythonStructure {
                        structure: "Python interpreter list",
                        source: Box::new(source),
                    })?
            {
                self.state.seen_interpreters.insert(address);
                let mut read = self.read_interpreter_for_sample(address)?;
                if read.state.next.is_null() {
                    self.capture_single_interpreter(&mut read, options, sink)?;
                } else {
                    self.capture_interpreter_threads(read, &mut walk, options, sink)?;
                }
            }
            self.state
                .caches
                .prune_interpreters(&self.state.seen_interpreters);
            Ok(())
        })();
        self.state.interpreter_walk = walk;
        result
    }

    fn capture_interpreter_threads(
        &mut self,
        read: InterpreterRead,
        walk: &mut InterpreterStateWalk,
        options: CaptureOptions,
        sink: &mut impl FnMut(ThreadSampleEvent) -> Result<()>,
    ) -> Result<()> {
        let groups = self.discover_thread_groups(read, walk, sink)?;
        let main_tid = if self.state.tstate_addr.is_null() {
            None
        } else {
            self.get_thread_id_for_tstate(self.state.tstate_addr)?
        };
        for group in groups {
            let selected = match self.state.thread_selection {
                ThreadSelection::AllThreads => true,
                ThreadSelection::MainThread => main_tid == Some(group.id),
                ThreadSelection::OnlyActive => group.has_active_state,
            };
            if !selected {
                self.state.seen_threads.insert(group.id);
                continue;
            }
            let mut interpreter_id = group.states[0].interpreter_id;
            let outcome =
                self.capture_thread(group.states[0].address, options, |unwinder, cpu, skip| {
                    let segment = unwinder.read_thread_group(&group, cpu, skip, options)?;
                    let traversed_thread_id = segment.as_ref().map(|(_, thread)| thread.thread_id);
                    let thread_info = segment
                        .map(|(owner, thread)| {
                            interpreter_id = owner;
                            thread
                        })
                        .filter(|thread| !unwinder.state.should_skip_python_thread(thread.status));
                    Ok(threads::ThreadUnwindResult {
                        thread_info,
                        traversed_thread_id,
                        next_tstate: ThreadStateAddr::NULL,
                    })
                })?;
            if let Some(thread_id) = outcome.python.traversed_thread_id {
                self.state.seen_threads.insert(thread_id);
            }
            if let Some(thread_info) = outcome.python.thread_info {
                sink(ThreadSampleEvent::Thread(OwnedThreadSample {
                    interpreter_id: Some(interpreter_id),
                    thread_info,
                    observed_uninterruptible: outcome.observed_uninterruptible,
                    stop_state: outcome.stop_state,
                    raw_native: outcome.raw_native,
                }))?;
            }
        }
        Ok(())
    }

    fn discover_thread_groups(
        &mut self,
        mut read: InterpreterRead,
        walk: &mut InterpreterStateWalk,
        sink: &mut impl FnMut(ThreadSampleEvent) -> Result<()>,
    ) -> Result<Vec<ThreadGroup>> {
        let mut groups: Vec<ThreadGroup> = Vec::new();
        let mut by_tid = FxHashMap::default();
        loop {
            let interpreter = read.state;
            self.state.seen_interpreters.insert(interpreter.address);
            sink(ThreadSampleEvent::BeginInterpreter(
                interpreter.interpreter_id,
            ))?;
            let mut threads = ThreadStateWalk::default();
            let mut next = interpreter.threads_head;
            while let Some(address) = threads
                .visit(next)
                .map_err(|error| self.thread_list_error(error))?
            {
                let state = self
                    .state
                    .thread_state_read_spec
                    .read(&self.state.handle, address)?;
                next = state.next()?;
                if state.interp()? != interpreter.address {
                    return Err(Error::InvalidData(
                        "thread changed interpreter during discovery".into(),
                    ));
                }
                let Some(id) = state.native_thread_id()? else {
                    continue;
                };
                let index = *by_tid.entry(id).or_insert_with(|| {
                    groups.push(ThreadGroup {
                        id,
                        states: Vec::new(),
                        has_active_state: false,
                    });
                    groups.len() - 1
                });
                groups[index].states.push(ThreadState {
                    interpreter: interpreter.address,
                    interpreter_id: interpreter.interpreter_id,
                    address,
                });
                if self.state.thread_selection == ThreadSelection::OnlyActive {
                    groups[index].has_active_state |= self.state.runtime.thread_has_gil(
                        &state,
                        address,
                        interpreter.gil_holder,
                    )?;
                }
            }
            let Some(next) =
                walk.visit(interpreter.next)
                    .map_err(|source| Error::InvalidPythonStructure {
                        structure: "Python interpreter list",
                        source: Box::new(source),
                    })?
            else {
                break;
            };
            read = self.read_interpreter_for_sample(next)?;
        }

        Ok(groups)
    }

    fn read_thread_group(
        &mut self,
        group: &ThreadGroup,
        cpu: Option<CpuState>,
        skip: bool,
        options: CaptureOptions,
    ) -> Result<Option<(i64, ThreadInfo)>> {
        let mut segments = Vec::new();
        for candidate in &group.states {
            let read = self.read_interpreter_for_sample(candidate.interpreter)?;
            if read.state.interpreter_id != candidate.interpreter_id {
                return Ok(None);
            }
            self.update_caches_from_interpreter(read.state);
            let mut context = thread_sample_context(read.state, candidate.address);
            context.filter_thread = false;
            context.track_entry_frames = true;
            let result = threads::unwind_stack_for_thread(
                &mut self.state,
                context,
                cpu,
                None,
                options.collect_locals,
                skip,
            )?;
            if result.traversed_thread_id != Some(group.id) {
                // A retired or reused state invalidates this group's snapshot,
                // but other OS threads can still contribute to the sample.
                return Ok(None);
            }
            if let Some(thread) = result.thread_info {
                segments.push((candidate.interpreter_id, thread));
            }
        }
        combine_segments(segments)
    }
}

/// Entry shims are on the C stack. Increasing addresses order segments from
/// innermost to outermost on the architectures supported by the native merger.
fn combine_segments(mut segments: Vec<(i64, ThreadInfo)>) -> Result<Option<(i64, ThreadInfo)>> {
    let incomplete_reason = segments
        .iter()
        .find_map(|(_, thread)| thread.incomplete_reason);
    let status = segments
        .iter()
        .fold(ThreadStatus::empty(), |status, (_, thread)| {
            status | thread.status
        });
    let has_frames = segments.iter().any(|(_, thread)| !thread.stack.is_empty());
    if has_frames {
        segments.retain(|(_, thread)| !thread.stack.is_empty());
    }
    if segments.len() > 1 && has_frames {
        let anchor = |thread: &ThreadInfo| {
            thread
                .stack
                .iter()
                .find_map(|frame| frame.entry_frame.address())
                .map(|address| address.as_usize())
        };
        if segments.iter().any(|(_, thread)| anchor(thread).is_none()) {
            return Err(Error::InvalidData(
                "cannot order interpreter stacks without entry-frame addresses".into(),
            ));
        }
        segments.sort_by_key(|(_, thread)| anchor(thread));
        let mut previous = None;
        for (_, thread) in &segments {
            for address in thread
                .stack
                .iter()
                .filter_map(|frame| frame.entry_frame.address())
            {
                if previous.is_some_and(|previous| address.as_usize() <= previous) {
                    return Err(Error::InvalidData(
                        "interpreter stack entry addresses overlap".into(),
                    ));
                }
                previous = Some(address.as_usize());
            }
        }
    }
    let multiple = segments.len() > 1;
    let mut segments = segments.into_iter();
    let Some((owner, mut result)) = segments.next() else {
        return Ok(None);
    };
    result.status = status;
    if multiple && has_frames {
        let mut frames = std::mem::take(&mut result.stack).into_vec();
        frames.push(FrameInfo::synthetic(&format!("<interpreter {owner}>")));
        for (interpreter, mut thread) in segments {
            frames.extend(thread.stack.into_vec());
            frames.push(FrameInfo::synthetic(&format!(
                "<interpreter {interpreter}>"
            )));
            result.incomplete_reason = result.incomplete_reason.or(thread.incomplete_reason);
            if let (Some(locals), Some(more)) = (
                &mut result.python_frame_locals,
                thread.python_frame_locals.take(),
            ) {
                locals.extend(more);
            }
        }
        result.stack = FrameList::owned(frames);
    }
    result.incomplete_reason = result.incomplete_reason.or(incomplete_reason);
    Ok(Some((owner, result)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronon_python_engine::{EntryFrameState, FrameAddr};

    fn segment(id: i64, anchors: &[usize]) -> (i64, ThreadInfo) {
        let frames = anchors
            .iter()
            .map(|address| {
                let mut frame = FrameInfo::synthetic(&format!("worker_{id}"));
                if *address != 0 {
                    frame.entry_frame = EntryFrameState::complete(FrameAddr::new(*address));
                }
                frame
            })
            .collect();
        (
            id,
            ThreadInfo {
                thread_id: NativeThreadId::try_from(1u64).unwrap(),
                status: ThreadStatus::empty(),
                stack: FrameList::owned(frames),
                incomplete_reason: None,
                python_frame_locals: None,
                #[cfg(target_os = "linux")]
                syscall: None,
            },
        )
    }

    #[test]
    fn stack_addresses_determine_order_and_status_is_combined() {
        let mut inner = segment(2, &[0x1000]);
        inner.1.status = ThreadStatus::HAS_GIL;
        let mut outer = segment(0, &[0x2000]);
        outer.1.status = ThreadStatus::ON_CPU;
        let (owner, thread) = combine_segments(vec![outer, inner]).unwrap().unwrap();
        assert_eq!(owner, 2);
        assert_eq!(thread.status, ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU);
        let names: Vec<_> = thread
            .stack
            .iter()
            .map(|frame| frame.func_name.as_ref())
            .collect();
        assert_eq!(
            names,
            ["worker_2", "<interpreter 2>", "worker_0", "<interpreter 0>"]
        );
    }

    #[test]
    fn no_segments_produces_no_sample() {
        assert!(combine_segments(Vec::new()).unwrap().is_none());
    }

    #[test]
    fn empty_segments_keep_status_and_the_first_representative() {
        let mut first = segment(1, &[]);
        first.1.status = ThreadStatus::HAS_GIL;
        let mut second = segment(2, &[]);
        second.1.status = ThreadStatus::ON_CPU;
        let (owner, thread) = combine_segments(vec![first, second]).unwrap().unwrap();
        assert_eq!(owner, 1);
        assert!(thread.stack.is_empty());
        assert_eq!(thread.status, ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU);
    }

    #[test]
    fn empty_segments_contribute_status_without_boundary_frames() {
        let mut empty = segment(1, &[]);
        empty.1.status = ThreadStatus::HAS_GIL;
        let populated = segment(2, &[0x1000]);
        let (owner, thread) = combine_segments(vec![empty, populated]).unwrap().unwrap();
        assert_eq!(owner, 2);
        assert_eq!(thread.status, ThreadStatus::HAS_GIL);
        assert_eq!(thread.stack.len(), 1);
    }

    #[test]
    fn ambiguous_stack_order_is_rejected() {
        for anchors in [vec![0], vec![0x1000], vec![0x1800], vec![0x4000, 0x3000]] {
            let result =
                combine_segments(vec![segment(0, &[0x1000, 0x2000]), segment(1, &anchors)]);
            assert!(matches!(result, Err(Error::InvalidData(_))));
        }
    }

    #[test]
    fn empty_segments_preserve_incomplete_reasons() {
        let reason = crate::IncompleteFrameWalkReason {
            expected_base: 0x4000,
            actual: 0,
        };
        for anchors in [vec![], vec![0x1000]] {
            let complete = segment(1, &anchors);
            let mut incomplete = segment(2, &[]);
            incomplete.1.incomplete_reason = Some(reason);
            let (_, thread) = combine_segments(vec![complete, incomplete])
                .unwrap()
                .unwrap();
            assert_eq!(thread.incomplete_reason, Some(reason));
        }
    }

    #[cfg(target_os = "linux")]
    struct GroupFixture {
        unwinder: crate::InitializedPythonUnwinder,
        interpreter: Vec<u8>,
        state: Vec<u8>,
    }

    #[cfg(target_os = "linux")]
    impl GroupFixture {
        fn new() -> Self {
            let offsets =
                chronon_python_engine::offsets::test_support::interpreter_thread_debug_offsets();
            let mut interpreter = vec![0u8; 1024];
            let mut state = vec![0u8; 1024];
            interpreter[8..16].copy_from_slice(&1i64.to_ne_bytes());
            interpreter[16..24].copy_from_slice(&(state.as_ptr() as usize).to_ne_bytes());
            state[16..24].copy_from_slice(&(interpreter.as_ptr() as usize).to_ne_bytes());
            state[24..32].copy_from_slice(&43usize.to_ne_bytes());
            let process = Process::Linux(
                chronon_process::LinuxProcess::new(std::process::id() as i32).unwrap(),
            );
            let unwinder = RemoteUnwinder::new_for_test(process, offsets)
                .unwrap()
                .into_initialized();
            Self {
                unwinder,
                interpreter,
                state,
            }
        }

        fn read(&mut self) -> InterpreterRead {
            self.unwinder
                .read_interpreter_for_sample(InterpreterStateAddr::new(
                    self.interpreter.as_ptr() as usize
                ))
                .unwrap()
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn missing_main_thread_id_does_not_select_other_threads() {
        let mut fixture = GroupFixture::new();
        let mut main = vec![0u8; 1024];
        main[8..12].copy_from_slice(&(1u32 << 2).to_ne_bytes());
        main[24..32].copy_from_slice(&42usize.to_ne_bytes());
        fixture.unwinder.state.tstate_addr = ThreadStateAddr::new(main.as_ptr() as usize);
        fixture.unwinder.state.thread_selection = ThreadSelection::MainThread;
        let read = fixture.read();
        let mut emitted = 0;
        fixture
            .unwinder
            .capture_interpreter_threads(
                read,
                &mut InterpreterStateWalk::default(),
                CaptureOptions::default(),
                &mut |event| {
                    if matches!(event, ThreadSampleEvent::Thread(_)) {
                        emitted += 1;
                    }
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(emitted, 0);
        assert!(fixture
            .unwinder
            .state
            .seen_threads
            .contains(&NativeThreadId::try_from(43u64).unwrap()));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn invalidated_groups_allow_native_fallback_but_filtered_groups_do_not() {
        for invalidated in [false, true] {
            let mut fixture = GroupFixture::new();
            fixture.unwinder.state.profiling_config.mode = crate::ProfilingMode::Exception;
            fixture
                .unwinder
                .state
                .profiling_config
                .skip_non_matching_threads = true;
            let read = fixture.read();
            fixture
                .unwinder
                .capture_interpreter_threads(
                    read,
                    &mut InterpreterStateWalk::default(),
                    CaptureOptions::default(),
                    &mut |event| {
                        assert!(matches!(event, ThreadSampleEvent::BeginInterpreter(_)));
                        if invalidated {
                            // Discovery already read the identity; capture must revalidate it.
                            fixture.interpreter[8..16].copy_from_slice(&2i64.to_ne_bytes());
                        }
                        Ok(())
                    },
                )
                .unwrap();
            assert_eq!(
                fixture
                    .unwinder
                    .state
                    .seen_threads
                    .contains(&NativeThreadId::try_from(43u64).unwrap()),
                !invalidated,
            );
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn stale_groups_are_skipped_after_discovery() {
        for mutation in 0..4 {
            let mut fixture = GroupFixture::new();
            let read = fixture.read();
            let groups = fixture
                .unwinder
                .discover_thread_groups(read, &mut InterpreterStateWalk::default(), &mut |_| Ok(()))
                .unwrap();
            assert_eq!(groups.len(), 1);
            match mutation {
                0 => fixture.state[8..12].copy_from_slice(&(1u32 << 2).to_ne_bytes()),
                1 => fixture.state[16..24].fill(0),
                2 => fixture.state[24..32].copy_from_slice(&44usize.to_ne_bytes()),
                _ => fixture.interpreter[8..16].copy_from_slice(&2i64.to_ne_bytes()),
            }
            assert!(fixture
                .unwinder
                .read_thread_group(&groups[0], None, true, CaptureOptions::default())
                .unwrap()
                .is_none());
        }
    }
}

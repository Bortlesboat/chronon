//! Join interpreter segments before capturing or accounting for an OS thread.

use chronon_native_engine::ThreadCapture;
use chronon_process::{state::CpuState, NativeThreadId, Process};
use chronon_python_engine::{
    InterpreterStateAddr, InterpreterStateWalk, ThreadStateAddr, ThreadStateWalk,
};
use rustc_hash::{FxHashMap, FxHashSet};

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

/// Capacity retained between samples; identities are rediscovered every time.
#[derive(Default)]
pub(crate) struct InterpreterScratch {
    groups: Vec<ThreadGroup>,
    by_tid: FxHashMap<NativeThreadId, usize>,
    live_ids: FxHashSet<i64>,
    threads: ThreadStateWalk,
    segments: Vec<(i64, ThreadInfo)>,
    markers: FxHashMap<i64, FrameInfo>,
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
                    self.state.interpreter_threads = None;
                    self.capture_single_interpreter(&mut read, options, sink)?;
                } else {
                    self.capture_interpreter_threads(read, &mut walk, options, sink)?;
                }
            } else {
                self.state.interpreter_threads = None;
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
        let mut scratch = self.state.interpreter_threads.take().unwrap_or_default();
        let result = self.capture_interpreter_groups(read, walk, options, sink, &mut scratch);
        scratch.segments.clear();
        self.state.interpreter_threads = Some(scratch);
        result
    }

    fn capture_interpreter_groups(
        &mut self,
        read: InterpreterRead,
        walk: &mut InterpreterStateWalk,
        options: CaptureOptions,
        sink: &mut impl FnMut(ThreadSampleEvent) -> Result<()>,
        scratch: &mut InterpreterScratch,
    ) -> Result<()> {
        self.discover_thread_groups(read, walk, sink, scratch)?;
        scratch
            .markers
            .retain(|id, _| scratch.live_ids.contains(id));
        let main_tid = if self.state.tstate_addr.is_null() {
            None
        } else {
            self.get_thread_id_for_tstate(self.state.tstate_addr)?
        };
        for group in &scratch.groups {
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
            let outcome = self.capture_thread(
                group.states[0].address,
                options,
                |unwinder, cpu, frame_walk| {
                    let segment = unwinder.read_thread_group(
                        group,
                        cpu,
                        frame_walk,
                        options,
                        &mut scratch.segments,
                        &mut scratch.markers,
                    )?;
                    let traversed_thread_id = segment.as_ref().map(|(_, thread)| thread.thread_id);
                    let thread_info = segment
                        .map(|(owner, thread)| {
                            interpreter_id = owner;
                            thread
                        })
                        .filter(|thread| !unwinder.state.should_skip_python_thread(thread.status));
                    Ok(threads::ThreadUnwindResult {
                        skipped_unmapped_read: false,
                        thread_info,
                        traversed_thread_id,
                        next_tstate: ThreadStateAddr::NULL,
                    })
                },
            )?;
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
        scratch: &mut InterpreterScratch,
    ) -> Result<()> {
        let InterpreterScratch {
            groups,
            by_tid,
            live_ids,
            threads,
            ..
        } = scratch;
        by_tid.clear();
        live_ids.clear();
        let mut group_count = 0;
        loop {
            let interpreter = read.state;
            live_ids.insert(interpreter.interpreter_id);
            self.state.seen_interpreters.insert(interpreter.address);
            sink(ThreadSampleEvent::BeginInterpreter(
                interpreter.interpreter_id,
            ))?;
            threads.reset();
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
                let Some(id) = self.state.native_thread_id(&state)? else {
                    continue;
                };
                let index = *by_tid.entry(id).or_insert_with(|| {
                    if group_count == groups.len() {
                        groups.push(ThreadGroup {
                            id,
                            states: Vec::new(),
                            has_active_state: false,
                        });
                    }
                    let group = &mut groups[group_count];
                    group.id = id;
                    group.states.clear();
                    group.has_active_state = false;
                    let index = group_count;
                    group_count += 1;
                    index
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

        groups.truncate(group_count);
        Ok(())
    }

    fn read_thread_group(
        &mut self,
        group: &ThreadGroup,
        cpu: Option<CpuState>,
        frame_walk: threads::FrameWalk<'_>,
        options: CaptureOptions,
        segments: &mut Vec<(i64, ThreadInfo)>,
        markers: &mut FxHashMap<i64, FrameInfo>,
    ) -> Result<Option<(i64, ThreadInfo)>> {
        segments.clear();
        for candidate in &group.states {
            let read = self.read_interpreter_for_sample(candidate.interpreter)?;
            if read.state.interpreter_id != candidate.interpreter_id {
                return Ok(None);
            }
            self.update_caches_from_interpreter(read.state);
            let mut context = thread_sample_context(read.state, candidate.address);
            context.filter_thread = false;
            context.track_entry_frames = true;
            let result = self.unwind_python_for_capture(
                &context,
                cpu,
                None,
                options.collect_locals,
                match &frame_walk {
                    threads::FrameWalk::Skip => threads::FrameWalk::Skip,
                    threads::FrameWalk::Cached => threads::FrameWalk::Cached,
                    threads::FrameWalk::Uncached { thread_id, .. } => {
                        threads::FrameWalk::Uncached {
                            thread_id: *thread_id,
                            saved_stack: None,
                        }
                    }
                },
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
        combine_segments_with_markers(
            segments,
            |id| {
                markers
                    .entry(id)
                    .or_insert_with(|| FrameInfo::synthetic(&format!("<interpreter {id}>")))
                    .clone()
            },
            &self.state.locals_budget,
        )
    }
}

/// Entry shims are on the C stack. Increasing addresses order segments from
/// innermost to outermost on the architectures supported by the native merger.
#[cfg(test)]
fn combine_segments(mut segments: Vec<(i64, ThreadInfo)>) -> Result<Option<(i64, ThreadInfo)>> {
    combine_segments_with_markers(
        &mut segments,
        |id| FrameInfo::synthetic(&format!("<interpreter {id}>")),
        &chronon_python_engine::CaptureBudget::new(
            chronon_python_engine::CaptureLimits::NORMAL_DUMP,
        ),
    )
}

fn combine_segments_with_markers(
    segments: &mut Vec<(i64, ThreadInfo)>,
    mut marker: impl FnMut(i64) -> FrameInfo,
    budget: &chronon_python_engine::CaptureBudget,
) -> Result<Option<(i64, ThreadInfo)>> {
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
        for (_, thread) in segments.iter() {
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
    let frame_count = segments
        .iter()
        .map(|(_, thread)| thread.stack.len() + 1)
        .sum::<usize>();
    let mut segments = segments.drain(..);
    let Some((owner, mut result)) = segments.next() else {
        return Ok(None);
    };
    result.status = status;
    if multiple && has_frames {
        let mut locals_aligned = result.python_frame_locals.as_ref().is_some_and(|locals| {
            locals.len()
                == result
                    .stack
                    .iter()
                    .filter(|frame| !frame.is_synthetic())
                    .count()
        });
        let mut frames = std::mem::take(&mut result.stack).into_vec();
        frames.reserve(frame_count - frames.len());
        frames.push(marker(owner));
        for (interpreter, mut thread) in segments {
            let next_locals_count = thread
                .stack
                .iter()
                .filter(|frame| !frame.is_synthetic())
                .count();
            frames.extend(thread.stack.into_vec());
            frames.push(marker(interpreter));
            result.incomplete_reason = result.incomplete_reason.or(thread.incomplete_reason);
            if thread.python_frame_locals.is_none() && next_locals_count != 0 {
                locals_aligned = false;
            }
            if let (Some(locals), Some(more)) = (
                &mut result.python_frame_locals,
                thread.python_frame_locals.take(),
            ) {
                if locals_aligned {
                    let required = locals.len().saturating_add(more.len());
                    if required > locals.capacity() {
                        let capacity = required.max(locals.capacity().saturating_mul(2));
                        let bytes = capacity
                            .saturating_mul(std::mem::size_of::<crate::python::FrameLocals>());
                        if !budget.reserve_storage(bytes) {
                            locals_aligned = false;
                            continue;
                        }
                        locals.reserve_exact(capacity - locals.len());
                    }
                    locals_aligned = more.len() == next_locals_count;
                    locals.extend(more);
                }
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
                trace_context: None,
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
    fn a_missing_middle_locals_segment_ends_the_aligned_prefix() {
        let make = |id, anchor, present: bool| {
            let mut item = segment(id, &[anchor]);
            let mut frames = std::mem::take(&mut item.1.stack).into_vec();
            frames[0].file_name = "worker.py".into();
            item.1.stack = FrameList::owned(frames);
            item.1.python_frame_locals =
                present.then(|| vec![crate::python::FrameLocals::default()]);
            item
        };
        let (_, thread) = combine_segments(vec![
            make(1, 0x1000, true),
            make(2, 0x2000, false),
            make(3, 0x3000, true),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(thread.python_frame_locals.unwrap().len(), 1);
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
    fn single_and_empty_discovery_release_retired_interpreter_scratch() {
        for empty in [false, true] {
            let mut fixture = GroupFixture::new();
            fixture.interpreter[16..24].fill(0);
            let offset = fixture
                .unwinder
                .state
                .debug_offsets
                .runtime_state
                .interpreters_head
                .as_usize();
            let mut runtime = vec![0u8; offset + 8];
            if !empty {
                runtime[offset..offset + 8]
                    .copy_from_slice(&(fixture.interpreter.as_ptr() as usize).to_ne_bytes());
            }
            fixture.unwinder.state.runtime_start_address =
                chronon_process::RemoteAddress::new(runtime.as_ptr() as usize);
            let mut scratch = Box::<InterpreterScratch>::default();
            scratch
                .markers
                .insert(999, FrameInfo::synthetic("<interpreter 999>"));
            fixture.unwinder.state.interpreter_threads = Some(scratch);
            fixture
                .unwinder
                .capture_all_interpreters(CaptureOptions::default(), &mut |_| Ok(()))
                .unwrap();
            assert!(fixture.unwinder.state.interpreter_threads.is_none());
            // A target that stays single/empty must not create new scratch.
            fixture
                .unwinder
                .capture_all_interpreters(CaptureOptions::default(), &mut |_| Ok(()))
                .unwrap();
            assert!(fixture.unwinder.state.interpreter_threads.is_none());
            if !empty {
                fixture.unwinder.state.interpreter_threads = Some(Box::default());
                let result = fixture
                    .unwinder
                    .capture_all_interpreters(CaptureOptions::default(), &mut |_| {
                        Err(Error::InvalidData("callback failed".into()))
                    });
                assert!(result.is_err());
                assert!(fixture.unwinder.state.interpreter_threads.is_none());
            }
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn marker_pruning_keeps_live_interpreters_even_when_threads_are_filtered() {
        let mut fixture = GroupFixture::new();
        fixture.unwinder.state.thread_selection = ThreadSelection::OnlyActive;
        let mut scratch = Box::<InterpreterScratch>::default();
        for id in [1, 999] {
            scratch
                .markers
                .insert(id, FrameInfo::synthetic(&format!("<interpreter {id}>")));
        }
        fixture.unwinder.state.interpreter_threads = Some(scratch);
        let read = fixture.read();
        fixture
            .unwinder
            .capture_interpreter_threads(
                read,
                &mut InterpreterStateWalk::default(),
                CaptureOptions::default(),
                &mut |_| Ok(()),
            )
            .unwrap();
        let scratch = fixture.unwinder.state.interpreter_threads.as_ref().unwrap();
        assert_eq!(scratch.markers.len(), 1);
        assert!(scratch.markers.contains_key(&1));
        assert!(scratch.live_ids.contains(&1));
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
            let mut scratch = InterpreterScratch::default();
            fixture
                .unwinder
                .discover_thread_groups(
                    read,
                    &mut InterpreterStateWalk::default(),
                    &mut |_| Ok(()),
                    &mut scratch,
                )
                .unwrap();
            assert_eq!(scratch.groups.len(), 1);
            match mutation {
                0 => fixture.state[8..12].copy_from_slice(&(1u32 << 2).to_ne_bytes()),
                1 => fixture.state[16..24].fill(0),
                2 => fixture.state[24..32].copy_from_slice(&44usize.to_ne_bytes()),
                _ => fixture.interpreter[8..16].copy_from_slice(&2i64.to_ne_bytes()),
            }
            assert!(fixture
                .unwinder
                .read_thread_group(
                    &scratch.groups[0],
                    None,
                    threads::FrameWalk::Skip,
                    CaptureOptions::default(),
                    &mut scratch.segments,
                    &mut scratch.markers
                )
                .unwrap()
                .is_none());
        }
    }
}

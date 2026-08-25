use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

use chronon_native_engine::{
    NativeStackSymbolizer, NativeUnwinderStats, RawNativeStack, SymModule,
};
use chronon_python_engine::FrameAddr;
use rustc_hash::FxHashMap;

use super::unwinder::{map_native_error, NativeProcessorSetup};
use crate::{
    CapturedThreadSample, FrameInfo, FrameList, IncompleteFrameWalkReason, LocationInfo,
    NativeThreadId, Result, ThreadSample, ThreadStatus, ThreadStopState,
};

const MAX_POINTER_CACHE_ENTRIES: usize = 4_096;
const MAX_STRING_DEFINITIONS: usize = 4_096;
const MAX_STRING_BYTES: usize = 1024 * 1024;

struct EncodedPythonFrame {
    file: u32,
    function: u32,
    location: LocationInfo,
    opcode: Option<u8>,
    is_entry: bool,
    basename_start: usize,
}

struct EncodedThread {
    interpreter_id: Option<i64>,
    thread_id: NativeThreadId,
    status: ThreadStatus,
    frames: Range<usize>,
    entry_frame_addrs: Box<[FrameAddr]>,
    raw_native: Option<RawNativeStack>,
    fatal_native_truncation: crate::FatalNativeTruncation,
    incomplete_reason: Option<IncompleteFrameWalkReason>,
    stop_state: ThreadStopState,
    #[cfg(target_os = "linux")]
    syscall: Option<u32>,
}

enum ProcessedFrames {
    Emit(FrameList),
    Failed,
}

fn merged_frame_list(
    result: std::result::Result<
        Vec<crate::HybridFrame>,
        (super::hybrid::MergeError, Vec<FrameInfo>),
    >,
) -> std::result::Result<FrameList, super::hybrid::MergeError> {
    result
        .map(FrameList::from_hybrid)
        .map_err(|(error, _)| error)
}

pub(crate) enum ModuleTransition {
    Update(Vec<SymModule>),
    HardReset(Vec<SymModule>),
}

#[doc(hidden)]
#[derive(Default)]
pub struct CapturedSampleBatch {
    definitions: Vec<Box<str>>,
    reset_strings: bool,
    frames: Vec<EncodedPythonFrame>,
    threads: Vec<EncodedThread>,
    pub(super) module_transition: Option<ModuleTransition>,
}

impl CapturedSampleBatch {
    fn reset(&mut self) {
        self.frames.clear();
        self.threads.clear();
    }

    pub(crate) fn thread_count(&self) -> u32 {
        u32::try_from(self.threads.len()).unwrap_or(u32::MAX)
    }
}

#[derive(Default)]
struct StringInterner {
    by_pointer: FxHashMap<*const (), (Rc<str>, u32)>,
    by_value: FxHashMap<Rc<str>, u32>,
    bytes: usize,
}

impl StringInterner {
    fn intern_rc(&mut self, value: &Rc<str>, definitions: &mut Vec<Box<str>>) -> u32 {
        let pointer = Rc::as_ptr(value).cast::<()>();
        if let Some((_, id)) = self.by_pointer.get(&pointer) {
            return *id;
        }
        let id = self.intern(value, definitions);
        if self.by_pointer.len() >= MAX_POINTER_CACHE_ENTRIES {
            self.by_pointer.clear();
        }
        self.by_pointer.insert(pointer, (Rc::clone(value), id));
        id
    }

    fn intern(&mut self, value: &str, definitions: &mut Vec<Box<str>>) -> u32 {
        if let Some(id) = self.by_value.get(value) {
            return *id;
        }
        let id = u32::try_from(self.by_value.len()).expect("native pipeline string ID overflow");
        let value: Rc<str> = Rc::from(value);
        self.bytes = self.bytes.saturating_add(value.len());
        self.by_value.insert(Rc::clone(&value), id);
        definitions.push(Box::from(value.as_ref()));
        id
    }

    fn begin_batch(&mut self, batch: &mut CapturedSampleBatch) {
        if self.by_value.len() < MAX_STRING_DEFINITIONS && self.bytes < MAX_STRING_BYTES {
            return;
        }
        *self = Self::default();
        batch.reset_strings = true;
    }
}

#[doc(hidden)]
pub struct DeferredCaptureState {
    strings: StringInterner,
    pub(super) symbol_revision: u64,
    pub(super) image_epoch: u64,
}

impl DeferredCaptureState {
    fn new(symbol_revision: u64, image_epoch: u64) -> Self {
        Self {
            strings: StringInterner::default(),
            symbol_revision,
            image_epoch,
        }
    }

    pub(crate) fn push(
        &mut self,
        batch: &mut CapturedSampleBatch,
        sample: CapturedThreadSample<'_>,
    ) {
        if batch.threads.is_empty() {
            self.strings.begin_batch(batch);
        }
        let frame_start = batch.frames.len();
        for frame in sample.frames {
            batch.frames.push(EncodedPythonFrame {
                file: self
                    .strings
                    .intern_rc(&frame.file_name, &mut batch.definitions),
                function: self
                    .strings
                    .intern_rc(&frame.func_name, &mut batch.definitions),
                location: frame.location,
                opcode: frame.opcode,
                is_entry: frame.is_entry,
                basename_start: frame.basename_start,
            });
        }
        #[cfg(target_os = "linux")]
        let syscall = sample
            .syscall_description
            .map(|value| self.strings.intern(value, &mut batch.definitions));
        batch.threads.push(EncodedThread {
            interpreter_id: sample.interpreter_id,
            thread_id: sample.thread_id,
            status: sample.status,
            frames: frame_start..batch.frames.len(),
            entry_frame_addrs: Box::from(sample.entry_frame_addrs),
            raw_native: sample.raw_native,
            fatal_native_truncation: sample.fatal_native_truncation,
            incomplete_reason: sample.incomplete_reason.copied(),
            stop_state: sample.stop_state,
            #[cfg(target_os = "linux")]
            syscall,
        });
    }
}

#[doc(hidden)]
pub struct DeferredNativeSetup {
    capture: DeferredCaptureState,
    processor: NativeProcessorSetup,
}

impl DeferredNativeSetup {
    pub(crate) fn new(
        processor: NativeProcessorSetup,
        symbol_revision: u64,
        image_epoch: u64,
    ) -> Self {
        let capture = DeferredCaptureState::new(symbol_revision, image_epoch);
        Self { capture, processor }
    }

    #[doc(hidden)]
    pub fn into_parts(self) -> (DeferredCaptureState, NativeProcessorSetup) {
        (self.capture, self.processor)
    }
}

#[doc(hidden)]
pub struct NativeSampleProcessor {
    symbolizer: NativeStackSymbolizer,
    native_stats: NativeUnwinderStats,
    strings: Vec<Rc<str>>,
    merge_too_many_python_groups: u64,
    merge_too_few_python_groups: u64,
    merge_unmapped_entry_frame: u64,
    collect_stats: bool,
    symbolization_time: Duration,
    merge_time: Duration,
}

#[doc(hidden)]
pub struct NativeBatchResult {
    batch: CapturedSampleBatch,
    failed: bool,
}

impl NativeBatchResult {
    #[doc(hidden)]
    pub fn into_parts(self) -> (CapturedSampleBatch, bool) {
        (self.batch, self.failed)
    }
}

impl NativeSampleProcessor {
    pub fn new(setup: NativeProcessorSetup) -> Result<Self> {
        #[cfg(target_os = "linux")]
        let mut symbolizer = NativeStackSymbolizer::with_process(setup.process, setup.config)
            .map_err(map_native_error)?;
        #[cfg(target_os = "macos")]
        let mut symbolizer =
            NativeStackSymbolizer::new(setup.pid, setup.config).map_err(map_native_error)?;
        symbolizer.set_symbol_modules(setup.modules);
        Ok(Self {
            symbolizer,
            native_stats: NativeUnwinderStats::default(),
            strings: Vec::new(),
            merge_too_many_python_groups: 0,
            merge_too_few_python_groups: 0,
            merge_unmapped_entry_frame: 0,
            collect_stats: setup.collect_stats,
            symbolization_time: Duration::ZERO,
            merge_time: Duration::ZERO,
        })
    }

    pub fn process_batch<E>(
        &mut self,
        mut batch: CapturedSampleBatch,
        mut callback: impl FnMut(ThreadSample<'_>) -> std::result::Result<(), E>,
    ) -> std::result::Result<NativeBatchResult, E> {
        self.prepare_batch(&mut batch);
        let mut failed = false;
        for thread in &mut batch.threads {
            let mut python_frames = Vec::with_capacity(thread.frames.len());
            for frame in &batch.frames[thread.frames.clone()] {
                python_frames.push(FrameInfo {
                    file_name: Rc::clone(&self.strings[frame.file as usize]),
                    location: frame.location,
                    func_name: Rc::clone(&self.strings[frame.function as usize]),
                    opcode: frame.opcode,
                    is_entry: frame.is_entry,
                    basename_start: frame.basename_start,
                });
            }
            let frames = match self.process(
                python_frames,
                thread.raw_native.take(),
                thread.fatal_native_truncation,
                &thread.entry_frame_addrs,
            ) {
                ProcessedFrames::Emit(frames) => frames,
                ProcessedFrames::Failed => {
                    failed = true;
                    break;
                }
            };
            #[cfg(target_os = "linux")]
            let syscall_description = thread
                .syscall
                .map(|id| Rc::as_ref(&self.strings[id as usize]));
            callback(ThreadSample {
                interpreter_id: thread.interpreter_id,
                thread_id: thread.thread_id,
                status: thread.status,
                frames: &frames,
                incomplete_reason: thread.incomplete_reason.as_ref(),
                stop_state: thread.stop_state,
                #[cfg(target_os = "linux")]
                syscall_description,
            })?;
        }
        batch.reset();
        Ok(NativeBatchResult { batch, failed })
    }

    fn prepare_batch(&mut self, batch: &mut CapturedSampleBatch) {
        match batch.module_transition.take() {
            Some(ModuleTransition::Update(modules)) => self.symbolizer.set_symbol_modules(modules),
            Some(ModuleTransition::HardReset(modules)) => {
                self.symbolizer.reset_symbol_modules(modules)
            }
            None => {}
        }
        if std::mem::take(&mut batch.reset_strings) {
            self.strings = Vec::new();
        }
        self.strings
            .extend(batch.definitions.drain(..).map(Rc::from));
    }

    fn process(
        &mut self,
        python_frames: Vec<FrameInfo>,
        raw_native: Option<RawNativeStack>,
        fatal_native_truncation: crate::FatalNativeTruncation,
        entry_frame_addrs: &[FrameAddr],
    ) -> ProcessedFrames {
        let Some(raw_native) = raw_native else {
            return ProcessedFrames::Emit(FrameList::owned(python_frames));
        };

        let stop_reason = raw_native.stop_reason();
        let native_truncated = stop_reason.is_truncated();
        let fatal_truncation =
            crate::native::is_fatal_native_truncation(stop_reason.framehop_error_kind());
        let native_stack = crate::time_phase!(
            self.collect_stats,
            self.symbolization_time,
            self.symbolizer
                .symbolize_stack_for_hybrid(raw_native, &mut self.native_stats)
        );
        if fatal_truncation {
            match fatal_native_truncation {
                crate::FatalNativeTruncation::FailSample => return ProcessedFrames::Failed,
                crate::FatalNativeTruncation::DiscardStack => {
                    return ProcessedFrames::Emit(FrameList::default());
                }
                crate::FatalNativeTruncation::KeepPartial => {}
            }
        }
        let hide_python_runtime = self.symbolizer.hides_python_runtime();
        let merge_result = crate::time_phase!(
            self.collect_stats,
            self.merge_time,
            super::hybrid::merge_stacks_by_entry_frames(
                python_frames,
                native_stack,
                entry_frame_addrs,
                hide_python_runtime,
            )
        );
        match merged_frame_list(merge_result.map(|success| success.into_frames())) {
            Ok(frames) => ProcessedFrames::Emit(frames),
            Err(error) => {
                if !native_truncated {
                    match error {
                        super::hybrid::MergeError::TooManyPythonGroups { .. } => {
                            self.merge_too_many_python_groups += 1;
                        }
                        super::hybrid::MergeError::TooFewPythonGroups { .. } => {
                            self.merge_too_few_python_groups += 1;
                        }
                        super::hybrid::MergeError::UnmappedEntryFrame { .. } => {
                            self.merge_unmapped_entry_frame += 1;
                        }
                    }
                }
                ProcessedFrames::Failed
            }
        }
    }

    #[must_use]
    pub fn stats(&self) -> NativeProcessorStats {
        NativeProcessorStats {
            native: self.native_stats,
            merge_too_many_python_groups: self.merge_too_many_python_groups,
            merge_too_few_python_groups: self.merge_too_few_python_groups,
            merge_unmapped_entry_frame: self.merge_unmapped_entry_frame,
            symbolization_time: self.symbolization_time,
            merge_time: self.merge_time,
        }
    }
}

#[doc(hidden)]
pub struct NativeProcessorStats {
    pub(super) native: NativeUnwinderStats,
    merge_too_many_python_groups: u64,
    merge_too_few_python_groups: u64,
    merge_unmapped_entry_frame: u64,
    symbolization_time: Duration,
    merge_time: Duration,
}

impl NativeProcessorStats {
    #[doc(hidden)]
    pub fn merge_error_count(&self) -> u64 {
        self.merge_too_many_python_groups
            .saturating_add(self.merge_too_few_python_groups)
            .saturating_add(self.merge_unmapped_entry_frame)
    }

    pub(crate) fn record_processing_stats(&self, stats: &mut crate::UnwinderStats) {
        stats.error_stats.record_count(
            crate::SampleErrorKind::MergeTooManyPythonGroups,
            self.merge_too_many_python_groups,
        );
        stats.error_stats.record_count(
            crate::SampleErrorKind::MergeTooFewPythonGroups,
            self.merge_too_few_python_groups,
        );
        stats.error_stats.record_count(
            crate::SampleErrorKind::MergeUnmappedEntryFrame,
            self.merge_unmapped_entry_frame,
        );
        stats.phase_timing.symbolization += self.symbolization_time;
        stats.phase_timing.merge += self.merge_time;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_mismatch_does_not_emit_python_fallback() {
        let error = crate::native::hybrid::MergeError::TooFewPythonGroups {
            python_groups: 1,
            entry_frames: 2,
        };
        let result = merged_frame_list(Err((error, vec![FrameInfo::synthetic("python frame")])));

        assert!(matches!(
            result,
            Err(crate::native::hybrid::MergeError::TooFewPythonGroups {
                python_groups: 1,
                entry_frames: 2
            })
        ));
    }
}

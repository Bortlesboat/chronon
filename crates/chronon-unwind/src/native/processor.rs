//! Deferred native symbolization and Python/native stack merging.

use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

#[cfg(target_os = "linux")]
use chronon_native_engine::JitSymbol;
use chronon_native_engine::{NativeStackSymbolizer, NativeUnwinderStats, RawNativeStack};
use rustc_hash::FxHashMap;

use super::map_native_error;
use crate::{
    CapturedThreadSample, FrameInfo, FrameList, IncompleteFrameWalkReason, LocationInfo,
    NativeThreadId, Result, ThreadSample, ThreadStatus, ThreadStopState,
};
use chronon_native_engine::{NativeProcessorSetup, NativeUnwinder};

const MAX_POINTER_CACHE_ENTRIES: usize = 4_096;
const MAX_STRING_DEFINITIONS: usize = 4_096;
const MAX_STRING_BYTES: usize = 1024 * 1024;
/// Python frame encoded with batch-local string IDs.
struct EncodedPythonFrame {
    file: usize,
    function: usize,
    location: LocationInfo,
    opcode: Option<u8>,
    entry_frame: chronon_python_engine::EntryFrameState,
    basename_start: u32,
}

/// Thread metadata and its range in the batch frame array.
struct EncodedThread {
    interpreter_id: Option<i64>,
    thread_id: NativeThreadId,
    status: ThreadStatus,
    frames: Range<usize>,
    raw_native: Option<RawNativeStack>,
    fatal_native_truncation: crate::FatalNativeTruncation,
    incomplete_reason: Option<IncompleteFrameWalkReason>,
    trace_context: Option<chronon_process::TraceContext>,
    stop_state: ThreadStopState,
    #[cfg(target_os = "linux")]
    syscall: Option<usize>,
}

use chronon_native_engine::{ModuleTransition, NativeModuleState};

#[doc(hidden)]
#[derive(Default)]
/// Reusable encoded transfer from capture to deferred native processing.
pub struct CapturedSampleBatch {
    definitions: Vec<Box<str>>,
    reset_strings: bool,
    frames: Vec<EncodedPythonFrame>,
    threads: Vec<EncodedThread>,
    pub(super) module_transition: Option<ModuleTransition>,
    #[cfg(target_os = "linux")]
    /// Complete replacement snapshot when GDB JIT registrations change.
    pub(super) jit_symbols: Option<Vec<JitSymbol>>,
}

impl CapturedSampleBatch {
    fn reset(&mut self) {
        self.frames.clear();
        self.threads.clear();
    }

    pub(crate) fn thread_count(&self) -> u32 {
        // The public transport count cannot represent more than u32::MAX.
        u32::try_from(self.threads.len()).unwrap_or(u32::MAX)
    }
}

#[derive(Default)]
/// Assigns stable IDs to strings shared across deferred batches.
struct StringInterner {
    by_pointer: FxHashMap<*const (), (Rc<str>, usize)>,
    by_value: FxHashMap<Rc<str>, usize>,
    bytes: usize,
}

impl StringInterner {
    fn intern_rc(&mut self, value: &Rc<str>, definitions: &mut Vec<Box<str>>) -> usize {
        // Keep the Rc alive in the pointer map. Otherwise an allocator could
        // reuse its address for different text and return the old ID.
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

    fn intern(&mut self, value: &str, definitions: &mut Vec<Box<str>>) -> usize {
        if let Some(id) = self.by_value.get(value) {
            return *id;
        }
        let id = self.by_value.len();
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
        // IDs can reset only at a batch boundary, where the consumer can reset
        // its dictionary before decoding any thread.
        *self = Self::default();
        batch.reset_strings = true;
    }
}

#[doc(hidden)]
/// Capture-side state paired with one deferred native processor.
pub struct DeferredCaptureState {
    strings: StringInterner,
    native: NativeModuleState,
}

impl DeferredCaptureState {
    pub(crate) fn push(
        &mut self,
        batch: &mut CapturedSampleBatch,
        captured: CapturedThreadSample<'_>,
    ) {
        let CapturedThreadSample {
            sample,
            raw_native,
            fatal_native_truncation,
        } = captured;
        // Every thread and frame in a batch uses one string dictionary. Reset
        // its IDs only before the first thread is encoded.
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
                entry_frame: frame.entry_frame,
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
            raw_native,
            fatal_native_truncation,
            incomplete_reason: sample.incomplete_reason.copied(),
            trace_context: sample.trace_context,
            stop_state: sample.stop_state,
            #[cfg(target_os = "linux")]
            syscall,
        });
    }
}

#[doc(hidden)]
/// Initial capture and processor state for a deferred native pipeline.
pub struct DeferredNativeSetup {
    capture: DeferredCaptureState,
    processor: NativeProcessorSetup,
}

impl DeferredNativeSetup {
    pub(crate) fn new(processor: NativeProcessorSetup, native: NativeModuleState) -> Self {
        let capture = DeferredCaptureState {
            strings: StringInterner::default(),
            native,
        };
        Self { capture, processor }
    }

    #[doc(hidden)]
    pub fn into_parts(self) -> (DeferredCaptureState, NativeProcessorSetup) {
        (self.capture, self.processor)
    }
}

#[doc(hidden)]
/// Sequential decoder, symbolizer, and hybrid-stack merger for captured batches.
pub struct NativeSampleProcessor {
    symbolizer: NativeStackSymbolizer,
    hide_python_runtime: bool,
    native_stats: NativeUnwinderStats,
    strings: Vec<Rc<str>>,
    python_frames: Vec<FrameInfo>,
    insertion_boundaries: Vec<usize>,
    merge_errors: FxHashMap<crate::SampleErrorKind, u64>,
    collect_stats: bool,
    symbolization_time: Duration,
    merge_time: Duration,
}

#[doc(hidden)]
/// Processed batch storage and whether a fatal thread stopped the batch.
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
        let hide_python_runtime = setup.config.hide_python_runtime;
        #[cfg(target_os = "linux")]
        let mut symbolizer = NativeStackSymbolizer::with_process(setup.process, setup.config)
            .map_err(map_native_error)?;
        #[cfg(target_os = "macos")]
        let mut symbolizer =
            NativeStackSymbolizer::new(setup.pid, setup.config).map_err(map_native_error)?;
        symbolizer.set_symbol_modules(setup.modules);
        #[cfg(target_os = "linux")]
        symbolizer.set_jit_symbols(setup.jit_symbols);
        Ok(Self {
            symbolizer,
            hide_python_runtime,
            native_stats: NativeUnwinderStats::default(),
            strings: Vec::new(),
            python_frames: Vec::new(),
            insertion_boundaries: Vec::new(),
            merge_errors: FxHashMap::default(),
            collect_stats: setup.collect_stats,
            symbolization_time: Duration::ZERO,
            merge_time: Duration::ZERO,
        })
    }

    /// Decode one batch in order and invoke the callback for each completed thread.
    ///
    /// A fatal native result stops the remaining threads and sets the returned
    /// failure flag. Callback errors return immediately.
    pub fn process_batch<E>(
        &mut self,
        mut batch: CapturedSampleBatch,
        mut callback: impl FnMut(ThreadSample<'_>) -> std::result::Result<(), E>,
    ) -> std::result::Result<NativeBatchResult, E> {
        self.prepare_batch(&mut batch);
        let mut failed = false;
        for thread in &mut batch.threads {
            let mut python_frames = std::mem::take(&mut self.python_frames);
            python_frames.reserve(thread.frames.len());
            for frame in &batch.frames[thread.frames.clone()] {
                python_frames.push(FrameInfo {
                    file_name: Rc::clone(&self.strings[frame.file]),
                    location: frame.location,
                    func_name: Rc::clone(&self.strings[frame.function]),
                    opcode: frame.opcode,
                    entry_frame: frame.entry_frame,
                    basename_start: frame.basename_start,
                });
            }
            let frames = self.process(
                &mut python_frames,
                thread.raw_native.take(),
                thread.fatal_native_truncation,
            );
            python_frames.clear();
            self.python_frames = python_frames;
            let Some(frames) = frames else {
                failed = true;
                break;
            };
            #[cfg(target_os = "linux")]
            let syscall_description = thread.syscall.map(|id| Rc::as_ref(&self.strings[id]));
            callback(ThreadSample {
                interpreter_id: thread.interpreter_id,
                thread_id: thread.thread_id,
                status: thread.status,
                frames: &frames,
                incomplete_reason: thread.incomplete_reason.as_ref(),
                trace_context: thread.trace_context,
                stop_state: thread.stop_state,
                #[cfg(target_os = "linux")]
                syscall_description,
            })?;
        }
        batch.reset();
        Ok(NativeBatchResult { batch, failed })
    }

    fn prepare_batch(&mut self, batch: &mut CapturedSampleBatch) {
        // File modules, JIT symbols, and string IDs must match the batch before
        // any thread is decoded. Both symbol snapshots are consumed even when
        // the batch contains no threads.
        match batch.module_transition.take() {
            Some(ModuleTransition::Update(modules)) => self.symbolizer.set_symbol_modules(modules),
            Some(ModuleTransition::HardReset(modules)) => {
                self.symbolizer.reset_symbol_modules(modules)
            }
            None => {}
        }
        #[cfg(target_os = "linux")]
        if let Some(symbols) = batch.jit_symbols.take() {
            self.symbolizer.set_jit_symbols(symbols);
        }
        if std::mem::take(&mut batch.reset_strings) {
            self.strings = Vec::new();
        }
        self.strings
            .extend(batch.definitions.drain(..).map(Rc::from));
    }

    fn process(
        &mut self,
        python_frames: &mut Vec<FrameInfo>,
        raw_native: Option<RawNativeStack>,
        fatal_native_truncation: crate::FatalNativeTruncation,
    ) -> Option<FrameList> {
        let Some(raw_native) = raw_native else {
            super::hybrid::clear_entry_frames(python_frames);
            return Some(FrameList::owned(std::mem::take(python_frames)));
        };

        let stop_reason = raw_native.stop_reason();
        let native_truncated = raw_native.is_truncated();
        let mark_native_truncation = python_frames.is_empty() && native_truncated;
        let fatal_truncation =
            crate::native::is_fatal_native_truncation(stop_reason.framehop_error_kind());
        if fatal_truncation {
            match fatal_native_truncation {
                crate::FatalNativeTruncation::FailSample => return None,
                crate::FatalNativeTruncation::DiscardStack => {
                    return Some(FrameList::default());
                }
                crate::FatalNativeTruncation::KeepPartial => {}
            }
        }
        let prepared = crate::time_phase!(
            self.collect_stats,
            self.merge_time,
            super::hybrid::plan_hybrid_merge(
                python_frames,
                raw_native,
                self.hide_python_runtime,
                &mut self.insertion_boundaries,
            )
        );
        let (native_frames, mut sink) = match prepared {
            Ok((native_frames, truncated)) => super::hybrid::prepared_merge(
                python_frames.drain(..),
                native_frames,
                self.insertion_boundaries.drain(..),
                truncated,
            ),
            Err(error) => {
                // A truncated native walk can fail alignment as an expected
                // consequence. Do not count that as an ordinary merge error.
                if !native_truncated {
                    let kind = error.error_kind();
                    *self.merge_errors.entry(kind).or_default() += 1;
                }
                return None;
            }
        };
        crate::time_phase!(
            self.collect_stats,
            self.symbolization_time,
            self.symbolizer
                .symbolize_frames_into(native_frames, &mut sink, &mut self.native_stats,)
        );
        let mut frames = crate::time_phase!(self.collect_stats, self.merge_time, sink.finish());
        if mark_native_truncation {
            frames.push(super::HybridFrame::Python(FrameInfo::synthetic(
                super::TRUNCATED_STACK,
            )));
        }
        Some(FrameList::from_hybrid(frames))
    }

    #[must_use]
    pub fn stats(&self) -> NativeProcessorStats {
        NativeProcessorStats {
            native: self.native_stats,
            merge_errors: self.merge_errors.clone(),
            symbolization_time: self.symbolization_time,
            merge_time: self.merge_time,
        }
    }
}

#[doc(hidden)]
/// Deferred native-processing results that are merged into `UnwinderStats`.
pub struct NativeProcessorStats {
    pub(crate) native: NativeUnwinderStats,
    merge_errors: FxHashMap<crate::SampleErrorKind, u64>,
    symbolization_time: Duration,
    merge_time: Duration,
}

impl NativeProcessorStats {
    #[doc(hidden)]
    pub fn merge_error_count(&self) -> u64 {
        self.merge_errors.values().sum()
    }

    pub(crate) fn record_processing_stats(&self, stats: &mut crate::UnwinderStats) {
        for (&kind, &count) in &self.merge_errors {
            if count != 0 {
                stats.error_stats.record_count(kind, count);
            }
        }
        stats.phase_timing.symbolization += self.symbolization_time;
        stats.phase_timing.merge += self.merge_time;
    }
}

/// Build the deferred-processor handoff for `unwinder`'s current module state.
pub(crate) fn deferred_native_setup(
    unwinder: &NativeUnwinder,
    collect_stats: bool,
) -> DeferredNativeSetup {
    DeferredNativeSetup::new(
        unwinder.processor_setup(collect_stats),
        unwinder.module_state(),
    )
}

/// Attach any module transition the deferred processor has not seen yet.
pub(crate) fn update_deferred_batch(
    unwinder: &NativeUnwinder,
    state: &mut DeferredCaptureState,
    batch: &mut CapturedSampleBatch,
) {
    let update = unwinder.module_update(&mut state.native);
    batch.module_transition = update.module_transition;
    #[cfg(target_os = "linux")]
    {
        batch.jit_symbols = update.jit_symbols;
    }
}

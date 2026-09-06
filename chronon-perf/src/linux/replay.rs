//! Stackpulse spool replay.

use super::*;

pub(super) fn replay_stackpulse_spool<F>(
    stackpulse_spool: &std::path::Path,
    root_pid: i32,
    running: &AtomicBool,
    options: &PerfRunOptions,
    perf_map_cleanup: Option<&mut PerfMapCleanup>,
    collector_factory: &F,
) -> Result<PerfReplaySummary>
where
    F: Fn(PerfCollectorContext) -> Result<PreparedReplay>,
{
    if !running.load(Ordering::SeqCst) {
        return Err(PerfReplayCancelled.into());
    }
    let reader = PerfSpoolReplayReader::open(stackpulse_spool)?;
    if let Some(cleanup) = perf_map_cleanup {
        cleanup.track_replay_reader(&reader);
    }
    let mut symbolizer = PerfSymbolizerBuilder::for_replay(&reader)
        .native_symbolizer_factory(native_symbolizer_factory())
        .build();
    let mut collector = collector_factory(PerfCollectorContext {
        root_pid,
        start_timestamp_us: reader.start_timestamp_us(),
        sample_interval_us: reader.sample_interval_us(),
    })?;
    let mut replay = PerfReplay {
        collector: &mut collector,
        symbolizer: &mut symbolizer,
        stack_cache: FxHashMap::default(),
        filtered_stack_samples: 0,
        include_kernel: options.include_kernel,
    };
    let mut progress = PerfReplayProgress::new(
        options.replay_progress.as_ref(),
        reader.sample_count() as u64,
    );
    progress.start(0, 0);

    for sample in reader.samples() {
        if !running.load(Ordering::SeqCst) {
            progress.cancel(
                replay.collector.sample_count(),
                replay.filtered_stack_samples,
            );
            return Err(PerfReplayCancelled.into());
        }
        if progress.inc(1) {
            progress.update(
                replay.collector.sample_count(),
                replay.filtered_stack_samples,
            );
        }
        replay.replay_sample(&reader, sample)?;
    }
    if !running.load(Ordering::SeqCst) {
        progress.cancel(
            replay.collector.sample_count(),
            replay.filtered_stack_samples,
        );
        return Err(PerfReplayCancelled.into());
    }
    replay.collector.flush()?;

    let sample_count = replay.collector.sample_count();
    let filtered_stack_samples = replay.filtered_stack_samples;
    progress.complete_processing(sample_count, filtered_stack_samples);
    // Avoid overlapping replay caches with collector finalization buffers.
    drop(replay);
    drop(symbolizer);
    drop(reader);
    if !running.load(Ordering::SeqCst) {
        progress.cancel(sample_count, filtered_stack_samples);
        return Err(PerfReplayCancelled.into());
    }
    collector
        .finish()
        .map_err(|err| output_error(&options.output, err))?;
    if sample_count == 0 {
        remove_stale_output(&options.output)?;
    }
    progress.finish(sample_count, filtered_stack_samples);
    Ok(PerfReplaySummary {
        output_samples: sample_count,
        filtered_stack_samples,
    })
}

struct PerfReplay<'a> {
    collector: &'a mut PreparedReplay,
    symbolizer: &'a mut PerfSymbolizer,
    stack_cache: FxHashMap<(i32, u32), CachedPreparedStack>,
    filtered_stack_samples: u64,
    include_kernel: bool,
}

impl PerfReplay<'_> {
    fn replay_sample(
        &mut self,
        reader: &PerfSpoolReplayReader,
        sample: stackpulse::SampleRecord,
    ) -> Result<()> {
        let stack_key = (sample.process_id, sample.stack_id);
        let stack_lookup = match self.stack_cache.get(&stack_key).copied() {
            Some(cached) => StackLookup::Cached(cached),
            None => {
                let sample_stack = ReplaySampleStack {
                    sample,
                    frames: reader.stack_frame_refs(sample.stack_id)?,
                };
                match resolve_frame_list(
                    reader,
                    self.symbolizer,
                    sample_stack,
                    self.include_kernel,
                )? {
                    Some(frame_list) => StackLookup::Resolved(frame_list),
                    None => {
                        self.stack_cache
                            .insert(stack_key, CachedPreparedStack::Rejected);
                        self.filtered_stack_samples += 1;
                        return Ok(());
                    }
                }
            }
        };
        if matches!(
            stack_lookup,
            StackLookup::Cached(CachedPreparedStack::Rejected)
        ) {
            self.filtered_stack_samples += 1;
            return Ok(());
        }

        let timestamp_us = reader.timestamp_us(&sample);
        // UNKNOWN: perf never measures GIL/exception state
        let Some(prepared_sample) = self.collector.prepare_sample(
            sample.process_id,
            sample.thread_id,
            timestamp_us,
            ThreadStatus::ON_CPU | ThreadStatus::UNKNOWN,
        )?
        else {
            return Ok(());
        };

        let cached_stack = match stack_lookup {
            StackLookup::Cached(cached_stack) => cached_stack,
            StackLookup::Resolved(frame_list) => {
                let prepared = self.collector.prepare_stack(&frame_list)?;
                let cached_stack =
                    prepared.map_or(CachedPreparedStack::Filtered, CachedPreparedStack::Prepared);
                self.stack_cache.insert(stack_key, cached_stack);
                cached_stack
            }
        };
        let CachedPreparedStack::Prepared(stack) = cached_stack else {
            return Ok(());
        };

        self.collector.collect_sample(stack, prepared_sample)?;
        Ok(())
    }
}

fn output_error(
    output: &str,
    err: impl std::error::Error + Send + Sync + 'static,
) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(PerfOutputError::new(output, Box::new(err)))
}

fn remove_stale_output(output: &str) -> Result<()> {
    match std::fs::remove_file(output) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(output_error(output, err)),
    }
}

pub(super) struct PerfReplayProgress<'a> {
    callback: Option<&'a PerfReplayProgressCallback>,
    total_samples: u64,
    processed_samples: u64,
    next_clock_check: u64,
    last_emit: Instant,
}

impl<'a> PerfReplayProgress<'a> {
    pub(super) fn new(
        callback: Option<&'a PerfReplayProgressCallback>,
        total_samples: u64,
    ) -> Self {
        Self {
            callback,
            total_samples,
            processed_samples: 0,
            next_clock_check: 1,
            last_emit: Instant::now(),
        }
    }

    pub(super) fn start(&mut self, output_samples: u64, filtered_stack_samples: u64) {
        if self.callback.is_none() {
            return;
        }
        self.last_emit = Instant::now();
        self.next_clock_check = 1;
        self.emit(output_samples, filtered_stack_samples, false);
    }

    pub(super) fn inc(&mut self, count: u64) -> bool {
        if self.callback.is_none() {
            return false;
        }
        self.processed_samples = self.processed_samples.saturating_add(count);
        if self.processed_samples >= self.total_samples {
            return false;
        }
        if self.processed_samples < self.next_clock_check {
            return false;
        }
        self.next_clock_check = self
            .processed_samples
            .saturating_add(REPLAY_PROGRESS_CHECK_STRIDE);
        self.processed_samples == 1 || self.last_emit.elapsed() >= REPLAY_PROGRESS_MIN_INTERVAL
    }

    fn update(&mut self, output_samples: u64, filtered_stack_samples: u64) {
        self.emit(output_samples, filtered_stack_samples, false);
        self.last_emit = Instant::now();
    }

    fn finish(&mut self, output_samples: u64, filtered_stack_samples: u64) {
        self.processed_samples = self.total_samples;
        self.emit(output_samples, filtered_stack_samples, true);
    }

    pub(super) fn cancel(&self, output_samples: u64, filtered_stack_samples: u64) {
        self.emit(output_samples, filtered_stack_samples, true);
    }

    fn complete_processing(&mut self, output_samples: u64, filtered_stack_samples: u64) {
        self.processed_samples = self.total_samples;
        self.emit(output_samples, filtered_stack_samples, false);
    }

    fn emit(&self, output_samples: u64, filtered_stack_samples: u64, finished: bool) {
        let Some(callback) = self.callback else {
            return;
        };

        callback(PerfReplayProgressSnapshot {
            processed_samples: self.processed_samples.min(self.total_samples),
            total_samples: self.total_samples,
            output_samples,
            filtered_stack_samples,
            finished,
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CachedPreparedStack {
    Rejected,
    Filtered,
    Prepared(PreparedStackId),
}

enum StackLookup {
    Cached(CachedPreparedStack),
    Resolved(FrameList),
}

fn resolve_frame_list(
    reader: &PerfSpoolReplayReader,
    symbolizer: &mut PerfSymbolizer,
    sample_stack: ReplaySampleStack<'_>,
    include_kernel: bool,
) -> Result<Option<FrameList>> {
    if !has_usable_stack_frames(reader.stack_frame_refs(sample_stack.sample.stack_id)?) {
        return Ok(None);
    }

    let mut frames = Vec::with_capacity(sample_stack.frames.len());
    symbolizer.for_each_replay_sample_stack_without_stack_cache(sample_stack, |frame| {
        if include_replay_frame(frame, include_kernel) {
            frames.push(convert_frame(frame));
        }
    });

    Ok((!frames.is_empty() && !should_filter_stack_sample(&frames))
        .then(|| FrameList::from_hybrid(frames)))
}

pub(super) fn include_replay_frame(frame: &ResolvedFrame, include_kernel: bool) -> bool {
    include_kernel
        || !matches!(frame, ResolvedFrame::Native(frame) if frame.kind == FrameKind::Kernel)
}

pub(super) fn has_usable_stack_frames<'a>(
    frames: impl IntoIterator<Item = &'a FrameRecord>,
) -> bool {
    frames
        .into_iter()
        .any(|frame| !frame.is_truncated_stack_marker())
}

pub(super) fn should_filter_stack_sample(frames: &[HybridFrame]) -> bool {
    frames.len() <= 3 && frames.iter().any(is_evaluator_trampoline_frame)
}

fn is_evaluator_trampoline_frame(frame: &HybridFrame) -> bool {
    match frame {
        HybridFrame::Native(frame) => frame
            .symbol()
            .is_some_and(|symbol| symbol.name.contains("trampoline_evaluator")),
        HybridFrame::Python(_) => false,
    }
}

fn convert_frame(frame: &ResolvedFrame) -> HybridFrame {
    match frame {
        ResolvedFrame::Python(frame) => HybridFrame::Python(FrameInfo {
            file_name: Rc::clone(&frame.file_name),
            location: LocationInfo {
                lineno: frame.location.lineno,
                end_lineno: frame.location.end_lineno,
                column: frame.location.column,
                end_column: frame.location.end_column,
            },
            func_name: Rc::clone(&frame.func_name),
            opcode: frame.opcode,
            entry_frame: Default::default(),
            basename_start: u32::try_from(chronon_process::basename_start(&frame.file_name))
                .unwrap_or(u32::MAX),
        }),
        ResolvedFrame::Native(frame) => HybridFrame::Native(convert_native_frame(frame)),
    }
}

pub(super) fn convert_native_frame(frame: &stackpulse::NativeFrame) -> ChrononNativeFrame {
    let resolution = frame
        .symbol
        .as_ref()
        .map(|symbol| convert_native_symbol(symbol).into())
        .or_else(|| {
            (frame.kind == FrameKind::Kernel).then(|| kernel_fallback_symbol(frame.pc).into())
        })
        .map_or(
            chronon_unwind::NativeFrameResolution::Unknown,
            chronon_unwind::NativeFrameResolution::Symbol,
        );

    ChrononNativeFrame {
        pc: frame.pc,
        resolution,
        is_python_runtime: frame.is_python_runtime
            || frame.flags.contains(FrameFlags::PYTHON_RUNTIME),
        kind: match frame.kind {
            FrameKind::Kernel => ChrononNativeFrameKind::Kernel,
            FrameKind::Python | FrameKind::Native | FrameKind::Unknown => {
                ChrononNativeFrameKind::Native
            }
            _ => ChrononNativeFrameKind::Native,
        },
    }
}

fn convert_native_symbol(symbol: &stackpulse::NativeSymbol) -> UnwindNativeSymbol {
    let source = UnwindSourceLocation {
        file: symbol.source.file.clone(),
        line: symbol.source.line,
        column: symbol.source.column,
        function_start_line: symbol.source.function_start_line,
        function_start_column: symbol.source.function_start_column,
    };
    if symbol.should_ignore {
        UnwindNativeSymbol::python_runtime(
            Rc::clone(&symbol.name),
            source,
            Rc::clone(&symbol.module),
            symbol.offset,
        )
    } else {
        UnwindNativeSymbol::new(
            Rc::clone(&symbol.name),
            source,
            Rc::clone(&symbol.module),
            symbol.offset,
        )
    }
}

fn kernel_fallback_symbol(pc: u64) -> UnwindNativeSymbol {
    UnwindNativeSymbol::new("[kernel]", UnwindSourceLocation::default(), "[kernel]", pc)
}

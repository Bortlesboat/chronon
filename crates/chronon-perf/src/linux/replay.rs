//! Processing for a growing StackPulse spool.

use super::*;

/// Converts resolved StackPulse samples into collector-specific stack IDs.
///
/// Stack IDs belong to the collector's current stack table. When that table
/// reaches its limit, the engine clears both its collector state and the
/// StackPulse cache before it prepares another stack.
pub(super) struct ReplayEngine {
    collector: PreparedReplay,
    frame_cache: FxHashMap<FrameKey, HybridFrame>,
    prepared_stack_count: usize,
    filtered_stack_samples: u64,
    include_kernel: bool,
    thread_names: chronon_process::state::ThreadNameCache,
}

impl ReplayEngine {
    pub(super) fn new(collector: PreparedReplay, include_kernel: bool) -> Self {
        Self {
            collector,
            frame_cache: FxHashMap::default(),
            prepared_stack_count: 0,
            filtered_stack_samples: 0,
            include_kernel,
            thread_names: Default::default(),
        }
    }

    pub(super) fn process_stack<'a>(
        &mut self,
        batch: &mut CachedBatch<'a, CachedPreparedStack>,
        sample: Sample<'a>,
        timestamp_us: u64,
    ) -> Result<()> {
        if let Some(name) = self.thread_names.refresh(
            chronon_process::Pid::from_raw(sample.pid().get()),
            chronon_process::NativeThreadId::try_from(u64::from(sample.tid()))?,
        ) {
            self.collector
                .set_thread_name(sample.pid().get(), u64::from(sample.tid()), name)?;
        }
        let entry = batch.entry(sample.stack())?;
        let entry = match entry {
            StackEntry::Vacant(entry)
                if self.prepared_stack_count >= LIVE_REPLAY_STACK_CACHE_LIMIT =>
            {
                // CachedPreparedStack contains collector-owned IDs. Clear both
                // caches together so no old ID can reach the new stack table.
                let stack = entry.into_stack();
                self.reset_stack_cache(batch)?;
                batch.entry(stack)?
            }
            entry => entry,
        };
        let (cached_stack, prepared_sample) = match entry {
            StackEntry::Occupied(&cached) => {
                if cached == CachedPreparedStack::Rejected {
                    self.filtered_stack_samples += 1;
                    return Ok(());
                }
                let Some(prepared_sample) = self.collector.prepare_sample(
                    sample.pid().get(),
                    u64::from(sample.tid()),
                    timestamp_us,
                    ThreadStatus::ON_CPU | ThreadStatus::UNKNOWN,
                )?
                else {
                    return Ok(());
                };
                (cached, prepared_sample)
            }
            StackEntry::Vacant(entry) => {
                if self.frame_cache.len() >= LIVE_CONVERTED_FRAME_CACHE_LIMIT {
                    // Converted frames are independent of collector stack IDs,
                    // so this cache can reset on its own.
                    self.frame_cache.clear();
                }
                let resolved = entry.resolve()?;
                let Some(frames) = resolve_frame_list(
                    resolved.stack(),
                    self.include_kernel,
                    &mut self.frame_cache,
                ) else {
                    resolved.insert(CachedPreparedStack::Rejected);
                    self.filtered_stack_samples += 1;
                    return Ok(());
                };
                let Some(prepared_sample) = self.collector.prepare_sample(
                    sample.pid().get(),
                    u64::from(sample.tid()),
                    timestamp_us,
                    ThreadStatus::ON_CPU | ThreadStatus::UNKNOWN,
                )?
                else {
                    return Ok(());
                };
                let prepared = self.collector.prepare_stack(&frames)?;
                self.prepared_stack_count += usize::from(prepared.is_some());
                let cached =
                    prepared.map_or(CachedPreparedStack::Filtered, CachedPreparedStack::Prepared);
                (*resolved.insert(cached), prepared_sample)
            }
        };
        let CachedPreparedStack::Prepared(stack) = cached_stack else {
            return Ok(());
        };
        self.collector.collect_sample(stack, prepared_sample)?;
        Ok(())
    }

    pub(super) fn flush(&mut self) -> Result<()> {
        self.collector.flush()?;
        Ok(())
    }

    fn reset_stack_cache(
        &mut self,
        batch: &mut CachedBatch<'_, CachedPreparedStack>,
    ) -> Result<()> {
        self.collector.reset_stacks()?;
        batch.clear_cache();
        self.prepared_stack_count = 0;
        Ok(())
    }

    pub(super) fn sample_count(&self) -> u64 {
        self.collector.sample_count()
    }

    pub(super) fn local_sample_count(&self) -> Option<u64> {
        self.collector.local_sample_count()
    }

    pub(super) fn filtered_stack_samples(&self) -> u64 {
        self.filtered_stack_samples
    }

    pub(super) fn finish(mut self, output: &str) -> Result<()> {
        self.flush()?;
        drop(self.frame_cache);
        self.collector
            .finish()
            .map_err(|err| output_error(output, err))
    }
}

fn output_error(
    output: &str,
    err: impl std::error::Error + Send + Sync + 'static,
) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(PerfOutputError::new(output, Box::new(err)))
}

pub(super) fn remove_stale_output(output: &str) -> Result<()> {
    match std::fs::remove_file(output) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(output_error(output, err)),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Replay result stored with a resolved StackPulse stack.
pub(super) enum CachedPreparedStack {
    /// The resolved stack had no usable frames.
    Rejected,
    /// The output collector chose not to prepare the stack.
    Filtered,
    /// Collector stack ID valid until the next stack-table reset.
    Prepared(PreparedStackId),
}

fn resolve_frame_list(
    resolved: &ResolvedStack<'_>,
    include_kernel: bool,
    frame_cache: &mut FxHashMap<FrameKey, HybridFrame>,
) -> Option<FrameList> {
    let mut frames = Vec::with_capacity(resolved.len());
    let mut has_usable_frame = false;
    for (frame_id, frame) in resolved.iter() {
        // A truncation marker may be kept for output, but it cannot make an
        // otherwise empty stack valid by itself.
        has_usable_frame |= !matches!(frame, ResolvedFrame::TruncatedStack);
        if include_replay_frame(frame, include_kernel) {
            let frame = if resolved.is_cacheable() {
                frame_cache
                    .entry(frame_id)
                    .or_insert_with(|| convert_frame(frame))
                    .clone()
            } else {
                convert_frame(frame)
            };
            frames.push(frame);
        }
    }
    (has_usable_frame && !frames.is_empty() && !should_filter_stack_sample(&frames))
        .then(|| FrameList::from_hybrid(frames))
}

pub(super) fn include_replay_frame(frame: &ResolvedFrame, include_kernel: bool) -> bool {
    include_kernel
        || !matches!(frame, ResolvedFrame::Native(frame) if frame.address_space == AddressSpace::Kernel)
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

pub(super) fn convert_frame(frame: &ResolvedFrame) -> HybridFrame {
    match frame {
        ResolvedFrame::Python(frame) => HybridFrame::Python(FrameInfo {
            file_name: Rc::clone(frame.file_name_rc()),
            location: LocationInfo {
                lineno: python_position(frame.location.line),
                end_lineno: python_position(frame.location.end_line),
                column: python_position(frame.location.column),
                end_column: python_position(frame.location.end_column),
            },
            func_name: Rc::clone(&frame.func_name),
            opcode: frame.opcode,
            entry_frame: Default::default(),
            basename_start: u32::try_from(chronon_process::basename_start(frame.file_name()))
                .unwrap_or(u32::MAX),
        }),
        ResolvedFrame::Native(frame) => HybridFrame::Native(convert_native_frame(frame)),
        ResolvedFrame::TruncatedStack => HybridFrame::Native(ChrononNativeFrame {
            pc: 0,
            resolution: chronon_process::NativeFrameResolution::Symbol(
                UnwindNativeSymbol::new(
                    "<stack truncated>",
                    UnwindSourceLocation::default(),
                    "",
                    0,
                )
                .into(),
            ),
            is_python_runtime: false,
            kind: ChrononNativeFrameKind::Native,
        }),
    }
}

fn python_position(position: Option<u32>) -> i32 {
    position
        .and_then(|value| i32::try_from(value).ok())
        .unwrap_or(-1)
}

pub(super) fn convert_native_frame(frame: &StackpulseNativeFrame) -> ChrononNativeFrame {
    let resolution = frame
        .symbol
        .as_ref()
        .map(|symbol| convert_native_symbol(symbol, frame).into())
        .or_else(|| {
            (frame.address_space == AddressSpace::Kernel)
                .then(|| kernel_fallback_symbol(frame.pc).into())
        })
        .map_or(
            chronon_process::NativeFrameResolution::Unknown,
            chronon_process::NativeFrameResolution::Symbol,
        );

    ChrononNativeFrame {
        pc: frame.pc,
        resolution,
        is_python_runtime: frame.is_python_runtime(),
        kind: match frame.address_space {
            AddressSpace::Kernel => ChrononNativeFrameKind::Kernel,
            AddressSpace::User => ChrononNativeFrameKind::Native,
        },
    }
}

fn convert_native_symbol(
    symbol: &StackpulseNativeSymbol,
    frame: &StackpulseNativeFrame,
) -> UnwindNativeSymbol {
    let source = UnwindSourceLocation {
        file: symbol.source.file.clone(),
        line: symbol.source.line,
        column: symbol.source.column,
        function_start_line: symbol.source.function_start_line,
        function_start_column: symbol.source.function_start_column,
    };
    let name = if frame.origin == stackpulse::profile::SymbolOrigin::GdbJit {
        chronon_native_engine::demangle_symbol(symbol.name()).into()
    } else {
        Rc::clone(symbol.name_rc())
    };
    let mut converted =
        UnwindNativeSymbol::new(name, source, Rc::clone(&symbol.module), symbol.offset);
    converted.is_python_runtime = frame.is_python_runtime();
    converted.hidden_by_default = symbol.is_hidden_by_default();
    converted
}

fn kernel_fallback_symbol(pc: u64) -> UnwindNativeSymbol {
    UnwindNativeSymbol::new("[kernel]", UnwindSourceLocation::default(), "[kernel]", pc)
}

//! Core native unwinding engine independent from module-discovery backends.

use crate::types::RawNativeFrame;
use crate::FramehopSectionData;
use crate::{
    NativeConfig, NativeFrame, NativeStack, NativeUnwindFallbackKind, NativeUnwindStopReason,
    NativeUnwinderStats, RawNativeStack, SymModule, SymbolizerWrapper, SymbolsRc,
};
use chronon_process::capture::CapturedState;
use chronon_process::CapturedRegs;
use framehop::{
    DwarfUnwinderError, FrameAddress, FramePointerFallbackReason, Unwinder, UnwinderError,
    UnwinderWithDetails,
};
use rustc_hash::FxHashSet as HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const FRAMEHOP_CACHE_SHARDS: usize = 8;

fn classify_framehop_error(error: framehop::Error) -> crate::NativeFramehopErrorKind {
    match error {
        framehop::Error::CouldNotReadStack(_) => crate::NativeFramehopErrorKind::CouldNotReadStack,
        framehop::Error::FramepointerUnwindingMovedBackwards => {
            crate::NativeFramehopErrorKind::FramepointerUnwindingMovedBackwards
        }
        framehop::Error::DidNotAdvance => crate::NativeFramehopErrorKind::DidNotAdvance,
        framehop::Error::IntegerOverflow => crate::NativeFramehopErrorKind::IntegerOverflow,
        framehop::Error::ReturnAddressIsNull => crate::NativeFramehopErrorKind::ReturnAddressIsNull,
    }
}

fn classify_framehop_fallback(reason: FramePointerFallbackReason) -> NativeUnwindFallbackKind {
    match reason {
        FramePointerFallbackReason::NoModule => NativeUnwindFallbackKind::NoModule,
        FramePointerFallbackReason::UnwindInfo(error) => match error {
            UnwinderError::CompactUnwindInfo(_) => NativeUnwindFallbackKind::CompactUnwindInfo,
            UnwinderError::Dwarf(error) => match error {
                DwarfUnwinderError::FdeFromOffsetFailed(_) => {
                    NativeUnwindFallbackKind::DwarfFdeRead
                }
                DwarfUnwinderError::UnwindInfoForAddressFailed(_) => {
                    NativeUnwindFallbackKind::DwarfUnwindInfo
                }
                DwarfUnwinderError::StackPointerMovedBackwards => {
                    NativeUnwindFallbackKind::DwarfStackPointerMovedBackwards
                }
                DwarfUnwinderError::DidNotAdvance => NativeUnwindFallbackKind::DwarfDidNotAdvance,
                DwarfUnwinderError::CouldNotRecoverCfa => {
                    NativeUnwindFallbackKind::DwarfCouldNotRecoverCfa
                }
                DwarfUnwinderError::CouldNotRecoverReturnAddress => {
                    NativeUnwindFallbackKind::DwarfCouldNotRecoverReturnAddress
                }
                DwarfUnwinderError::CouldNotRecoverFramePointer => {
                    NativeUnwindFallbackKind::DwarfCouldNotRecoverFramePointer
                }
            },
            UnwinderError::Pe(_) => NativeUnwindFallbackKind::PeUnwindInfo,
            UnwinderError::NoDwarfData => NativeUnwindFallbackKind::NoDwarfData,
            UnwinderError::NoModuleUnwindData => NativeUnwindFallbackKind::NoModuleUnwindData,
            UnwinderError::EhFrameHdrCouldNotFindAddress => {
                NativeUnwindFallbackKind::EhFrameHdrLookup
            }
            UnwinderError::DwarfCfiIndexCouldNotFindAddress => {
                NativeUnwindFallbackKind::DwarfCfiIndexLookup
            }
        },
    }
}

/// Framehop modules attached on-demand for an address, paired with the
/// owning library path so they can be tracked per-path.
type InjectedModules = (PathBuf, Box<[framehop::Module<FramehopSectionData>]>);

/// Trim a bootstrap suffix without emptying an all-bootstrap stack.
fn trim_native_bootstrap_suffix(frames: &mut Vec<NativeFrame>) {
    let Some(outer_bootstrap) = frames.iter().rposition(|frame| frame.symbol().is_some()) else {
        return;
    };
    if !frames[outer_bootstrap].is_native_bootstrap() {
        return;
    }

    if let Some(index) = frames[..outer_bootstrap]
        .iter()
        .rposition(|frame| !frame.is_native_bootstrap())
    {
        frames.truncate(index + 1);
    }
}

#[doc(hidden)]
/// Receives symbolized frames without an intermediate stack allocation.
///
/// `reserve_frames` is called once before `push_frame`. Input indices are
/// monotonic and contiguous. Inline frames repeat the index of their raw input
/// frame, and an unresolved input still produces one output frame.
pub trait SymbolizedNativeFrameSink {
    /// Reserve space for at least the raw input frame count.
    fn reserve_frames(&mut self, frame_count: usize);
    /// Add one resolved or unresolved output frame for an input position.
    fn push_frame(&mut self, input_index: usize, frame: NativeFrame);
}

impl SymbolizedNativeFrameSink for Vec<NativeFrame> {
    fn reserve_frames(&mut self, frame_count: usize) {
        self.reserve(frame_count);
    }

    fn push_frame(&mut self, _input_index: usize, frame: NativeFrame) {
        self.push(frame);
    }
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
use std::sync::OnceLock;

#[cfg(target_arch = "x86_64")]
use framehop::x86_64::{CacheX86_64, UnwinderX86_64};
#[cfg(target_arch = "x86_64")]
type FramehopUnwinder = UnwinderX86_64<FramehopSectionData>;
#[cfg(target_arch = "x86_64")]
type FramehopCache = CacheX86_64;

#[cfg(target_arch = "aarch64")]
use framehop::aarch64::{CacheAarch64, PtrAuthMask, UnwinderAarch64};
#[cfg(target_arch = "aarch64")]
type FramehopUnwinder = UnwinderAarch64<FramehopSectionData>;
#[cfg(target_arch = "aarch64")]
type FramehopCache = CacheAarch64;
type FramehopUnwindRegs = <FramehopUnwinder as Unwinder>::UnwindRegs;

/// Core native unwinder that operates on captured state and pluggable module metadata.
pub struct NativeUnwinderCore {
    unwinder: FramehopUnwinder,
    caches: Box<[FramehopCache]>,
    jit: Option<Box<JitUnwindState>>,

    config: NativeConfig,
    stats: NativeUnwinderStats,
    /// `(owning_path, avma_start)` for each loaded framehop module.
    /// `None` is used by callers that always full-replace (macOS, core)
    /// and never need selective removal by path.
    tracked_modules: Vec<(Option<Arc<PathBuf>>, u64)>,
}

struct JitUnwindState {
    unwinder: FramehopUnwinder,
    modules: std::collections::BTreeMap<u64, (u64, PathBuf)>,
    #[cfg(target_os = "linux")]
    stats_before_attempt: NativeUnwinderStats,
    refresh_address: Option<u64>,
}

#[doc(hidden)]
/// Owns symbol state and reuses batch buffers across samples.
pub struct NativeStackSymbolizer {
    symbolizer: Box<SymbolizerWrapper>,
    addr_buf: Vec<u64>,
    symbols_buf: Vec<SymbolsRc>,
}

impl NativeStackSymbolizer {
    fn from_wrapper(symbolizer: SymbolizerWrapper) -> Self {
        Self {
            symbolizer: Box::new(symbolizer),
            addr_buf: Vec::new(),
            symbols_buf: Vec::new(),
        }
    }

    #[cfg(target_os = "linux")]
    fn try_make_symbolizer(
        process: &chronon_process::LinuxProcess,
        config: &NativeConfig,
    ) -> crate::Result<SymbolizerWrapper> {
        let mut symbolizer =
            SymbolizerWrapper::with_process_config(process.clone(), config.symbolization_mode)?;
        symbolizer.set_include_inlines(config.inline_frames);
        Ok(symbolizer)
    }

    #[cfg(target_os = "macos")]
    fn try_make_symbolizer(pid: i32, config: &NativeConfig) -> crate::Result<SymbolizerWrapper> {
        let mut sym = SymbolizerWrapper::new_with_config(pid as u32, config.symbolization_mode)?;
        sym.set_include_inlines(config.inline_frames);
        Ok(sym)
    }

    #[cfg(target_os = "linux")]
    pub fn new(pid: i32, config: NativeConfig) -> crate::Result<Self> {
        Self::with_process(
            chronon_process::LinuxProcess::without_liveness_check(pid),
            config,
        )
    }

    #[cfg(target_os = "linux")]
    pub fn with_process(
        process: chronon_process::LinuxProcess,
        config: NativeConfig,
    ) -> crate::Result<Self> {
        Ok(Self::from_wrapper(Self::try_make_symbolizer(
            &process, &config,
        )?))
    }

    #[cfg(target_os = "macos")]
    pub fn new(pid: i32, config: NativeConfig) -> crate::Result<Self> {
        Ok(Self::from_wrapper(Self::try_make_symbolizer(pid, &config)?))
    }

    pub fn set_symbol_modules(&mut self, sym_modules: Vec<SymModule>) {
        self.symbolizer.set_modules(sym_modules);
    }

    pub fn reset_symbol_modules(&mut self, sym_modules: Vec<SymModule>) {
        self.symbolizer.reset_modules(sym_modules);
    }

    pub fn update_symbol_modules_for_path(&mut self, path: &Path, sym_modules: Box<[SymModule]>) {
        self.symbolizer.update_modules_for_path(path, sym_modules);
    }

    #[cfg(target_os = "linux")]
    #[doc(hidden)]
    /// Replace the complete GDB JIT symbol snapshot.
    ///
    /// An empty vector removes all JIT symbols. Replacement also invalidates
    /// address-level JIT resolutions because code addresses may be reused.
    pub fn set_jit_symbols(&mut self, symbols: Vec<crate::JitSymbol>) {
        self.symbolizer.set_jit_symbols(symbols);
    }

    /// Discard all cached symbolization state for the supplied module paths.
    pub fn invalidate_symbol_paths<'a>(&mut self, paths: impl IntoIterator<Item = &'a Path>) {
        self.symbolizer.invalidate_paths(paths);
    }

    /// Symbolize an already-unwound native stack.
    /// Removes the outer native bootstrap suffix.
    #[must_use]
    pub fn symbolize_stack(
        &mut self,
        stack: RawNativeStack,
        stats: &mut NativeUnwinderStats,
    ) -> NativeStack {
        let RawNativeStack {
            frames,
            stop_reason,
        } = stack;
        let mut output = Vec::new();
        self.symbolize_frames_into(frames, &mut output, stats);
        trim_native_bootstrap_suffix(&mut output);
        NativeStack::new(output, stop_reason)
    }

    /// Symbolize raw frames directly into a caller-owned output.
    /// Symbolizes raw frames without filtering runtime or bootstrap frames.
    #[doc(hidden)]
    pub fn symbolize_frames_into(
        &mut self,
        frames: Vec<RawNativeFrame>,
        sink: &mut impl SymbolizedNativeFrameSink,
        stats: &mut NativeUnwinderStats,
    ) {
        let symbolizer = &mut self.symbolizer;

        self.addr_buf.clear();
        self.addr_buf.extend(frames.iter().map(|frame| frame.pc));

        stats.record_sample();
        symbolizer.symbolize_batch_into(&self.addr_buf, &mut self.symbols_buf);
        debug_assert_eq!(self.symbols_buf.len(), frames.len());
        sink.reserve_frames(
            self.symbols_buf
                .iter()
                .map(|symbols| symbols.len().max(1))
                .sum(),
        );
        let mut resolved = 0;
        let mut failures = 0;
        for (input_index, (frame, symbols)) in frames
            .into_iter()
            .zip(self.symbols_buf.drain(..))
            .enumerate()
        {
            if symbols.is_empty() {
                // Preserve one output for an unresolved input and attach its module if safe.
                failures += 1;
                let resolution = symbolizer
                    .module_for_address(frame.pc)
                    .map_or(crate::NativeFrameResolution::Unknown, |module| {
                        crate::NativeFrameResolution::Module(module)
                    });
                sink.push_frame(
                    input_index,
                    NativeFrame {
                        pc: frame.pc,
                        resolution,
                        is_python_runtime: frame.is_python_runtime,
                        kind: crate::NativeFrameKind::Native,
                    },
                );
                continue;
            }
            resolved += symbols.len() as u64;
            symbols.emit_symbols(|symbol| {
                sink.push_frame(
                    input_index,
                    NativeFrame {
                        pc: frame.pc,
                        resolution: crate::NativeFrameResolution::Symbol(symbol),
                        is_python_runtime: frame.is_python_runtime,
                        kind: crate::NativeFrameKind::Native,
                    },
                );
            });
        }
        stats.record_symbols(resolved, failures);
    }
}

impl NativeUnwinderCore {
    #[must_use]
    pub fn new(config: NativeConfig) -> Self {
        Self {
            unwinder: FramehopUnwinder::new(),
            jit: None,
            caches: make_framehop_caches(),
            config,
            stats: NativeUnwinderStats::default(),
            tracked_modules: Vec::new(),
        }
    }

    #[must_use]
    /// Applies configured runtime filtering, symbolization, and bootstrap trimming.
    pub fn process_stack(
        &mut self,
        symbolizer: &mut NativeStackSymbolizer,
        mut stack: RawNativeStack,
    ) -> NativeStack {
        if self.config.hide_python_runtime {
            stack.frames.retain(|frame| !frame.is_python_runtime);
        }
        symbolizer.symbolize_stack(stack, &mut self.stats)
    }

    #[doc(hidden)]
    /// Emits symbolized frames without applying stack-level filtering or trimming.
    pub fn process_frames_into(
        &mut self,
        symbolizer: &mut NativeStackSymbolizer,
        frames: Vec<RawNativeFrame>,
        sink: &mut impl SymbolizedNativeFrameSink,
    ) {
        symbolizer.symbolize_frames_into(frames, sink, &mut self.stats);
    }

    #[must_use]
    pub fn config(&self) -> &NativeConfig {
        &self.config
    }

    #[must_use]
    pub fn stats(&self) -> &NativeUnwinderStats {
        &self.stats
    }

    /// Record that the native module map was refreshed (mappings changed).
    pub fn record_module_refresh(&mut self) {
        self.stats.record_module_refresh();
    }

    /// Merge counters completed by a separate deferred symbolization pass.
    ///
    /// Frame, module-refresh, and fallback counters stay with the capture pass
    /// and are not merged here.
    pub fn record_deferred_symbolization(&mut self, stats: &NativeUnwinderStats) {
        // Deferred work owns separate counters until the result joins this unwinder.
        self.stats.record_deferred_symbolization(stats);
    }

    /// Clear all framehop modules then add `modules`. Used by macOS and
    /// core-file paths that always reload everything; the path is left
    /// untracked because these callers never selectively remove by path.
    pub fn replace_framehop_modules(
        &mut self,
        modules: Vec<framehop::Module<FramehopSectionData>>,
    ) {
        self.clear_framehop_modules();
        for module in modules {
            self.tracked_modules.push((None, module.avma_range().start));
            self.unwinder.add_module(module);
        }
    }

    /// Remove only the framehop modules whose owning path is in `paths`.
    /// Live Linux refresh uses this to preserve lazy-attached metadata for
    /// unchanged libraries across `/proc/<pid>/maps` refreshes.
    pub fn remove_framehop_modules_for_paths(&mut self, paths: &HashSet<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let mut i = 0;
        while i < self.tracked_modules.len() {
            let matches = self.tracked_modules[i]
                .0
                .as_ref()
                .is_some_and(|p| paths.contains(p.as_ref()));
            if matches {
                let (_, start) = self.tracked_modules.swap_remove(i);
                self.unwinder.remove_module(start);
            } else {
                i += 1;
            }
        }
    }

    /// Install registered code independently of overlapping ordinary mappings.
    #[cfg(target_os = "linux")]
    pub(crate) fn add_jit_modules_for_path(
        &mut self,
        path: PathBuf,
        modules: Box<[framehop::Module<FramehopSectionData>]>,
    ) {
        if modules.is_empty() {
            return;
        }
        let jit = self.jit.get_or_insert_with(|| {
            Box::new(JitUnwindState {
                unwinder: FramehopUnwinder::new(),
                modules: std::collections::BTreeMap::new(),
                stats_before_attempt: NativeUnwinderStats::default(),
                refresh_address: None,
            })
        });
        for module in modules {
            let range = module.avma_range();
            jit.modules.insert(range.start, (range.end, path.clone()));
            jit.unwinder.remove_module(range.start);
            jit.unwinder.add_module(module);
        }
    }

    /// Retire generated code without removing the ordinary mapping beneath it.
    #[cfg(target_os = "linux")]
    pub(crate) fn remove_jit_modules_for_paths(&mut self, paths: &HashSet<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let Some(jit) = &mut self.jit else {
            return;
        };
        jit.modules.retain(|&start, (_, path)| {
            if paths.contains(path) {
                jit.unwinder.remove_module(start);
                false
            } else {
                true
            }
        });
    }

    fn is_jit_address(&self, address: u64) -> bool {
        self.jit.as_ref().is_some_and(|jit| {
            jit.modules
                .range(..=address)
                .next_back()
                .is_some_and(|(_, (end, _))| address < *end)
        })
    }

    fn request_jit_refresh(&mut self, address: u64) {
        if let Some(jit) = &mut self.jit {
            jit.refresh_address.get_or_insert(address);
        }
    }

    fn clear_framehop_modules(&mut self) {
        self.jit = None;
        for (_, start) in self.tracked_modules.drain(..) {
            self.unwinder.remove_module(start);
        }
    }

    fn add_framehop_modules_for_path(
        &mut self,
        path: PathBuf,
        modules: Box<[framehop::Module<FramehopSectionData>]>,
    ) {
        let path = Arc::new(path);
        for module in modules {
            self.tracked_modules
                .push((Some(Arc::clone(&path)), module.avma_range().start));
            self.unwinder.add_module(module);
        }
    }

    /// Unwinds one captured stack using the modules that are already loaded.
    pub fn unwind_captured_raw<F>(
        &mut self,
        captured: &mut CapturedState,
        is_python_runtime: F,
    ) -> crate::Result<RawNativeStack>
    where
        F: FnMut(u64) -> bool,
    {
        self.unwind_captured_raw_lazy(captured, |_| None, is_python_runtime)
    }

    /// Unwinds one capture and asks `inject_modules` before each frame lookup.
    ///
    /// The result starts with the captured instruction pointer. Caller frames
    /// use return-address lookup semantics.
    pub fn unwind_captured_raw_lazy<M, F>(
        &mut self,
        captured: &mut CapturedState,
        inject_modules: M,
        is_python_runtime: F,
    ) -> crate::Result<RawNativeStack>
    where
        M: FnMut(u64) -> Option<InjectedModules>,
        F: FnMut(u64) -> bool,
    {
        let regs = captured.regs;
        let mut read_fn = |address| captured.stack.read_u64(address).ok_or(());
        self.unwind_with_memory_reader_raw_lazy(
            &regs,
            &mut read_fn,
            inject_modules,
            is_python_runtime,
        )
    }

    /// Unwinds captured registers through a caller-supplied stack word reader.
    pub fn unwind_with_memory_reader_raw_lazy<R, E, M, F>(
        &mut self,
        regs: &CapturedRegs,
        read_fn: &mut R,
        mut inject_modules: M,
        mut is_python_runtime: F,
    ) -> crate::Result<RawNativeStack>
    where
        R: FnMut(u64) -> std::result::Result<u64, E>,
        M: FnMut(u64) -> Option<InjectedModules>,
        F: FnMut(u64) -> bool,
    {
        if let Some(jit) = &mut self.jit {
            jit.refresh_address = None;
            #[cfg(target_os = "linux")]
            if !jit.modules.is_empty() {
                jit.stats_before_attempt = self.stats;
            }
        }
        let (pc, regs) = Self::convert_regs(regs)?;
        Ok(self.unwind_with_reader_raw_lazy(
            pc,
            regs,
            read_fn,
            &mut inject_modules,
            &mut is_python_runtime,
        ))
    }

    /// The first known JIT frame that failed or needed frame-pointer fallback.
    #[cfg(target_os = "linux")]
    pub(crate) fn jit_refresh_address(&self) -> Option<u64> {
        self.jit.as_ref().and_then(|jit| jit.refresh_address)
    }

    /// Retry the preceding capture after its JIT rules changed.
    /// Replace the first attempt's diagnostics with those of the retry.
    #[cfg(target_os = "linux")]
    pub(crate) fn retry_with_memory_reader_raw_lazy<R, E, M, F>(
        &mut self,
        regs: &CapturedRegs,
        read_fn: &mut R,
        inject_modules: M,
        is_python_runtime: F,
    ) -> crate::Result<RawNativeStack>
    where
        R: FnMut(u64) -> std::result::Result<u64, E>,
        M: FnMut(u64) -> Option<InjectedModules>,
        F: FnMut(u64) -> bool,
    {
        if let Some(jit) = &self.jit {
            self.stats = jit.stats_before_attempt;
        }
        self.unwind_with_memory_reader_raw_lazy(regs, read_fn, inject_modules, is_python_runtime)
    }

    /// Manual unwind loop (not `iter_frames`) so callers can register framehop
    /// modules between frames for lazy metadata loading.
    fn unwind_with_reader_raw_lazy<R, E, M, F>(
        &mut self,
        pc: u64,
        mut regs: FramehopUnwindRegs,
        read_fn: &mut R,
        inject_modules: &mut M,
        is_python_runtime: &mut F,
    ) -> RawNativeStack
    where
        R: FnMut(u64) -> std::result::Result<u64, E>,
        M: FnMut(u64) -> Option<InjectedModules>,
        F: FnMut(u64) -> bool,
    {
        let max_frames = self.config.max_frames.get();
        let mut frames = Vec::with_capacity(max_frames.min(128));
        let mut frame_addr = FrameAddress::InstructionPointer(pc);
        let mut stop_reason = NativeUnwindStopReason::Complete;

        loop {
            if frames.len() >= max_frames {
                stop_reason = NativeUnwindStopReason::MaxFrames;
                break;
            }

            let addr = frame_addr.address_for_lookup();
            let is_jit = self.is_jit_address(addr);
            if !is_jit {
                if let Some((path, modules)) = inject_modules(addr) {
                    self.add_framehop_modules_for_path(path, modules);
                }
            }
            frames.push(RawNativeFrame {
                pc: addr,
                stack_pointer: regs.sp(),
                is_python_runtime: is_python_runtime(addr),
            });

            let shard = framehop_cache_shard(addr);
            let mut read_stack = |address| read_fn(address).map_err(|_| ());
            let unwinder = if is_jit {
                &self
                    .jit
                    .as_ref()
                    .expect("known JIT address has state")
                    .unwinder
            } else {
                &self.unwinder
            };
            match unwinder.unwind_frame_with_details(
                frame_addr,
                &mut regs,
                &mut self.caches[shard],
                &mut read_stack,
            ) {
                Ok(outcome) => {
                    if is_jit && outcome.fallback_reason().is_some() {
                        self.request_jit_refresh(addr);
                    }
                    let Some(return_address) = outcome.return_address() else {
                        // No return address is the normal end of a complete stack.
                        break;
                    };
                    match FrameAddress::from_return_address(return_address) {
                        Some(next) => {
                            // Count only fallbacks that produced a usable caller frame.
                            if let Some(reason) = outcome.fallback_reason() {
                                self.stats
                                    .record_unwind_fallback(classify_framehop_fallback(reason));
                            }
                            frame_addr = next;
                        }
                        None => {
                            if is_jit {
                                self.request_jit_refresh(addr);
                            }
                            stop_reason = NativeUnwindStopReason::FramehopError(
                                crate::NativeFramehopErrorKind::ReturnAddressIsNull,
                            );
                            break;
                        }
                    }
                }
                Err(error) => {
                    if is_jit {
                        self.request_jit_refresh(addr);
                    }
                    tracing::debug!(name: "Framehop unwind error", "framehop error after {} frames: {:?}", frames.len(), error);
                    stop_reason =
                        NativeUnwindStopReason::FramehopError(classify_framehop_error(error));
                    break;
                }
            }
        }

        self.stats.record_frames(frames.len() as u64);
        RawNativeStack {
            frames,
            stop_reason,
        }
    }

    #[cfg(target_arch = "x86_64")]
    fn convert_regs(regs: &CapturedRegs) -> crate::Result<(u64, FramehopUnwindRegs)> {
        match regs {
            CapturedRegs::X86_64(r) => {
                use framehop::x86_64::Reg;

                let mut unwind_regs = framehop::x86_64::UnwindRegsX86_64::new(r.rip, r.rsp, r.rbp);
                for (register, value) in [
                    (Reg::RAX, r.rax),
                    (Reg::RBX, r.rbx),
                    (Reg::RCX, r.rcx),
                    (Reg::RDX, r.rdx),
                    (Reg::RSI, r.rsi),
                    (Reg::RDI, r.rdi),
                    (Reg::R8, r.r8),
                    (Reg::R9, r.r9),
                    (Reg::R10, r.r10),
                    (Reg::R11, r.r11),
                    (Reg::R12, r.r12),
                    (Reg::R13, r.r13),
                    (Reg::R14, r.r14),
                    (Reg::R15, r.r15),
                ] {
                    unwind_regs.set(register, value);
                }
                Ok((r.rip, unwind_regs))
            }
            CapturedRegs::Aarch64(_) => Err(crate::Error::RegisterArchitectureMismatch {
                expected: "x86_64",
                actual: "aarch64",
            }),
        }
    }

    #[cfg(target_arch = "aarch64")]
    fn convert_regs(regs: &CapturedRegs) -> crate::Result<(u64, FramehopUnwindRegs)> {
        match regs {
            CapturedRegs::Aarch64(r) => {
                #[cfg(target_os = "macos")]
                let mask = ptr_auth_mask();
                #[cfg(not(target_os = "macos"))]
                let mask = PtrAuthMask(r.code_pointer_mask);
                let unwind_regs = framehop::aarch64::UnwindRegsAarch64::new_with_ptr_auth_mask(
                    mask, r.lr, r.sp, r.fp,
                );
                Ok((mask.strip_ptr_auth(r.pc), unwind_regs))
            }
            CapturedRegs::X86_64(_) => Err(crate::Error::RegisterArchitectureMismatch {
                expected: "aarch64",
                actual: "x86_64",
            }),
        }
    }
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn ptr_auth_mask() -> PtrAuthMask {
    static PTR_AUTH_MASK: OnceLock<PtrAuthMask> = OnceLock::new();

    *PTR_AUTH_MASK.get_or_init(|| {
        let mut value: i32 = 0;
        let mut size = std::mem::size_of::<i32>();
        let name = b"machdep.virtual_address_size\0";
        // SAFETY: `name` is a valid NUL-terminated sysctl name, `value` and `size`
        // are valid writable out-pointers for the duration of the call, and no
        // aliasing mutable references are created from the raw pointers.
        let bit_count = unsafe {
            libc::sysctlbyname(
                name.as_ptr().cast(),
                (&mut value as *mut i32).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };

        let addr_bits = if bit_count == 0 && (1..=64).contains(&value) {
            value as u32
        } else {
            // 47 address bits match the lowest common macOS arm64 address width.
            47
        };
        let mask_bits = 64 - addr_bits;
        PtrAuthMask(u64::MAX >> mask_bits)
    })
}

fn framehop_cache_shard(addr: u64) -> usize {
    // Framehop's internal rule cache is direct-mapped. Spread lookup addresses
    // across several independent caches via Fibonacci hashing (Knuth's
    // multiplicative constant) so repeated modulo collisions do not force DWARF
    // row parsing on every sample.
    const GOLDEN_RATIO_64: u64 = 0x9e37_79b9_7f4a_7c15;
    let mixed = (addr >> 4).wrapping_mul(GOLDEN_RATIO_64);
    ((mixed >> 56) as usize) % FRAMEHOP_CACHE_SHARDS
}

fn make_framehop_caches() -> Box<[FramehopCache]> {
    std::iter::repeat_with(FramehopCache::new)
        .take(FRAMEHOP_CACHE_SHARDS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn jit_state_is_lazy_and_empty_state_skips_retry_checkpoints() {
        let mut core = NativeUnwinderCore::new(NativeConfig::default());
        let regs = CapturedRegs::X86_64(chronon_process::X86_64Regs {
            rip: 0x1001,
            rsp: 0x3000,
            rbp: 0,
            rax: 0,
            rbx: 0,
            rcx: 0,
            rdx: 0,
            rsi: 0,
            rdi: 0,
            r8: 0,
            r9: 0,
            r10: 0,
            r11: 0,
            r12: 0,
            r13: 0,
            r14: 0,
            r15: 0,
        });
        let mut read = |_| Err::<u64, ()>(());
        core.unwind_with_memory_reader_raw_lazy(&regs, &mut read, |_| None, |_| false)
            .unwrap();
        assert!(core.jit.is_none());

        let path = PathBuf::from("[jit-test]");
        core.add_jit_modules_for_path(path.clone(), Box::default());
        assert!(core.jit.is_none());
        let module = framehop::Module::new(
            "jit-test".into(),
            0x1000..0x2000,
            0x1000,
            framehop::ExplicitModuleSectionInfo {
                base_svma: 0x1000,
                text_svma: Some(0x1000..0x2000),
                text: None,
                stubs_svma: None,
                stub_helper_svma: None,
                got_svma: None,
                unwind_info: None,
                eh_frame_svma: None,
                eh_frame: None,
                eh_frame_hdr_svma: None,
                eh_frame_hdr: None,
                debug_frame: None,
                text_segment_svma: None,
                text_segment: None,
            },
        );
        core.add_jit_modules_for_path(path.clone(), vec![module.clone()].into_boxed_slice());
        core.unwind_with_memory_reader_raw_lazy(&regs, &mut read, |_| None, |_| false)
            .unwrap();
        assert_eq!(core.jit_refresh_address(), Some(0x1001));
        let checkpoint_frames = core
            .jit
            .as_ref()
            .unwrap()
            .stats_before_attempt
            .frames_unwound();
        assert_eq!(checkpoint_frames, 1);

        core.remove_jit_modules_for_paths(&HashSet::from_iter([path.clone()]));
        assert!(core.jit.as_ref().unwrap().modules.is_empty());
        core.add_jit_modules_for_path(path.clone(), vec![module.clone()].into_boxed_slice());
        core.retry_with_memory_reader_raw_lazy(&regs, &mut read, |_| None, |_| false)
            .unwrap();
        assert_eq!(core.stats.frames_unwound(), 2);

        core.remove_jit_modules_for_paths(&HashSet::from_iter([path.clone()]));
        core.unwind_with_memory_reader_raw_lazy(&regs, &mut read, |_| None, |_| false)
            .unwrap();
        assert_eq!(core.jit_refresh_address(), None);
        assert_eq!(core.stats.frames_unwound(), 3);
        assert_eq!(
            core.jit
                .as_ref()
                .unwrap()
                .stats_before_attempt
                .frames_unwound(),
            checkpoint_frames
        );

        core.add_jit_modules_for_path(path, vec![module].into_boxed_slice());
        assert!(core.is_jit_address(0x1001));
        core.replace_framehop_modules(Vec::new());
        assert!(core.jit.is_none());
        assert!(!core.is_jit_address(0x1001));
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn counts_only_successful_frame_pointer_fallbacks() {
        let mut unwinder = NativeUnwinderCore::new(NativeConfig::default());
        let regs = framehop::x86_64::UnwindRegsX86_64::new(0x1000, 0x2000, 0x3000);
        let mut read_stack = |address| match address {
            0x3000 => Ok(0x4000),
            0x3008 => Ok(0x5000),
            _ => Err(()),
        };
        let mut inject_modules = |_| None;
        let mut is_python_runtime = |_| false;

        let stack = unwinder.unwind_with_reader_raw_lazy(
            0x1000,
            regs,
            &mut read_stack,
            &mut inject_modules,
            &mut is_python_runtime,
        );

        assert_eq!(stack.frames().len(), 2);
        assert_eq!(
            unwinder
                .stats()
                .unwind_fallback_count(NativeUnwindFallbackKind::NoModule),
            1,
        );

        let mut unwinder = NativeUnwinderCore::new(NativeConfig::default());
        let regs = framehop::x86_64::UnwindRegsX86_64::new(0x1000, 0x2000, 0);
        let stack = unwinder.unwind_with_reader_raw_lazy(
            0x1000,
            regs,
            &mut |_| Err(()),
            &mut |_| None,
            &mut |_| false,
        );

        assert_eq!(stack.frames().len(), 1);
        assert_eq!(unwinder.stats().unwind_fallbacks(), 0);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn converts_all_x86_64_registers_for_framehop() {
        use framehop::x86_64::Reg;

        let captured = CapturedRegs::X86_64(chronon_process::X86_64Regs {
            rip: 1,
            rax: 2,
            rbx: 3,
            rcx: 4,
            rdx: 5,
            rsi: 6,
            rdi: 7,
            rsp: 8,
            rbp: 9,
            r8: 10,
            r9: 11,
            r10: 12,
            r11: 13,
            r12: 14,
            r13: 15,
            r14: 16,
            r15: 17,
        });

        let (pc, regs) = NativeUnwinderCore::convert_regs(&captured).unwrap();

        assert_eq!(pc, 1);
        for (register, expected) in [
            (Reg::RAX, 2),
            (Reg::RBX, 3),
            (Reg::RCX, 4),
            (Reg::RDX, 5),
            (Reg::RSI, 6),
            (Reg::RDI, 7),
            (Reg::RSP, 8),
            (Reg::RBP, 9),
            (Reg::R8, 10),
            (Reg::R9, 11),
            (Reg::R10, 12),
            (Reg::R11, 13),
            (Reg::R12, 14),
            (Reg::R13, 15),
            (Reg::R14, 16),
            (Reg::R15, 17),
        ] {
            assert_eq!(regs.get_if_set(register), Some(expected));
        }
    }

    fn frame(is_native_bootstrap: bool) -> NativeFrame {
        let mut symbol =
            crate::NativeSymbol::new("frame", crate::SourceLocation::default(), "module", 0);
        symbol.is_native_bootstrap = is_native_bootstrap;
        NativeFrame {
            pc: 0,
            resolution: crate::NativeFrameResolution::Symbol(symbol.into()),
            is_python_runtime: false,
            kind: Default::default(),
        }
    }

    fn unknown_frame() -> NativeFrame {
        NativeFrame {
            pc: 1,
            resolution: crate::NativeFrameResolution::Unknown,
            is_python_runtime: false,
            kind: Default::default(),
        }
    }

    #[test]
    fn trims_only_bootstrap_anchored_outer_suffixes() {
        let cases = [
            (vec![frame(false), frame(true), frame(true)], 1),
            (vec![frame(false), frame(true), frame(false)], 3),
            (vec![frame(true), unknown_frame()], 2),
            (vec![frame(false), frame(true), unknown_frame()], 1),
            (vec![frame(false), unknown_frame()], 2),
        ];
        for (mut frames, expected_len) in cases {
            trim_native_bootstrap_suffix(&mut frames);
            assert_eq!(frames.len(), expected_len);
        }
    }

    #[test]
    fn unresolved_symbol_attaches_module_fallback() -> crate::Result<()> {
        assert_eq!(std::mem::size_of::<NativeFrame>(), 32);
        let config = NativeConfig {
            symbolization_mode: crate::NativeSymbolizationMode::Dynsym,
            ..NativeConfig::default()
        };
        let mut unwinder = NativeUnwinderCore::new(config);
        let mut symbolizer = NativeStackSymbolizer::new(std::process::id() as i32, config)?;
        symbolizer.set_symbol_modules(vec![SymModule::new(
            PathBuf::from("/tmp/libexample.so"),
            0x1000..0x2000,
            Some((0x1000, 0)),
            true,
            false,
        )]);

        let stack = unwinder.process_stack(
            &mut symbolizer,
            RawNativeStack {
                frames: vec![RawNativeFrame {
                    pc: 0x1234,
                    stack_pointer: 0x5678,
                    is_python_runtime: false,
                }],
                stop_reason: NativeUnwindStopReason::Complete,
            },
        );

        assert_eq!(stack.frames.len(), 1);
        assert!(stack.frames[0].symbol().is_none());
        assert_eq!(stack.frames[0].module_name(), Some("libexample.so"));
        assert_eq!(stack.frames[0].module_offset(), Some(0x234));
        Ok(())
    }

    #[test]
    fn runtime_filtering_happens_before_symbolization() -> crate::Result<()> {
        let config = NativeConfig {
            hide_python_runtime: true,
            ..NativeConfig::default()
        };
        let mut unwinder = NativeUnwinderCore::new(config);
        let mut symbolizer = NativeStackSymbolizer::new(std::process::id() as i32, config)?;
        let raw_frame = |pc, stack_pointer, is_python_runtime| RawNativeFrame {
            pc,
            stack_pointer,
            is_python_runtime,
        };

        let stack = unwinder.process_stack(
            &mut symbolizer,
            RawNativeStack {
                frames: vec![
                    raw_frame(0x1000, 0x100, false),
                    raw_frame(0x2000, 0x200, true),
                    raw_frame(0x3000, 0x300, false),
                ],
                stop_reason: NativeUnwindStopReason::Complete,
            },
        );

        assert_eq!(
            stack
                .frames()
                .iter()
                .map(|frame| frame.pc)
                .collect::<Vec<_>>(),
            [0x1000, 0x3000]
        );
        assert_eq!(unwinder.stats().symbol_failures(), 2);
        Ok(())
    }
}

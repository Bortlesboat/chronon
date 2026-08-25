//! Core native unwinding engine independent from module-discovery backends.

use crate::types::RawNativeFrame;
use crate::FramehopSectionData;
use crate::{
    NativeConfig, NativeFrame, NativeStack, NativeUnwindStopReason, NativeUnwinderStats,
    RawNativeStack, SymModule, SymbolizerWrapper, SymbolsRc,
};
use chronon_process::capture::CapturedState;
use chronon_process::CapturedRegs;
use framehop::{FrameAddress, Unwinder};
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

/// Framehop modules attached on-demand for an address, paired with the
/// owning library path so they can be tracked per-path.
type InjectedModules = (PathBuf, Box<[framehop::Module<FramehopSectionData>]>);

/// Trim a bootstrap suffix without emptying an all-bootstrap stack.
fn trim_native_bootstrap_suffix(frames: &mut Vec<NativeFrame>) {
    let Some(outer_bootstrap) = frames.iter().rposition(|frame| frame.symbol().is_some()) else {
        return;
    };
    if !frames[outer_bootstrap]
        .symbol()
        .is_some_and(|symbol| symbol.is_native_bootstrap)
    {
        return;
    }

    if let Some(index) = frames[..outer_bootstrap].iter().rposition(|frame| {
        !frame
            .symbol()
            .is_some_and(|symbol| symbol.is_native_bootstrap)
    }) {
        frames.truncate(index + 1);
    }
}

fn should_hide_symbolized_runtime_frame(hide: bool, symbol: &crate::NativeSymbol) -> bool {
    hide && symbol.should_ignore && !symbol.is_eval_frame
}

#[derive(Default)]
struct SymbolizeCounts {
    resolved: u64,
    failures: u64,
}

/// Attach the first symbol from `symbols_rc` to `frame`, updating `counts`.
/// Returns false when the caller should drop the frame (only possible when `hide` is true).
fn attach_first_symbol(
    frame: &mut NativeFrame,
    symbols_rc: &SymbolsRc,
    hide: bool,
    counts: &mut SymbolizeCounts,
) -> bool {
    let Some(symbol) = symbols_rc.first() else {
        counts.failures += 1;
        return !(hide && frame.is_python_runtime);
    };
    counts.resolved += 1;
    if should_hide_symbolized_runtime_frame(hide, symbol) {
        return false;
    }
    frame.resolution = crate::NativeFrameResolution::Symbol(symbol.clone());
    true
}

fn expanded_symbolized_len(frame: &NativeFrame, symbols_rc: &SymbolsRc, hide: bool) -> usize {
    if symbols_rc.is_empty() {
        return usize::from(!hide || !frame.is_python_runtime);
    }
    if !hide {
        return symbols_rc.len();
    }
    symbols_rc
        .iter()
        .filter(|symbol| !should_hide_symbolized_runtime_frame(hide, symbol))
        .count()
}

fn push_expanded_symbolized_frames(
    expanded: &mut Vec<NativeFrame>,
    frame: NativeFrame,
    symbols_rc: &SymbolsRc,
    hide: bool,
    counts: &mut SymbolizeCounts,
) {
    if symbols_rc.is_empty() {
        counts.failures += 1;
        if !(hide && frame.is_python_runtime) {
            expanded.push(frame);
        }
        return;
    }

    for symbol in symbols_rc.iter() {
        counts.resolved += 1;
        if should_hide_symbolized_runtime_frame(hide, symbol) {
            continue;
        }
        expanded.push(NativeFrame {
            pc: frame.pc,
            resolution: crate::NativeFrameResolution::Symbol(symbol.clone()),
            is_python_runtime: frame.is_python_runtime,
            kind: frame.kind,
        });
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

    config: NativeConfig,
    stats: NativeUnwinderStats,
    /// `(owning_path, avma_start)` for each loaded framehop module.
    /// `None` is used by callers that always full-replace (macOS, core)
    /// and never need selective removal by path.
    tracked_modules: Vec<(Option<Arc<PathBuf>>, u64)>,
}

#[doc(hidden)]
pub struct NativeStackSymbolizer {
    symbolizer: Box<SymbolizerWrapper>,
    hide_python_runtime: bool,
    addr_buf: Vec<u64>,
    symbols_buf: Vec<SymbolsRc>,
}

impl NativeStackSymbolizer {
    #[must_use]
    pub fn hides_python_runtime(&self) -> bool {
        self.hide_python_runtime
    }

    fn from_wrapper(symbolizer: SymbolizerWrapper, config: NativeConfig) -> Self {
        Self {
            symbolizer: Box::new(symbolizer),
            hide_python_runtime: config.hide_python_runtime,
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

    #[cfg(not(target_os = "linux"))]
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
        Ok(Self::from_wrapper(
            Self::try_make_symbolizer(&process, &config)?,
            config,
        ))
    }

    #[cfg(not(target_os = "linux"))]
    pub fn new(pid: i32, config: NativeConfig) -> crate::Result<Self> {
        Ok(Self::from_wrapper(
            Self::try_make_symbolizer(pid, &config)?,
            config,
        ))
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

    /// Discard all cached symbolization state for the supplied module paths.
    pub fn invalidate_symbol_paths<'a>(&mut self, paths: impl IntoIterator<Item = &'a Path>) {
        self.symbolizer.invalidate_paths(paths);
    }

    /// Symbolize an already-unwound native stack.
    #[must_use]
    pub fn symbolize_stack(
        &mut self,
        stack: RawNativeStack,
        stats: &mut NativeUnwinderStats,
    ) -> NativeStack {
        self.symbolize_stack_with_visibility(stack, stats, self.hide_python_runtime)
    }

    /// Preserve Python runtime activations until the hybrid merge has placed
    /// the corresponding interpreter frames.
    #[must_use]
    pub fn symbolize_stack_for_hybrid(
        &mut self,
        stack: RawNativeStack,
        stats: &mut NativeUnwinderStats,
    ) -> NativeStack {
        self.symbolize_stack_with_visibility(stack, stats, false)
    }

    fn symbolize_stack_with_visibility(
        &mut self,
        stack: RawNativeStack,
        stats: &mut NativeUnwinderStats,
        hide_python_runtime: bool,
    ) -> NativeStack {
        let mut frames = Vec::with_capacity(stack.frames.len());
        let mut stack_pointers = Vec::with_capacity(stack.frames.len());
        for frame in stack.frames {
            frames.push(NativeFrame {
                pc: frame.pc,
                resolution: crate::NativeFrameResolution::Unknown,
                is_python_runtime: frame.is_python_runtime,
                kind: frame.kind,
            });
            stack_pointers.push(frame.stack_pointer);
        }

        stats.record_sample();
        let (mut frames, mut stack_pointers) =
            self.symbolize_frames(frames, stack_pointers, hide_python_runtime, stats);
        trim_native_bootstrap_suffix(&mut frames);
        stack_pointers.truncate(frames.len());
        NativeStack::with_stack_pointers(frames, stack_pointers, stack.stop_reason)
    }

    fn symbolize_frames(
        &mut self,
        mut frames: Vec<NativeFrame>,
        stack_pointers: Vec<u64>,
        hide_python_runtime: bool,
        stats: &mut NativeUnwinderStats,
    ) -> (Vec<NativeFrame>, Vec<u64>) {
        let symbolizer = &mut self.symbolizer;

        self.addr_buf.clear();
        self.addr_buf.extend(frames.iter().map(|frame| frame.pc));

        symbolizer.symbolize_batch_into(&self.addr_buf, &mut self.symbols_buf);
        debug_assert_eq!(self.symbols_buf.len(), frames.len());

        for (frame, symbols) in frames.iter_mut().zip(self.symbols_buf.iter()) {
            if symbols.is_empty() {
                frame.resolution = symbolizer
                    .module_for_address(frame.pc)
                    .map_or(crate::NativeFrameResolution::Unknown, |module| {
                        crate::NativeFrameResolution::Module(module)
                    });
            }
        }

        let mut counts = SymbolizeCounts::default();
        let (result, stack_pointers) = if self
            .symbols_buf
            .iter()
            .all(|symbols_rc| symbols_rc.len() <= 1)
        {
            let symbols_buf = &self.symbols_buf;
            let mut idx = 0;
            let mut retained_stack_pointers = Vec::with_capacity(stack_pointers.len());
            frames.retain_mut(|frame| {
                let symbols_rc = &symbols_buf[idx];
                let stack_pointer = stack_pointers[idx];
                idx += 1;
                let retain =
                    attach_first_symbol(frame, symbols_rc, hide_python_runtime, &mut counts);
                if retain {
                    retained_stack_pointers.push(stack_pointer);
                }
                retain
            });
            (frames, retained_stack_pointers)
        } else {
            let expanded_len: usize = frames
                .iter()
                .zip(self.symbols_buf.iter())
                .map(|(frame, symbols_rc)| {
                    expanded_symbolized_len(frame, symbols_rc, hide_python_runtime)
                })
                .sum();
            let mut expanded = Vec::with_capacity(expanded_len);
            let mut expanded_stack_pointers = Vec::with_capacity(expanded_len);
            for ((frame, stack_pointer), symbols_rc) in frames
                .into_iter()
                .zip(stack_pointers)
                .zip(self.symbols_buf.iter())
            {
                let before = expanded.len();
                push_expanded_symbolized_frames(
                    &mut expanded,
                    frame,
                    symbols_rc,
                    hide_python_runtime,
                    &mut counts,
                );
                expanded_stack_pointers
                    .extend(std::iter::repeat_n(stack_pointer, expanded.len() - before));
            }
            (expanded, expanded_stack_pointers)
        };

        stats.record_symbols(counts.resolved, counts.failures);
        (result, stack_pointers)
    }
}

impl NativeUnwinderCore {
    #[must_use]
    pub fn new(config: NativeConfig) -> Self {
        Self {
            unwinder: FramehopUnwinder::new(),
            caches: make_framehop_caches(),
            config,
            stats: NativeUnwinderStats::default(),
            tracked_modules: Vec::new(),
        }
    }

    #[must_use]
    pub fn process_stack(
        &mut self,
        symbolizer: &mut NativeStackSymbolizer,
        stack: RawNativeStack,
    ) -> NativeStack {
        symbolizer.symbolize_stack(stack, &mut self.stats)
    }

    #[must_use]
    pub fn process_stack_for_hybrid(
        &mut self,
        symbolizer: &mut NativeStackSymbolizer,
        stack: RawNativeStack,
    ) -> NativeStack {
        symbolizer.symbolize_stack_for_hybrid(stack, &mut self.stats)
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

    pub fn record_deferred_symbolization(&mut self, stats: &NativeUnwinderStats) {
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

    fn clear_framehop_modules(&mut self) {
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
        let (pc, regs) = Self::convert_regs(regs)?;
        Ok(self.unwind_with_reader_raw_lazy(
            pc,
            regs,
            read_fn,
            &mut inject_modules,
            &mut is_python_runtime,
        ))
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
            if let Some((path, modules)) = inject_modules(addr) {
                self.add_framehop_modules_for_path(path, modules);
            }
            frames.push(RawNativeFrame {
                pc: addr,
                stack_pointer: regs.sp(),
                is_python_runtime: is_python_runtime(addr),
                kind: Default::default(),
            });

            let shard = framehop_cache_shard(addr);
            let mut read_stack = |address| read_fn(address).map_err(|_| ());
            match self.unwinder.unwind_frame(
                frame_addr,
                &mut regs,
                &mut self.caches[shard],
                &mut read_stack,
            ) {
                Ok(Some(return_address)) => match FrameAddress::from_return_address(return_address)
                {
                    Some(next) => frame_addr = next,
                    None => {
                        stop_reason = NativeUnwindStopReason::FramehopError(
                            crate::NativeFramehopErrorKind::ReturnAddressIsNull,
                        );
                        break;
                    }
                },
                Ok(None) => break,
                Err(error) => {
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
                let unwind_regs = framehop::x86_64::UnwindRegsX86_64::new(r.rip, r.rsp, r.rbp);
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

    fn frame(is_native_bootstrap: bool) -> NativeFrame {
        let mut symbol = crate::NativeSymbol::with_flags(
            "frame",
            crate::SourceLocation::default(),
            "module",
            0,
            crate::NativeSymbolFlags::default(),
        );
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
                    kind: Default::default(),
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
}

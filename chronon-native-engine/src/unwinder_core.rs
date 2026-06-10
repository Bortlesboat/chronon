//! Core native unwinding engine independent from module-discovery backends.

use crate::FramehopSectionData;
use crate::{
    LiveNativeCapture, NativeConfig, NativeFrame, NativeStack, NativeUnwindStopReason,
    NativeUnwinderStats, SymModule, SymbolizerWrapper, SymbolsRc,
};
use chronon_process::CapturedRegs;
use framehop::{FrameAddress, Unwinder};
use rustc_hash::FxHashSet as HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const FRAMEHOP_CACHE_SHARDS: usize = 8;

/// Framehop modules attached on-demand for an address, paired with the
/// owning library path so they can be tracked per-path.
pub type InjectedModules = (PathBuf, Box<[framehop::Module<FramehopSectionData>]>);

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
    frame.symbol = Some(symbol.clone());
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

    for (i, symbol) in symbols_rc.iter().enumerate() {
        counts.resolved += 1;
        if should_hide_symbolized_runtime_frame(hide, symbol) {
            continue;
        }
        expanded.push(NativeFrame {
            pc: frame.pc,
            sp: if i == 0 { frame.sp } else { 0 },
            symbol: Some(symbol.clone()),
            is_python_runtime: frame.is_python_runtime,
        });
    }
}

/// Manual unwind loop (not `iter_frames`) so callers can register framehop
/// modules between frames for lazy metadata loading.
macro_rules! do_unwind_with_reader_raw {
    ($self:expr, $pc:expr, $regs:expr, $read_fn:expr, $inject_modules:expr, $is_python_runtime:expr) => {{
        let mut frames = Vec::with_capacity($self.config.max_frames.min(128));
        let mut regs = $regs;
        let mut frame_addr = FrameAddress::InstructionPointer($pc);
        let mut stop_reason = NativeUnwindStopReason::Complete;

        loop {
            if frames.len() >= $self.config.max_frames {
                stop_reason = NativeUnwindStopReason::MaxFrames;
                break;
            }

            let addr = frame_addr.address_for_lookup();
            if let Some((path, modules)) = ($inject_modules)(addr) {
                $self.add_framehop_modules_for_path(path, modules);
            }
            frames.push(NativeFrame {
                pc: addr,
                sp: 0,
                symbol: None,
                is_python_runtime: $is_python_runtime(addr),
            });
            $self.stats.record_frame();

            let shard = framehop_cache_shard(addr);
            match $self
                .unwinder
                .unwind_frame(frame_addr, &mut regs, &mut $self.caches[shard], $read_fn)
            {
                Ok(Some(return_address)) => match FrameAddress::from_return_address(return_address)
                {
                    Some(next) => frame_addr = next,
                    None => {
                        stop_reason =
                            NativeUnwindStopReason::FramehopError(framehop::Error::ReturnAddressIsNull);
                        break;
                    }
                },
                Ok(None) => break,
                Err(e) => {
                    tracing::debug!(name: "Framehop unwind error", "framehop error after {} frames: {:?}", frames.len(), e);
                    stop_reason = NativeUnwindStopReason::FramehopError(e);
                    break;
                }
            }
        }

        NativeStack::with_stop_reason(frames, stop_reason)
    }};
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

/// Core native unwinder that operates on captured state and pluggable module metadata.
pub struct NativeUnwinderCore {
    pid: i32,
    symbolizer: Option<SymbolizerWrapper>,

    unwinder: FramehopUnwinder,
    caches: Box<[FramehopCache]>,

    config: NativeConfig,
    stats: NativeUnwinderStats,
    /// `(owning_path, avma_start)` for each loaded framehop module.
    /// `None` is used by callers that always full-replace (macOS, core)
    /// and never need selective removal by path.
    tracked_modules: Vec<(Option<Arc<PathBuf>>, u64)>,
    addr_buf: Vec<u64>,
    symbols_buf: Vec<SymbolsRc>,
}

impl NativeUnwinderCore {
    fn make_symbolizer(pid: i32, include_inlines: bool) -> SymbolizerWrapper {
        let mut sym = SymbolizerWrapper::new(pid as u32);
        sym.set_include_inlines(include_inlines);
        sym
    }

    #[must_use]
    pub fn new(pid: i32, config: NativeConfig) -> Self {
        let symbolizer = if config.symbolize {
            Some(Self::make_symbolizer(pid, config.inline_frames))
        } else {
            None
        };

        Self {
            pid,
            symbolizer,
            unwinder: FramehopUnwinder::new(),
            caches: make_framehop_caches(),
            config,
            stats: NativeUnwinderStats::default(),
            tracked_modules: Vec::new(),
            addr_buf: Vec::new(),
            symbols_buf: Vec::new(),
        }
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

    #[must_use]
    pub fn pid(&self) -> i32 {
        self.pid
    }

    pub fn set_config(&mut self, config: NativeConfig) {
        if config.symbolize {
            match self.symbolizer.as_mut() {
                Some(symbolizer) => symbolizer.set_include_inlines(config.inline_frames),
                None => {
                    self.symbolizer = Some(Self::make_symbolizer(self.pid, config.inline_frames));
                }
            }
        } else {
            self.symbolizer = None;
        }

        self.config = config;
    }

    pub fn set_symbol_modules(&mut self, sym_modules: Vec<SymModule>) {
        if let Some(ref mut sym) = self.symbolizer {
            sym.set_modules(sym_modules);
        }
    }

    pub fn update_symbol_modules_for_path(&mut self, path: &Path, sym_modules: Box<[SymModule]>) {
        if let Some(ref mut sym) = self.symbolizer {
            sym.update_modules_for_path(path, sym_modules);
        }
    }

    #[cfg(target_os = "linux")]
    pub fn prefetch_linux_debug_redirects<P>(&mut self, paths: impl IntoIterator<Item = P>)
    where
        P: AsRef<Path>,
    {
        if let Some(ref mut sym) = self.symbolizer {
            sym.prefetch_linux_debug_redirects(paths);
        }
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

    fn clear_framehop_modules(&mut self) {
        for (_, start) in self.tracked_modules.drain(..) {
            self.unwinder.remove_module(start);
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

    pub fn add_framehop_modules_for_path(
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

    /// Unwind frames from live captured state without symbolization.
    ///
    /// This is used by the temporary macOS experiment that walks frames while
    /// the thread is still suspended, then symbolizes after resume.
    ///
    /// # Errors
    /// Returns an error when register conversion fails for the host architecture.
    pub fn unwind_live_raw<State, F>(
        &mut self,
        captured: &mut LiveNativeCapture<State>,
        is_python_runtime: F,
    ) -> std::result::Result<NativeStack, String>
    where
        F: FnMut(u64) -> bool,
    {
        self.unwind_live_raw_lazy(captured, |_| None, is_python_runtime)
    }

    pub fn unwind_live_raw_lazy<State, M, F>(
        &mut self,
        captured: &mut LiveNativeCapture<State>,
        mut inject_modules: M,
        mut is_python_runtime: F,
    ) -> std::result::Result<NativeStack, String>
    where
        M: FnMut(u64) -> Option<InjectedModules>,
        F: FnMut(u64) -> bool,
    {
        let captured = captured.captured_mut();
        let (pc, regs) = Self::convert_regs(&captured.regs)?;
        let mut read_fn = captured.stack.as_read_fn();
        Ok(self.unwind_with_reader_raw_lazy(
            pc,
            regs,
            &mut read_fn,
            &mut inject_modules,
            &mut is_python_runtime,
        ))
    }

    pub fn unwind_with_memory_reader<R, F>(
        &mut self,
        regs: &CapturedRegs,
        read_fn: &mut R,
        is_python_runtime: F,
    ) -> std::result::Result<NativeStack, String>
    where
        R: FnMut(u64) -> std::result::Result<u64, ()>,
        F: FnMut(u64) -> bool,
    {
        let raw_stack =
            self.unwind_with_memory_reader_raw_lazy(regs, read_fn, |_| None, is_python_runtime)?;
        Ok(self.symbolize_stack(raw_stack))
    }

    pub fn unwind_with_memory_reader_raw_lazy<R, M, F>(
        &mut self,
        regs: &CapturedRegs,
        read_fn: &mut R,
        mut inject_modules: M,
        mut is_python_runtime: F,
    ) -> std::result::Result<NativeStack, String>
    where
        R: FnMut(u64) -> std::result::Result<u64, ()>,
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

    #[cfg(target_arch = "x86_64")]
    fn unwind_with_reader_raw_lazy<R, M, F>(
        &mut self,
        pc: u64,
        regs: framehop::x86_64::UnwindRegsX86_64,
        read_fn: &mut R,
        inject_modules: &mut M,
        is_python_runtime: &mut F,
    ) -> NativeStack
    where
        R: FnMut(u64) -> std::result::Result<u64, ()>,
        M: FnMut(u64) -> Option<InjectedModules>,
        F: FnMut(u64) -> bool,
    {
        do_unwind_with_reader_raw!(self, pc, regs, read_fn, inject_modules, is_python_runtime)
    }

    #[cfg(target_arch = "aarch64")]
    fn unwind_with_reader_raw_lazy<R, M, F>(
        &mut self,
        pc: u64,
        regs: framehop::aarch64::UnwindRegsAarch64,
        read_fn: &mut R,
        inject_modules: &mut M,
        is_python_runtime: &mut F,
    ) -> NativeStack
    where
        R: FnMut(u64) -> std::result::Result<u64, ()>,
        M: FnMut(u64) -> Option<InjectedModules>,
        F: FnMut(u64) -> bool,
    {
        do_unwind_with_reader_raw!(self, pc, regs, read_fn, inject_modules, is_python_runtime)
    }

    /// Symbolize an already-unwound native stack.
    #[must_use]
    pub fn symbolize_stack(&mut self, mut stack: NativeStack) -> NativeStack {
        stack.frames = self.symbolize_frames(stack.frames);
        self.stats.record_sample();
        stack
    }

    #[cfg(target_arch = "x86_64")]
    fn convert_regs(
        regs: &CapturedRegs,
    ) -> std::result::Result<(u64, framehop::x86_64::UnwindRegsX86_64), String> {
        match regs {
            CapturedRegs::X86_64(r) => {
                let unwind_regs = framehop::x86_64::UnwindRegsX86_64::new(r.rip, r.rsp, r.rbp);
                Ok((r.rip, unwind_regs))
            }
            CapturedRegs::Aarch64(_) => {
                Err("Cannot use aarch64 registers on x86_64 platform".to_string())
            }
        }
    }

    #[cfg(target_arch = "aarch64")]
    fn convert_regs(
        regs: &CapturedRegs,
    ) -> std::result::Result<(u64, framehop::aarch64::UnwindRegsAarch64), String> {
        match regs {
            CapturedRegs::Aarch64(r) => {
                let mask = ptr_auth_mask();
                let unwind_regs = framehop::aarch64::UnwindRegsAarch64::new_with_ptr_auth_mask(
                    mask, r.lr, r.sp, r.fp,
                );
                Ok((mask.strip_ptr_auth(r.pc), unwind_regs))
            }
            CapturedRegs::X86_64(_) => {
                Err("Cannot use x86_64 registers on aarch64 platform".to_string())
            }
        }
    }

    fn symbolize_frames(&mut self, mut frames: Vec<NativeFrame>) -> Vec<NativeFrame> {
        let Some(ref mut symbolizer) = self.symbolizer else {
            return frames;
        };
        let hide_python_runtime = self.config.hide_python_runtime;

        self.addr_buf.clear();
        self.addr_buf.extend(frames.iter().map(|frame| frame.pc));

        symbolizer.symbolize_batch_into(&self.addr_buf, &mut self.symbols_buf);
        debug_assert_eq!(self.symbols_buf.len(), frames.len());

        let mut counts = SymbolizeCounts::default();
        let result = if self
            .symbols_buf
            .iter()
            .all(|symbols_rc| symbols_rc.len() <= 1)
        {
            if hide_python_runtime {
                let symbols_buf = &self.symbols_buf;
                let stats = &mut self.stats;
                let mut idx = 0;
                frames.retain_mut(|frame| {
                    let symbols_rc = &symbols_buf[idx];
                    idx += 1;
                    if let Some(symbol) = symbols_rc.first() {
                        stats.record_symbol_resolved();
                        if should_hide_symbolized_runtime_frame(hide_python_runtime, symbol) {
                            return false;
                        }
                        frame.symbol = Some(symbol.clone());
                    } else {
                        stats.record_symbol_failure();
                        if frame.is_python_runtime {
                            return false;
                        }
                    }
                    true
                });
                return frames;
            }

            for (frame, symbols_rc) in frames.iter_mut().zip(self.symbols_buf.iter()) {
                if let Some(symbol) = symbols_rc.first() {
                    self.stats.record_symbol_resolved();
                    frame.symbol = Some(symbol.clone());
                } else {
                    self.stats.record_symbol_failure();
                }
            }
            return frames;
        }

        let expanded_len: usize = frames
            .iter()
            .zip(self.symbols_buf.iter())
            .map(|(frame, symbols_rc)| {
                expanded_symbolized_len(frame, symbols_rc, hide_python_runtime)
            })
            .sum();
        let mut expanded = Vec::with_capacity(expanded_len);
        for (frame, symbols_rc) in frames.into_iter().zip(self.symbols_buf.iter()) {
            if symbols_rc.is_empty() {
                self.stats.record_symbol_failure();
                if hide_python_runtime && frame.is_python_runtime {
                    continue;
                }
                expanded.push(frame);
            } else {
                for (i, symbol) in symbols_rc.iter().enumerate() {
                    self.stats.record_symbol_resolved();
                    if should_hide_symbolized_runtime_frame(hide_python_runtime, symbol) {
                        continue;
                    }
                    expanded.push(NativeFrame {
                        pc: frame.pc,
                        sp: if i == 0 { frame.sp } else { 0 },
                        symbol: Some(symbol.clone()),
                        is_python_runtime: frame.is_python_runtime,
                    });
                }
            }
        }

        expanded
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

#[cfg(all(target_arch = "aarch64", not(target_os = "macos")))]
fn ptr_auth_mask() -> PtrAuthMask {
    PtrAuthMask(u64::MAX)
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

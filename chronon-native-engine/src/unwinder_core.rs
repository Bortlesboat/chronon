//! Core native unwinding engine independent from module-discovery backends.

use crate::FramehopSectionData;
use crate::{
    CapturedThreadState, NativeConfig, NativeFrame, NativeStack, NativeUnwindStopReason,
    NativeUnwinderStats, SymModule, SymbolizerWrapper,
};
use chronon_process::capture::CapturedState;
use chronon_process::CapturedRegs;
use framehop::Unwinder;
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
use std::sync::OnceLock;

#[cfg(target_arch = "x86_64")]
use framehop::x86_64::{CacheX86_64, UnwinderX86_64};

#[cfg(target_arch = "aarch64")]
use framehop::aarch64::{CacheAarch64, PtrAuthMask, UnwinderAarch64};

/// Core native unwinder that operates on captured state and pluggable module metadata.
pub struct NativeUnwinderCore {
    pid: i32,
    symbolizer: Option<SymbolizerWrapper>,

    #[cfg(target_arch = "x86_64")]
    unwinder: UnwinderX86_64<FramehopSectionData>,
    #[cfg(target_arch = "x86_64")]
    cache: CacheX86_64,

    #[cfg(target_arch = "aarch64")]
    unwinder: UnwinderAarch64<FramehopSectionData>,
    #[cfg(target_arch = "aarch64")]
    cache: CacheAarch64,

    config: NativeConfig,
    stats: NativeUnwinderStats,
    tracked_module_starts: Vec<u64>,
    addr_buf: Vec<u64>,
}

impl NativeUnwinderCore {
    #[must_use]
    pub fn new(pid: i32, config: NativeConfig) -> Self {
        let symbolizer = if config.symbolize {
            let mut sym = SymbolizerWrapper::new(pid as u32);
            sym.set_include_inlines(config.inline_frames);
            Some(sym)
        } else {
            None
        };

        Self {
            pid,
            symbolizer,
            #[cfg(target_arch = "x86_64")]
            unwinder: UnwinderX86_64::new(),
            #[cfg(target_arch = "x86_64")]
            cache: CacheX86_64::new(),
            #[cfg(target_arch = "aarch64")]
            unwinder: UnwinderAarch64::new(),
            #[cfg(target_arch = "aarch64")]
            cache: CacheAarch64::new(),
            config,
            stats: NativeUnwinderStats::default(),
            tracked_module_starts: Vec::new(),
            addr_buf: Vec::new(),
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

    #[must_use]
    pub fn pid(&self) -> i32 {
        self.pid
    }

    pub fn set_symbol_modules(&mut self, sym_modules: Vec<SymModule>) {
        if let Some(ref mut sym) = self.symbolizer {
            sym.set_modules(sym_modules);
        }
    }

    pub fn replace_framehop_modules(
        &mut self,
        modules: Vec<framehop::Module<FramehopSectionData>>,
    ) {
        for start in &self.tracked_module_starts {
            self.unwinder.remove_module(*start);
        }
        self.tracked_module_starts.clear();

        for module in modules {
            self.tracked_module_starts.push(module.avma_range().start);
            self.unwinder.add_module(module);
        }
    }

    /// Unwind frames from an already captured thread state.
    ///
    /// # Errors
    /// Returns an error when register conversion fails for the host architecture.
    pub fn unwind_from_captured<F>(
        &mut self,
        captured: &CapturedThreadState,
        mut is_python_runtime: F,
    ) -> std::result::Result<NativeStack, String>
    where
        F: FnMut(u64) -> bool,
    {
        let (pc, regs) = Self::convert_regs(&captured.regs)?;
        let stack_base = captured.stack_base;
        let stack_data = &captured.stack_data;

        let mut read_stack = |addr: u64| -> std::result::Result<u64, ()> {
            let offset = addr.checked_sub(stack_base).ok_or(())?;
            let idx = offset as usize;
            if idx + 8 > stack_data.len() {
                return Err(());
            }
            let bytes: [u8; 8] = stack_data[idx..idx + 8].try_into().map_err(|_| ())?;
            Ok(u64::from_ne_bytes(bytes))
        };

        Ok(self.unwind_with_reader(pc, regs, &mut read_stack, &mut is_python_runtime))
    }

    /// Unwind frames from a generic captured state wrapper.
    ///
    /// # Errors
    /// Returns an error when register conversion fails for the host architecture.
    pub fn unwind<F>(
        &mut self,
        captured: &mut CapturedState,
        mut is_python_runtime: F,
    ) -> std::result::Result<NativeStack, String>
    where
        F: FnMut(u64) -> bool,
    {
        let (pc, regs) = Self::convert_regs(&captured.regs)?;
        let mut read_fn = captured.stack.as_read_fn();
        Ok(self.unwind_with_reader(pc, regs, &mut read_fn, &mut is_python_runtime))
    }

    /// Unwind frames using a caller-provided stack memory reader.
    ///
    /// # Errors
    /// Returns an error when register conversion fails for the host architecture.
    pub fn unwind_with_memory_reader<R, F>(
        &mut self,
        regs: &CapturedRegs,
        read_fn: &mut R,
        mut is_python_runtime: F,
    ) -> std::result::Result<NativeStack, String>
    where
        R: FnMut(u64) -> std::result::Result<u64, ()>,
        F: FnMut(u64) -> bool,
    {
        let (pc, regs) = Self::convert_regs(regs)?;
        Ok(self.unwind_with_reader(pc, regs, read_fn, &mut is_python_runtime))
    }

    #[cfg(target_arch = "x86_64")]
    fn unwind_with_reader<R, F>(
        &mut self,
        pc: u64,
        regs: framehop::x86_64::UnwindRegsX86_64,
        read_fn: &mut R,
        is_python_runtime: &mut F,
    ) -> NativeStack
    where
        R: FnMut(u64) -> std::result::Result<u64, ()>,
        F: FnMut(u64) -> bool,
    {
        let mut frames = Vec::with_capacity(128);
        let mut iter = self
            .unwinder
            .iter_frames(pc, regs, &mut self.cache, read_fn);

        let mut stop_reason = NativeUnwindStopReason::Complete;
        loop {
            match iter.next() {
                Ok(Some(frame_addr)) => {
                    if frames.len() >= self.config.max_frames {
                        stop_reason = NativeUnwindStopReason::MaxFrames;
                        break;
                    }
                    let addr = frame_addr.address_for_lookup();
                    frames.push(NativeFrame {
                        pc: addr,
                        sp: 0,
                        symbol: None,
                        is_python_runtime: is_python_runtime(addr),
                    });
                    self.stats.record_frame();
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::debug!(name: "Framehop unwind error", "framehop error after {} frames: {:?}", frames.len(), e);
                    stop_reason = NativeUnwindStopReason::FramehopError(e);
                    break;
                }
            }
        }

        let frames = self.symbolize_frames(frames);
        self.stats.record_sample();
        NativeStack::with_stop_reason(frames, stop_reason)
    }

    #[cfg(target_arch = "aarch64")]
    fn unwind_with_reader<R, F>(
        &mut self,
        pc: u64,
        regs: framehop::aarch64::UnwindRegsAarch64,
        read_fn: &mut R,
        is_python_runtime: &mut F,
    ) -> NativeStack
    where
        R: FnMut(u64) -> std::result::Result<u64, ()>,
        F: FnMut(u64) -> bool,
    {
        let mut frames = Vec::with_capacity(128);
        let mut iter = self
            .unwinder
            .iter_frames(pc, regs, &mut self.cache, read_fn);

        let mut stop_reason = NativeUnwindStopReason::Complete;
        loop {
            match iter.next() {
                Ok(Some(frame_addr)) => {
                    if frames.len() >= self.config.max_frames {
                        stop_reason = NativeUnwindStopReason::MaxFrames;
                        break;
                    }
                    let addr = frame_addr.address_for_lookup();
                    frames.push(NativeFrame {
                        pc: addr,
                        sp: 0,
                        symbol: None,
                        is_python_runtime: is_python_runtime(addr),
                    });
                    self.stats.record_frame();
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::debug!(name: "Framehop unwind error", "framehop error after {} frames: {:?}", frames.len(), e);
                    stop_reason = NativeUnwindStopReason::FramehopError(e);
                    break;
                }
            }
        }

        let frames = self.symbolize_frames(frames);
        self.stats.record_sample();
        NativeStack::with_stop_reason(frames, stop_reason)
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

    fn symbolize_frames(&mut self, frames: Vec<NativeFrame>) -> Vec<NativeFrame> {
        let Some(ref mut symbolizer) = self.symbolizer else {
            return frames;
        };

        self.addr_buf.clear();
        self.addr_buf.extend(frames.iter().map(|frame| frame.pc));

        let symbols_batch = symbolizer.symbolize_batch(&self.addr_buf);
        let mut expanded = Vec::with_capacity(frames.len());
        for (frame, symbols_rc) in frames.into_iter().zip(symbols_batch) {
            if symbols_rc.is_empty() {
                self.stats.record_symbol_failure();
                expanded.push(frame);
            } else {
                for (i, symbol) in symbols_rc.iter().enumerate() {
                    self.stats.record_symbol_resolved();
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

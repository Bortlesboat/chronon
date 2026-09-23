use crate::NativeUnwindFallbackKind;
use chronon_process::NativeFrame;

/// Reasons framehop aborted a native unwind.
#[derive(Debug, Clone, Copy, PartialEq, thiserror::Error)]
pub enum NativeFramehopErrorKind {
    /// The stack-memory reader could not supply a required word.
    #[error("could not read the stack")]
    CouldNotReadStack,
    /// A frame-pointer fallback produced a lower frame address.
    #[error("frame pointer unwinding moved backwards")]
    FramepointerUnwindingMovedBackwards,
    /// The next unwind state was identical to the current state.
    #[error("unwinding did not advance")]
    DidNotAdvance,
    /// Address arithmetic exceeded its integer range.
    #[error("integer overflow during unwinding")]
    IntegerOverflow,
    /// The recovered return address was zero.
    #[error("return address is null")]
    ReturnAddressIsNull,
}

#[derive(Debug, Clone, PartialEq)]
/// Why native unwinding stopped.
pub enum NativeUnwindStopReason {
    /// The unwinder reached the outermost frame.
    Complete,
    /// The configured frame limit stopped the unwind.
    MaxFrames,
    /// Framehop could not continue from the captured state.
    FramehopError(NativeFramehopErrorKind),
}

impl NativeUnwindStopReason {
    #[must_use]
    pub fn framehop_error_kind(&self) -> Option<NativeFramehopErrorKind> {
        match self {
            Self::FramehopError(kind) => Some(*kind),
            _ => None,
        }
    }

    #[must_use]
    /// Test whether the stack stopped because of a limit or unwind error.
    pub fn is_truncated(&self) -> bool {
        !matches!(self, Self::Complete)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[doc(hidden)]
/// An unsymbolized frame in leaf-to-root order.
pub struct RawNativeFrame {
    pub pc: u64,
    pub stack_pointer: u64,
    pub is_python_runtime: bool,
}

impl RawNativeFrame {
    #[must_use]
    pub fn new(pc: u64, stack_pointer: u64, is_python_runtime: bool) -> Self {
        Self {
            pc,
            stack_pointer,
            is_python_runtime,
        }
    }

    #[must_use]
    #[inline]
    pub fn pc(&self) -> u64 {
        self.pc
    }

    #[must_use]
    #[inline]
    pub fn stack_pointer(&self) -> u64 {
        self.stack_pointer
    }

    #[must_use]
    #[inline]
    pub fn is_python_runtime(&self) -> bool {
        self.is_python_runtime
    }
}

#[derive(Debug)]
#[doc(hidden)]
/// A raw leaf-to-root stack and its stop reason.
pub struct RawNativeStack {
    pub frames: Vec<RawNativeFrame>,
    pub stop_reason: NativeUnwindStopReason,
}

impl RawNativeStack {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    #[must_use]
    pub fn stop_reason(&self) -> &NativeUnwindStopReason {
        &self.stop_reason
    }

    #[must_use]
    pub fn is_truncated(&self) -> bool {
        self.stop_reason.is_truncated()
    }

    #[must_use]
    pub fn frames(&self) -> &[RawNativeFrame] {
        &self.frames
    }

    #[must_use]
    pub fn into_frames(self) -> Vec<RawNativeFrame> {
        self.frames
    }

    #[must_use]
    pub fn from_parts(frames: Vec<RawNativeFrame>, stop_reason: NativeUnwindStopReason) -> Self {
        Self {
            frames,
            stop_reason,
        }
    }
}

/// Frames from innermost (top) to outermost (bottom).
#[derive(Debug, Clone, PartialEq)]
pub struct NativeStack {
    /// Frames in leaf-to-root order.
    pub frames: Vec<NativeFrame>,
    /// Reason the unwind stopped after the final frame.
    pub stop_reason: NativeUnwindStopReason,
}

impl NativeStack {
    #[must_use]
    pub fn new(frames: Vec<NativeFrame>, stop_reason: NativeUnwindStopReason) -> Self {
        Self {
            frames,
            stop_reason,
        }
    }

    #[must_use]
    pub fn frames(&self) -> &[NativeFrame] {
        &self.frames
    }

    #[must_use]
    pub fn into_frames(self) -> Vec<NativeFrame> {
        self.frames
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }
}

#[derive(Clone, Copy, Default)]
/// Counters accumulated by the native unwind and symbolization pipeline.
pub struct NativeUnwinderStats {
    samples_captured: u64,
    frames_unwound: u64,
    symbols_resolved: u64,
    symbol_failures: u64,
    module_refreshes: u64,
    unwind_fallbacks: [u64; NativeUnwindFallbackKind::ALL.len()],
}

impl NativeUnwinderStats {
    #[doc(hidden)]
    pub fn record_sample(&mut self) {
        self.samples_captured += 1;
    }

    #[doc(hidden)]
    pub fn record_deferred_symbolization(&mut self, stats: &Self) {
        // Deferred work already counted frames, module loads, and fallbacks at
        // capture time. Merge only the counters completed by symbolization.
        self.samples_captured = self.samples_captured.saturating_add(stats.samples_captured);
        self.symbols_resolved = self.symbols_resolved.saturating_add(stats.symbols_resolved);
        self.symbol_failures = self.symbol_failures.saturating_add(stats.symbol_failures);
    }

    #[doc(hidden)]
    pub fn record_frames(&mut self, count: u64) {
        self.frames_unwound += count;
    }

    #[doc(hidden)]
    pub fn record_symbols(&mut self, resolved: u64, failures: u64) {
        self.symbols_resolved += resolved;
        self.symbol_failures += failures;
    }

    #[doc(hidden)]
    pub fn record_module_refresh(&mut self) {
        self.module_refreshes += 1;
    }

    #[doc(hidden)]
    pub fn record_unwind_fallback(&mut self, kind: NativeUnwindFallbackKind) {
        self.unwind_fallbacks[kind as usize] += 1;
    }

    #[must_use]
    pub fn samples_captured(&self) -> u64 {
        self.samples_captured
    }

    #[must_use]
    pub fn frames_unwound(&self) -> u64 {
        self.frames_unwound
    }

    #[must_use]
    pub fn symbols_resolved(&self) -> u64 {
        self.symbols_resolved
    }

    #[must_use]
    pub fn symbol_failures(&self) -> u64 {
        self.symbol_failures
    }

    #[must_use]
    pub fn module_refreshes(&self) -> u64 {
        self.module_refreshes
    }

    /// Return the number of frame-pointer fallbacks with the given reason.
    #[must_use]
    pub fn unwind_fallback_count(&self, kind: NativeUnwindFallbackKind) -> u64 {
        self.unwind_fallbacks[kind as usize]
    }

    /// Return the total number of frame-pointer fallback steps.
    #[must_use]
    pub fn unwind_fallbacks(&self) -> u64 {
        self.unwind_fallbacks.iter().sum()
    }

    /// Iterate over fallback reasons that occurred at least once.
    pub fn nonzero_unwind_fallbacks(
        &self,
    ) -> impl Iterator<Item = (NativeUnwindFallbackKind, u64)> + '_ {
        NativeUnwindFallbackKind::ALL.iter().filter_map(|&kind| {
            let count = self.unwind_fallback_count(kind);
            (count != 0).then_some((kind, count))
        })
    }

    /// Symbol resolution success rate (0.0 to 1.0).
    /// Return the resolution rate, or 1.0 when no symbols were attempted.
    #[must_use]
    pub fn symbol_success_rate(&self) -> f64 {
        let total = self.symbols_resolved + self.symbol_failures;
        if total == 0 {
            1.0
        } else {
            self.symbols_resolved as f64 / total as f64
        }
    }
}

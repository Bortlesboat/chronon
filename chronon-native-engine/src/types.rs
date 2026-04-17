//! Native engine shared model types.

use std::rc::Rc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeFrame {
    pub pc: u64,
    pub sp: u64,
    pub symbol: Option<NativeSymbol>,
    pub is_python_runtime: bool,
}

impl NativeFrame {
    #[must_use]
    pub fn from_address(pc: u64) -> Self {
        Self {
            pc,
            sp: 0,
            symbol: None,
            is_python_runtime: false,
        }
    }

    #[must_use]
    pub fn func_name(&self) -> String {
        self.symbol
            .as_ref()
            .map_or_else(|| format!("<0x{:x}>", self.pc), |s| s.name.to_string())
    }
}

/// Bundles source-location fields to reduce function argument counts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceLocation {
    pub file: Option<Rc<str>>,
    pub line: Option<u32>,
    pub column: Option<u32>,
    pub function_start_line: Option<u32>,
    pub function_start_column: Option<u32>,
}

/// Index of the basename within a path string, or 0 if no `/` is present.
#[inline]
#[must_use]
pub fn basename_start(path: &str) -> u16 {
    path.as_bytes()
        .iter()
        .rposition(|&b| b == b'/')
        .map_or(0, |i| (i + 1) as u16)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeSymbol {
    pub name: Rc<str>,
    pub file: Option<Rc<str>>,
    pub line: Option<u32>,
    pub column: Option<u32>,
    pub function_start_line: Option<u32>,
    pub function_start_column: Option<u32>,
    pub module: Rc<str>,
    /// Precomputed once during symbolization so writers can slice without
    /// rescanning the path on every emitted frame.
    pub module_basename_start: u16,
    pub file_basename_start: u16,
    pub offset: u64,
    pub is_eval_frame: bool,
    pub should_ignore: bool,
}

impl NativeSymbol {
    pub fn new(
        name: impl Into<Rc<str>>,
        source: SourceLocation,
        module: impl Into<Rc<str>>,
        offset: u64,
        is_eval_frame: bool,
        should_ignore: bool,
    ) -> Self {
        let module = module.into();
        let module_basename_start = basename_start(&module);
        let file_basename_start = source.file.as_deref().map_or(0, basename_start);
        Self {
            name: name.into(),
            file: source.file,
            line: source.line,
            column: source.column,
            function_start_line: source.function_start_line,
            function_start_column: source.function_start_column,
            module,
            module_basename_start,
            file_basename_start,
            offset,
            is_eval_frame,
            should_ignore,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeUnwindStopReason {
    Complete,
    MaxFrames,
    FramehopError(framehop::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeFramehopErrorKind {
    CouldNotReadStack,
    FramepointerUnwindingMovedBackwards,
    DidNotAdvance,
    IntegerOverflow,
    ReturnAddressIsNull,
}

/// Frames from innermost (top) to outermost (bottom).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeStack {
    pub frames: Vec<NativeFrame>,
    pub truncated: bool,
    pub stop_reason: NativeUnwindStopReason,
}

impl NativeStack {
    #[must_use]
    pub fn new() -> Self {
        Self {
            frames: Vec::new(),
            truncated: false,
            stop_reason: NativeUnwindStopReason::Complete,
        }
    }

    #[must_use]
    pub fn with_frames(frames: Vec<NativeFrame>, truncated: bool) -> Self {
        let stop_reason = if truncated {
            NativeUnwindStopReason::MaxFrames
        } else {
            NativeUnwindStopReason::Complete
        };
        Self {
            frames,
            truncated,
            stop_reason,
        }
    }

    #[must_use]
    pub fn with_stop_reason(frames: Vec<NativeFrame>, stop_reason: NativeUnwindStopReason) -> Self {
        let truncated = !matches!(stop_reason, NativeUnwindStopReason::Complete);
        Self {
            frames,
            truncated,
            stop_reason,
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &NativeFrame> {
        self.frames.iter()
    }

    #[must_use]
    pub fn frames(&self) -> &[NativeFrame] {
        &self.frames
    }

    #[must_use]
    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    #[must_use]
    pub fn stop_reason(&self) -> &NativeUnwindStopReason {
        &self.stop_reason
    }

    #[must_use]
    pub fn framehop_error(&self) -> Option<framehop::Error> {
        match self.stop_reason {
            NativeUnwindStopReason::FramehopError(err) => Some(err),
            _ => None,
        }
    }

    #[must_use]
    pub fn framehop_error_kind(&self) -> Option<NativeFramehopErrorKind> {
        match self.stop_reason {
            NativeUnwindStopReason::FramehopError(framehop::Error::CouldNotReadStack(_)) => {
                Some(NativeFramehopErrorKind::CouldNotReadStack)
            }
            NativeUnwindStopReason::FramehopError(
                framehop::Error::FramepointerUnwindingMovedBackwards,
            ) => Some(NativeFramehopErrorKind::FramepointerUnwindingMovedBackwards),
            NativeUnwindStopReason::FramehopError(framehop::Error::DidNotAdvance) => {
                Some(NativeFramehopErrorKind::DidNotAdvance)
            }
            NativeUnwindStopReason::FramehopError(framehop::Error::IntegerOverflow) => {
                Some(NativeFramehopErrorKind::IntegerOverflow)
            }
            NativeUnwindStopReason::FramehopError(framehop::Error::ReturnAddressIsNull) => {
                Some(NativeFramehopErrorKind::ReturnAddressIsNull)
            }
            _ => None,
        }
    }

    #[must_use]
    pub fn truncated_by_stack_read(&self) -> bool {
        matches!(
            self.framehop_error_kind(),
            Some(NativeFramehopErrorKind::CouldNotReadStack)
        )
    }
}

impl Default for NativeStack {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Default, Clone)]
pub struct NativeUnwinderStats {
    samples_captured: u64,
    frames_unwound: u64,
    symbols_resolved: u64,
    unwind_failures: u64,
    symbol_failures: u64,
    module_refreshes: u64,
}

impl NativeUnwinderStats {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_sample(&mut self) {
        self.samples_captured += 1;
    }

    pub fn record_frame(&mut self) {
        self.frames_unwound += 1;
    }

    pub fn record_symbol_resolved(&mut self) {
        self.symbols_resolved += 1;
    }

    pub fn record_symbol_failure(&mut self) {
        self.symbol_failures += 1;
    }

    pub fn record_module_refresh(&mut self) {
        self.module_refreshes += 1;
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
    pub fn unwind_failures(&self) -> u64 {
        self.unwind_failures
    }

    #[must_use]
    pub fn symbol_failures(&self) -> u64 {
        self.symbol_failures
    }

    #[must_use]
    pub fn module_refreshes(&self) -> u64 {
        self.module_refreshes
    }

    /// Symbol resolution success rate (0.0 to 1.0).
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeConfig {
    pub stack_size: u32,
    pub symbolize: bool,
    pub inline_frames: bool,
    pub max_frames: usize,
}

impl Default for NativeConfig {
    fn default() -> Self {
        Self {
            stack_size: chronon_python_engine::constants::DEFAULT_NATIVE_STACK_SIZE as u32,
            symbolize: true,
            inline_frames: true,
            max_frames: 1024,
        }
    }
}

impl NativeConfig {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_stack_size(mut self, size: u32) -> Self {
        self.stack_size = size;
        self
    }

    #[must_use]
    pub fn with_symbolize(mut self, enable: bool) -> Self {
        self.symbolize = enable;
        self
    }

    #[must_use]
    pub fn with_inline_frames(mut self, enable: bool) -> Self {
        self.inline_frames = enable;
        self
    }

    #[must_use]
    pub fn with_max_frames(mut self, max: usize) -> Self {
        self.max_frames = max;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_framehop_error_kind_extraction() {
        let stack = NativeStack::with_stop_reason(
            Vec::new(),
            NativeUnwindStopReason::FramehopError(framehop::Error::CouldNotReadStack(0x1234)),
        );
        assert_eq!(
            stack.framehop_error_kind(),
            Some(NativeFramehopErrorKind::CouldNotReadStack)
        );
        assert!(stack.is_truncated());
    }

    #[test]
    fn test_with_stop_reason_sets_truncated_flag() {
        let complete = NativeStack::with_stop_reason(Vec::new(), NativeUnwindStopReason::Complete);
        assert!(!complete.is_truncated());

        let max_frames =
            NativeStack::with_stop_reason(Vec::new(), NativeUnwindStopReason::MaxFrames);
        assert!(max_frames.is_truncated());
    }
}

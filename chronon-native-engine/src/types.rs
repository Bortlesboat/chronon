//! Native engine shared model types.

use std::num::NonZeroUsize;
use std::rc::Rc;

pub(crate) use chronon_process::basename_start;

/// Reasons framehop aborted a native unwind.
#[derive(Debug, Clone, Copy, PartialEq, thiserror::Error)]
pub enum NativeFramehopErrorKind {
    #[error("could not read the stack")]
    CouldNotReadStack,
    #[error("frame pointer unwinding moved backwards")]
    FramepointerUnwindingMovedBackwards,
    #[error("unwinding did not advance")]
    DidNotAdvance,
    #[error("integer overflow during unwinding")]
    IntegerOverflow,
    #[error("return address is null")]
    ReturnAddressIsNull,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NativeFrame {
    pub pc: u64,
    pub symbol: Option<NativeSymbolRef>,
    pub module: Option<NativeModuleRef>,
    pub is_python_runtime: bool,
    pub kind: NativeFrameKind,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NativeFrameKind {
    #[default]
    Native,
    Kernel,
}

pub type NativeSymbolRef = Rc<NativeSymbol>;
pub type NativeModuleRef = Rc<NativeModule>;

/// Bundles source-location fields to reduce function argument counts.
#[derive(Default)]
pub struct SourceLocation {
    pub file: Option<Rc<str>>,
    pub line: Option<u32>,
    pub column: Option<u32>,
    pub function_start_line: Option<u32>,
    pub function_start_column: Option<u32>,
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub struct NativeModule {
    name: Rc<str>,
    base_avma: Option<u64>,
}

impl NativeModule {
    pub(crate) fn new(name: Rc<str>, base_avma: Option<u64>) -> Self {
        Self { name, base_avma }
    }

    #[must_use]
    #[inline]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    #[inline]
    pub fn name_rc(&self) -> &Rc<str> {
        &self.name
    }

    #[must_use]
    #[inline]
    pub fn offset(&self, pc: u64) -> Option<u64> {
        pc.checked_sub(self.base_avma?)
    }
}

#[derive(Debug, Clone, PartialEq)]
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
    pub module_basename_start: usize,
    pub file_basename_start: usize,
    pub offset: u64,
    pub is_eval_frame: bool,
    pub should_ignore: bool,
}

#[derive(Default)]
pub struct NativeSymbolFlags {
    pub is_eval_frame: bool,
    pub is_python_runtime: bool,
}

impl NativeSymbol {
    pub fn with_flags(
        name: impl Into<Rc<str>>,
        source: SourceLocation,
        module: impl Into<Rc<str>>,
        offset: u64,
        flags: NativeSymbolFlags,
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
            is_eval_frame: flags.is_eval_frame,
            should_ignore: flags.is_python_runtime,
        }
    }
}

impl NativeFrame {
    #[must_use]
    #[inline]
    pub fn module_name(&self) -> Option<&str> {
        self.symbol
            .as_deref()
            .map(|symbol| symbol.module.as_ref())
            .or_else(|| self.module.as_deref().map(NativeModule::name))
    }

    #[must_use]
    #[inline]
    pub fn module_rc(&self) -> Option<&Rc<str>> {
        self.symbol
            .as_ref()
            .map(|symbol| &symbol.module)
            .or_else(|| self.module.as_deref().map(NativeModule::name_rc))
    }

    #[must_use]
    #[inline]
    pub fn module_offset(&self) -> Option<u64> {
        self.symbol
            .as_deref()
            .map(|symbol| symbol.offset)
            .or_else(|| self.module.as_deref()?.offset(self.pc))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum NativeUnwindStopReason {
    Complete,
    MaxFrames,
    FramehopError(NativeFramehopErrorKind),
}

/// Frames from innermost (top) to outermost (bottom).
#[derive(Debug, Clone, PartialEq)]
pub struct NativeStack {
    pub frames: Vec<NativeFrame>,
    pub stop_reason: NativeUnwindStopReason,
}

impl NativeStack {
    #[must_use]
    pub(crate) fn with_stop_reason(
        frames: Vec<NativeFrame>,
        stop_reason: NativeUnwindStopReason,
    ) -> Self {
        Self {
            frames,
            stop_reason,
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    #[must_use]
    pub fn framehop_error_kind(&self) -> Option<NativeFramehopErrorKind> {
        match self.stop_reason {
            NativeUnwindStopReason::FramehopError(kind) => Some(kind),
            _ => None,
        }
    }

    // Exhaustive so new stop reasons must decide whether they truncate
    #[must_use]
    pub fn is_truncated(&self) -> bool {
        match self.stop_reason {
            NativeUnwindStopReason::Complete => false,
            NativeUnwindStopReason::MaxFrames | NativeUnwindStopReason::FramehopError(_) => true,
        }
    }
}

#[derive(Default)]
pub struct NativeUnwinderStats {
    samples_captured: u64,
    frames_unwound: u64,
    symbols_resolved: u64,
    symbol_failures: u64,
    module_refreshes: u64,
}

impl NativeUnwinderStats {
    pub(crate) fn record_sample(&mut self) {
        self.samples_captured += 1;
    }

    pub(crate) fn record_frames(&mut self, count: u64) {
        self.frames_unwound += count;
    }

    pub(crate) fn record_symbols(&mut self, resolved: u64, failures: u64) {
        self.symbols_resolved += resolved;
        self.symbol_failures += failures;
    }

    pub(crate) fn record_module_refresh(&mut self) {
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

pub struct NativeConfig {
    pub symbolization_mode: NativeSymbolizationMode,
    pub inline_frames: bool,
    pub max_frames: NonZeroUsize,
    pub hide_python_runtime: bool,
}

impl Default for NativeConfig {
    fn default() -> Self {
        Self {
            symbolization_mode: NativeSymbolizationMode::Full,
            inline_frames: true,
            max_frames: match NonZeroUsize::new(1024) {
                Some(value) => value,
                None => NonZeroUsize::MIN,
            },
            hide_python_runtime: false,
        }
    }
}

/// Amount of native symbol detail requested by the caller.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NativeSymbolizationMode {
    /// On Linux, resolve exported function names from the ELF `.dynsym` table
    /// without loading `.symtab` or DWARF. Other platforms use their minimal
    /// function-symbol lookup.
    Dynsym,
    /// Resolve function names without loading DWARF.
    Functions,
    /// Load all available debug information, including source lines and inlines.
    #[default]
    Full,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basename_offset_preserves_long_paths() {
        let path = format!("{}/module.so", "a".repeat(70_000));

        assert_eq!(basename_start(&path), 70_001);
    }

    #[test]
    fn test_framehop_error_kind_extraction() {
        let stack = NativeStack::with_stop_reason(
            Vec::new(),
            NativeUnwindStopReason::FramehopError(NativeFramehopErrorKind::CouldNotReadStack),
        );
        assert_eq!(
            stack.framehop_error_kind(),
            Some(NativeFramehopErrorKind::CouldNotReadStack)
        );
    }
}

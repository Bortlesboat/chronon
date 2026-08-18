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
pub struct SourceLocation<P = Rc<str>> {
    pub file: Option<P>,
    pub line: Option<u32>,
    pub column: Option<u32>,
    pub function_start_line: Option<u32>,
    pub function_start_column: Option<u32>,
}

impl<P> Default for SourceLocation<P> {
    fn default() -> Self {
        Self {
            file: None,
            line: None,
            column: None,
            function_start_line: None,
            function_start_column: None,
        }
    }
}

/// Debug line and column numbers are one-based, leaving this value as a sentinel.
const ABSENT: u32 = u32::MAX;

#[inline]
fn pack_optional(value: Option<u32>) -> u32 {
    match value {
        Some(value) => value.min(ABSENT - 1),
        None => ABSENT,
    }
}

#[inline]
fn unpack_optional(value: u32) -> Option<u32> {
    (value != ABSENT).then_some(value)
}

#[inline]
fn pack_basename_start(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(0)
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) struct NativeSymbolPath {
    path: Rc<str>,
    basename_start: u32,
}

impl NativeSymbolPath {
    #[inline]
    pub(crate) fn shared(path: Rc<str>) -> Rc<Self> {
        let basename_start = pack_basename_start(basename_start(&path));
        Rc::new(Self {
            path,
            basename_start,
        })
    }

    #[inline]
    fn basename_start(&self) -> usize {
        self.basename_start as usize
    }

    fn as_rc(&self) -> &Rc<str> {
        &self.path
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub struct NativeModule {
    path: Rc<NativeSymbolPath>,
    base_avma: Option<u64>,
}

impl NativeModule {
    pub(crate) fn new(path: Rc<NativeSymbolPath>, base_avma: Option<u64>) -> Self {
        Self { path, base_avma }
    }

    #[must_use]
    #[inline]
    pub fn name(&self) -> &str {
        &self.path.path
    }

    #[must_use]
    #[inline]
    pub fn name_rc(&self) -> &Rc<str> {
        self.path.as_rc()
    }

    #[inline]
    pub(crate) fn symbol_path(&self) -> &Rc<NativeSymbolPath> {
        &self.path
    }

    #[must_use]
    #[inline]
    pub fn offset(&self, pc: u64) -> Option<u64> {
        pc.checked_sub(self.base_avma?)
    }
}

#[derive(Clone, PartialEq)]
pub struct NativeSymbol {
    pub name: Rc<str>,
    file: Option<Rc<NativeSymbolPath>>,
    module: Rc<NativeSymbolPath>,
    pub offset: u64,
    line: u32,
    column: u32,
    function_start_line: u32,
    function_start_column: u32,
    pub is_eval_frame: bool,
    pub should_ignore: bool,
}

impl std::fmt::Debug for NativeSymbol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeSymbol")
            .field("name", &self.name)
            .field("file", &self.file())
            .field("line", &self.line())
            .field("column", &self.column())
            .field("function_start_line", &self.function_start_line())
            .field("function_start_column", &self.function_start_column())
            .field("module", &self.module())
            .field("module_basename_start", &self.module_basename_start())
            .field("file_basename_start", &self.file_basename_start())
            .field("offset", &self.offset)
            .field("is_eval_frame", &self.is_eval_frame)
            .field("should_ignore", &self.should_ignore)
            .finish()
    }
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
        let SourceLocation {
            file,
            line,
            column,
            function_start_line,
            function_start_column,
        } = source;
        Self::with_shared_paths(
            name,
            SourceLocation {
                file: file.map(NativeSymbolPath::shared),
                line,
                column,
                function_start_line,
                function_start_column,
            },
            NativeSymbolPath::shared(module.into()),
            offset,
            flags,
        )
    }

    pub(crate) fn with_shared_paths(
        name: impl Into<Rc<str>>,
        source: SourceLocation<Rc<NativeSymbolPath>>,
        module: Rc<NativeSymbolPath>,
        offset: u64,
        flags: NativeSymbolFlags,
    ) -> Self {
        Self {
            name: name.into(),
            file: source.file,
            module,
            offset,
            line: pack_optional(source.line),
            column: pack_optional(source.column),
            function_start_line: pack_optional(source.function_start_line),
            function_start_column: pack_optional(source.function_start_column),
            is_eval_frame: flags.is_eval_frame,
            should_ignore: flags.is_python_runtime,
        }
    }

    #[must_use]
    #[inline]
    pub fn file(&self) -> Option<&str> {
        self.file.as_deref().map(|file| file.as_rc().as_ref())
    }

    #[must_use]
    #[inline]
    pub fn file_rc(&self) -> Option<&Rc<str>> {
        self.file.as_deref().map(NativeSymbolPath::as_rc)
    }

    #[must_use]
    #[inline]
    pub fn module(&self) -> &str {
        self.module.as_rc()
    }

    #[must_use]
    #[inline]
    pub fn module_rc(&self) -> &Rc<str> {
        self.module.as_rc()
    }

    #[must_use]
    #[inline]
    pub fn file_or_module(&self) -> &str {
        self.file().unwrap_or_else(|| self.module())
    }

    #[must_use]
    #[inline]
    pub fn file_or_module_rc(&self) -> &Rc<str> {
        self.file_rc().unwrap_or_else(|| self.module_rc())
    }

    #[must_use]
    #[inline]
    pub fn line(&self) -> Option<u32> {
        unpack_optional(self.line)
    }

    #[must_use]
    #[inline]
    pub fn column(&self) -> Option<u32> {
        unpack_optional(self.column)
    }

    #[must_use]
    #[inline]
    pub fn function_start_line(&self) -> Option<u32> {
        unpack_optional(self.function_start_line)
    }

    #[must_use]
    #[inline]
    pub fn function_start_column(&self) -> Option<u32> {
        unpack_optional(self.function_start_column)
    }

    #[must_use]
    #[inline]
    pub fn module_basename_start(&self) -> usize {
        self.module.basename_start()
    }

    #[must_use]
    #[inline]
    pub fn file_basename_start(&self) -> usize {
        self.file
            .as_deref()
            .map_or(0, NativeSymbolPath::basename_start)
    }
}

impl NativeFrame {
    #[must_use]
    #[inline]
    pub fn module_name(&self) -> Option<&str> {
        self.symbol
            .as_deref()
            .map(NativeSymbol::module)
            .or_else(|| self.module.as_deref().map(NativeModule::name))
    }

    #[must_use]
    #[inline]
    pub fn module_rc(&self) -> Option<&Rc<str>> {
        self.symbol
            .as_deref()
            .map(NativeSymbol::module_rc)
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
    fn native_symbol_stays_packed() {
        assert_eq!(std::mem::size_of::<NativeSymbol>(), 64);
    }

    #[test]
    fn optional_fields_round_trip() {
        let symbol = NativeSymbol::with_flags(
            "func",
            SourceLocation {
                file: Some(Rc::from("/tmp/dir/source.c")),
                line: Some(12),
                column: None,
                function_start_line: Some(0),
                function_start_column: Some(u32::MAX),
            },
            "/tmp/dir/module.so",
            0x10,
            NativeSymbolFlags::default(),
        );

        assert_eq!(symbol.line(), Some(12));
        assert_eq!(symbol.column(), None);
        assert_eq!(symbol.function_start_line(), Some(0));
        // An implausible u32::MAX clamps rather than reading back as absent.
        assert_eq!(symbol.function_start_column(), Some(u32::MAX - 1));
        assert_eq!(
            &symbol.module()[symbol.module_basename_start()..],
            "module.so"
        );
        assert_eq!(
            &symbol.file().unwrap()[symbol.file_basename_start()..],
            "source.c"
        );
    }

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

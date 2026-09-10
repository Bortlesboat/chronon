//! Native engine shared model types.

use std::num::NonZeroUsize;
use std::rc::Rc;

use crate::basename_start;
pub use crate::types::unwind_diagnostics::NativeUnwindFallbackKind;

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
/// A native frame and its best available resolution.
pub struct NativeFrame {
    /// Program counter in the target address space.
    pub pc: u64,
    /// Best resolution produced by symbolization.
    pub resolution: NativeFrameResolution,
    /// Whether this activation belongs to the Python runtime image.
    pub is_python_runtime: bool,
    /// User-space or kernel origin.
    pub kind: NativeFrameKind,
}

#[derive(Debug, Clone, Default, PartialEq)]
/// Symbolization can stop at the module level without finding a symbol.
pub enum NativeFrameResolution {
    /// No reliable module or symbol was found.
    #[default]
    Unknown,
    /// The module is known but no symbol was found.
    Module(NativeModuleRef),
    /// Symbol and optional source data were found.
    Symbol(NativeSymbolRef),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
/// Whether a frame came from user space or the kernel.
pub enum NativeFrameKind {
    /// A user-space native frame.
    #[default]
    Native,
    /// A kernel frame.
    Kernel,
}

/// Shared ownership of a resolved native symbol.
pub type NativeSymbolRef = Rc<NativeSymbol>;
/// Shared ownership of module metadata.
pub type NativeModuleRef = Rc<NativeModule>;

/// Bundles source-location fields to reduce function argument counts.
pub struct SourceLocation<P = Rc<str>> {
    /// Source file path, when debug data provides one.
    pub file: Option<P>,
    /// Source line reported for the instruction.
    pub line: Option<u32>,
    /// Source column reported for the instruction.
    pub column: Option<u32>,
    /// Line where the containing function starts.
    pub function_start_line: Option<u32>,
    /// Column where the containing function starts.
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

#[derive(Clone, Copy, PartialEq)]
struct PackedOptionalU32(u32);

impl PackedOptionalU32 {
    #[inline]
    fn new(value: Option<u32>) -> Self {
        Self(value.unwrap_or_default())
    }

    #[inline]
    fn get(self, present: bool) -> Option<u32> {
        present.then_some(self.0)
    }
}

#[derive(Clone, Copy, PartialEq)]
struct PackedSourceLocation {
    line: PackedOptionalU32,
    column: PackedOptionalU32,
    function_start_line: PackedOptionalU32,
    function_start_column: PackedOptionalU32,
    presence: u8,
}

impl PackedSourceLocation {
    const LINE: u8 = 1 << 0;
    const COLUMN: u8 = 1 << 1;
    const FUNCTION_LINE: u8 = 1 << 2;
    const FUNCTION_COLUMN: u8 = 1 << 3;

    fn new<P>(source: &SourceLocation<P>) -> Self {
        let presence = (u8::from(source.line.is_some()) * Self::LINE)
            | (u8::from(source.column.is_some()) * Self::COLUMN)
            | (u8::from(source.function_start_line.is_some()) * Self::FUNCTION_LINE)
            | (u8::from(source.function_start_column.is_some()) * Self::FUNCTION_COLUMN);
        Self {
            line: PackedOptionalU32::new(source.line),
            column: PackedOptionalU32::new(source.column),
            function_start_line: PackedOptionalU32::new(source.function_start_line),
            function_start_column: PackedOptionalU32::new(source.function_start_column),
            presence,
        }
    }

    fn line(self) -> Option<u32> {
        self.line.get(self.presence & Self::LINE != 0)
    }

    fn column(self) -> Option<u32> {
        self.column.get(self.presence & Self::COLUMN != 0)
    }

    fn function_start_line(self) -> Option<u32> {
        self.function_start_line
            .get(self.presence & Self::FUNCTION_LINE != 0)
    }

    fn function_start_column(self) -> Option<u32> {
        self.function_start_column
            .get(self.presence & Self::FUNCTION_COLUMN != 0)
    }
}

#[inline]
fn pack_basename_start(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

#[derive(Debug, PartialEq, Eq, Hash)]
/// A module path with a cached basename offset.
#[doc(hidden)]
pub struct NativeSymbolPath {
    path: Rc<str>,
    basename_start: u32,
}

impl NativeSymbolPath {
    #[inline]
    pub fn shared(path: impl Into<Rc<str>>) -> Rc<Self> {
        let path = path.into();
        let basename_start = pack_basename_start(basename_start(&path));
        Rc::new(Self {
            path,
            basename_start,
        })
    }

    #[inline]
    fn basename_start(&self) -> usize {
        // Paths longer than u32::MAX use the sentinel and are scanned on access.
        if self.basename_start == u32::MAX {
            basename_start(&self.path)
        } else {
            self.basename_start as usize
        }
    }

    fn as_rc(&self) -> &Rc<str> {
        &self.path
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
/// Module identity and the base used for address conversion.
pub struct NativeModule {
    path: Rc<NativeSymbolPath>,
    identity: Rc<str>,
    base: NativeModuleBase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[doc(hidden)]
/// Image bases support normal offsets. Mapping bases are fallback-only.
pub enum NativeModuleBase {
    Image(u64),
    Mapping(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
/// A stable unresolved-frame key when module metadata is available.
pub enum UnresolvedFrameIdentity<M> {
    /// Raw program counter when module metadata cannot provide a stable key.
    Address(u64),
    /// Module identity plus an offset from its image or mapping base.
    ModuleOffset {
        /// Stable module identity.
        module: M,
        /// Byte offset from the selected base.
        offset: u64,
    },
}

/// Return the basename stored in an unresolved module identity.
/// Decode the display name from a path or an internal NUL-separated identity.
#[must_use]
pub fn unresolved_module_display_name(identity: &str) -> &str {
    identity.strip_prefix('\0').map_or_else(
        || &identity[basename_start(identity)..],
        |encoded| encoded.split_once('\0').map_or(encoded, |(name, _)| name),
    )
}

impl<M> UnresolvedFrameIdentity<M> {
    #[must_use]
    pub fn as_ref(&self) -> UnresolvedFrameIdentity<&M> {
        match self {
            Self::Address(pc) => UnresolvedFrameIdentity::Address(*pc),
            Self::ModuleOffset { module, offset } => UnresolvedFrameIdentity::ModuleOffset {
                module,
                offset: *offset,
            },
        }
    }

    #[must_use]
    pub fn map_module<N>(self, map: impl FnOnce(M) -> N) -> UnresolvedFrameIdentity<N> {
        match self {
            Self::Address(pc) => UnresolvedFrameIdentity::Address(pc),
            Self::ModuleOffset { module, offset } => UnresolvedFrameIdentity::ModuleOffset {
                module: map(module),
                offset,
            },
        }
    }
}

impl<T: Clone> UnresolvedFrameIdentity<&T> {
    #[must_use]
    pub fn cloned(self) -> UnresolvedFrameIdentity<T> {
        self.map_module(Clone::clone)
    }
}

impl NativeModule {
    pub fn new(path: Rc<NativeSymbolPath>, identity: Rc<str>, base: NativeModuleBase) -> Self {
        Self {
            path,
            identity,
            base,
        }
    }

    #[must_use]
    #[inline]
    pub fn name(&self) -> &str {
        &self.path.path
    }

    #[inline]
    pub fn symbol_path(&self) -> &Rc<NativeSymbolPath> {
        &self.path
    }

    #[must_use]
    #[inline]
    /// Return a module-relative byte offset only when the image base is known.
    ///
    /// A mapping-start fallback is not precise enough for this public offset.
    pub fn offset(&self, pc: u64) -> Option<u64> {
        match self.base {
            NativeModuleBase::Image(base) => pc.checked_sub(base),
            NativeModuleBase::Mapping(_) => None,
        }
    }

    #[inline]
    fn fallback_offset(&self, pc: u64) -> Option<u64> {
        let base = match self.base {
            NativeModuleBase::Image(base) | NativeModuleBase::Mapping(base) => base,
        };
        pc.checked_sub(base)
    }
}

#[inline]
fn symbol_name_matches(name: &str, expected: &str) -> bool {
    name == expected
        || name
            .strip_prefix(expected)
            .is_some_and(|suffix| suffix.starts_with('.') || suffix.starts_with('@'))
}

#[inline]
fn symbol_name_matches_any(name: &str, expected: &[&str]) -> bool {
    expected
        .iter()
        .any(|candidate| symbol_name_matches(name, candidate))
}

#[cfg(target_os = "linux")]
fn is_native_bootstrap(func_name: &str, module: &str) -> bool {
    if module.starts_with("libc.")
        || module.starts_with("libc-")
        || module.starts_with("libpthread.")
        || module.starts_with("libpthread-")
        || module.starts_with("ld-musl-")
    {
        return true;
    }

    // Static runtimes place these entry points in the executable.
    symbol_name_matches_any(
        func_name,
        &[
            "_start",
            "start",
            "_libc_start_call_main",
            "__libc_start_call_main",
            "_libc_start_main",
            "__libc_start_main",
            "_libc_start_main_impl",
            "__libc_start_main_impl",
            "_libc_start_main_alias_1",
            "__libc_start_main_alias_1",
            "_libc_start_main_alias_2",
            "__libc_start_main_alias_2",
            "libc_start_main_stage2",
            "start_thread",
            "start_c11",
            "__pthread_start",
            "clone",
            "clone3",
            "__clone",
            "__clone3",
        ],
    )
}

#[cfg(target_os = "macos")]
fn is_native_bootstrap(func_name: &str, module: &str) -> bool {
    if module == "dyld"
        || module.starts_with("libdyld.")
        || module.starts_with("libsystem_pthread.")
    {
        return true;
    }

    symbol_name_matches_any(func_name, &["_start", "_dyld_start", "__dyld_start"])
}

#[derive(Clone, PartialEq)]
/// A resolved native symbol with compact source and path storage.
pub struct NativeSymbol {
    /// Function or inline-call name.
    pub name: Rc<str>,
    file: Option<Rc<NativeSymbolPath>>,
    module: Rc<NativeSymbolPath>,
    /// Byte offset of the sampled address from the module image base.
    pub offset: u64,
    source: PackedSourceLocation,
    /// Whether the containing image is the Python runtime.
    pub is_python_runtime: bool,
    /// Whether normal output should omit this symbol until hybrid merging.
    pub hidden_by_default: bool,
    /// Whether this symbol is platform process/thread bootstrap code.
    #[doc(hidden)]
    pub is_native_bootstrap: bool,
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
            .field("is_python_runtime", &self.is_python_runtime)
            .field("hidden_by_default", &self.hidden_by_default)
            .field("is_native_bootstrap", &self.is_native_bootstrap)
            .finish()
    }
}

impl NativeSymbol {
    /// Create a visible symbol that is not tagged as Python runtime code.
    pub fn new(
        name: impl Into<Rc<str>>,
        source: SourceLocation,
        module: impl Into<Rc<str>>,
        offset: u64,
    ) -> Self {
        Self::with_runtime_tag(name, source, module, offset, false)
    }

    /// Create a Python-runtime symbol hidden from normal native output.
    pub fn python_runtime(
        name: impl Into<Rc<str>>,
        source: SourceLocation,
        module: impl Into<Rc<str>>,
        offset: u64,
    ) -> Self {
        Self::with_runtime_tag(name, source, module, offset, true)
    }

    fn with_runtime_tag(
        name: impl Into<Rc<str>>,
        source: SourceLocation,
        module: impl Into<Rc<str>>,
        offset: u64,
        is_python_runtime: bool,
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
            NativeSymbolPath::shared(module),
            offset,
            is_python_runtime,
        )
    }

    /// Build a symbol while reusing interned file and module paths.
    pub fn with_shared_paths(
        name: impl Into<Rc<str>>,
        source: SourceLocation<Rc<NativeSymbolPath>>,
        module: Rc<NativeSymbolPath>,
        offset: u64,
        is_python_runtime: bool,
    ) -> Self {
        let packed_source = PackedSourceLocation::new(&source);
        let name = name.into();
        // Runtime activations are hidden until hybrid merging maps them to Python.
        let is_native_bootstrap = is_native_bootstrap(&name, module.as_rc());
        Self {
            name,
            file: source.file,
            module,
            offset,
            source: packed_source,
            is_python_runtime,
            hidden_by_default: is_python_runtime,
            is_native_bootstrap,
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
    /// Return the source file, or the module name when source data is absent.
    pub fn file_or_module(&self) -> &str {
        self.file().unwrap_or_else(|| self.module())
    }

    #[must_use]
    #[inline]
    /// Return the shared source file, or shared module name when it is absent.
    pub fn file_or_module_rc(&self) -> &Rc<str> {
        self.file_rc().unwrap_or_else(|| self.module_rc())
    }

    #[must_use]
    #[inline]
    pub fn line(&self) -> Option<u32> {
        self.source.line()
    }

    #[must_use]
    #[inline]
    pub fn column(&self) -> Option<u32> {
        self.source.column()
    }

    #[must_use]
    #[inline]
    pub fn function_start_line(&self) -> Option<u32> {
        self.source.function_start_line()
    }

    #[must_use]
    #[inline]
    pub fn function_start_column(&self) -> Option<u32> {
        self.source.function_start_column()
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
    /// Return the symbol only for a fully symbolized frame.
    pub fn symbol(&self) -> Option<&NativeSymbol> {
        match &self.resolution {
            NativeFrameResolution::Symbol(symbol) => Some(symbol.as_ref()),
            NativeFrameResolution::Unknown | NativeFrameResolution::Module(_) => None,
        }
    }

    #[doc(hidden)]
    #[must_use]
    #[inline]
    pub fn is_native_bootstrap(&self) -> bool {
        self.symbol()
            .is_some_and(|symbol| symbol.is_native_bootstrap)
    }

    #[must_use]
    #[inline]
    /// Return module-only resolution metadata.
    ///
    /// A symbolized frame also names its module, but use [`Self::module_name`]
    /// or [`Self::module_rc`] to get it.
    pub fn module(&self) -> Option<&NativeModule> {
        match &self.resolution {
            NativeFrameResolution::Module(module) => Some(module.as_ref()),
            NativeFrameResolution::Unknown | NativeFrameResolution::Symbol(_) => None,
        }
    }

    #[must_use]
    #[inline]
    /// Return the module name from either symbol or module-only resolution.
    pub fn module_name(&self) -> Option<&str> {
        self.symbol()
            .map(NativeSymbol::module)
            .or_else(|| self.module().map(NativeModule::name))
    }

    #[must_use]
    #[inline]
    /// Return the shared module name from either resolution form.
    pub fn module_rc(&self) -> Option<&Rc<str>> {
        self.symbol()
            .map(NativeSymbol::module_rc)
            .or_else(|| self.module().map(|module| module.path.as_rc()))
    }

    #[must_use]
    #[inline]
    /// Return the module-relative byte offset, when the image base is known.
    pub fn module_offset(&self) -> Option<u64> {
        self.symbol()
            .map(|symbol| symbol.offset)
            .or_else(|| self.module()?.offset(self.pc))
    }

    /// Stable identity for an unresolved frame. Mapped frames use their module
    /// and relative offset; frames without usable module metadata use the raw PC.
    #[must_use]
    #[inline]
    pub fn unresolved_identity(&self) -> UnresolvedFrameIdentity<&Rc<str>> {
        match self.module().and_then(|module| {
            module
                .fallback_offset(self.pc)
                .map(|offset| (&module.identity, offset))
        }) {
            Some((module, offset)) => UnresolvedFrameIdentity::ModuleOffset { module, offset },
            None => UnresolvedFrameIdentity::Address(self.pc),
        }
    }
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

#[derive(Debug, Clone, Copy, PartialEq)]
/// Native unwind and symbolization limits for one capture path.
pub struct NativeConfig {
    /// Amount of symbol data to load.
    pub symbolization_mode: NativeSymbolizationMode,
    /// Include inlined calls when debug data provides them.
    pub inline_frames: bool,
    /// Hard limit on native frames in one stack.
    pub max_frames: NonZeroUsize,
    /// Drop Python runtime activations before symbolization. Hybrid merging
    /// substitutes mapped activations first.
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

impl NativeSymbolizationMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dynsym => "dynsym",
            Self::Functions => "functions",
            Self::Full => "full",
        }
    }
}

impl std::str::FromStr for NativeSymbolizationMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "dynsym" => Ok(Self::Dynsym),
            "functions" => Ok(Self::Functions),
            "full" => Ok(Self::Full),
            _ => Err("expected dynsym, functions, or full".to_owned()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_bootstrap_classification_handles_runtime_modules_and_static_entry_points() {
        for (name, module) in [
            ("fun_271d0", "libc.so.6"),
            ("__libc_start_main_impl@@GLIBC_2.34", "application"),
            ("libc_start_main_stage2", "application"),
            ("start", "application"),
            ("stripped", "libc.musl-x86_64.so.1"),
            ("stripped", "libpthread.so.0"),
        ] {
            assert!(is_native_bootstrap(name, module), "{name} in {module}");
        }

        for (name, module) in [
            ("start_threadpool", "application"),
            ("malloc", "application"),
        ] {
            assert!(!is_native_bootstrap(name, module), "{name} in {module}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_bootstrap_classification_handles_runtime_modules_and_executable_start() {
        for (name, module) in [
            ("fun_8d50", "dyld"),
            ("stripped", "libsystem_pthread.dylib"),
            ("_start", "application"),
        ] {
            assert!(is_native_bootstrap(name, module), "{name} in {module}");
        }

        for name in ["_pthread_start", "start_wqthread", "start"] {
            assert!(!is_native_bootstrap(name, "application.dylib"), "{name}");
        }
    }

    #[test]
    fn native_symbol_stays_packed() {
        assert_eq!(std::mem::size_of::<NativeSymbol>(), 64);
    }

    #[test]
    fn unresolved_identity_uses_module_offset_across_load_addresses() {
        let path = NativeSymbolPath::shared("libfixture.so");
        let frame = |base, pc| NativeFrame {
            pc,
            resolution: NativeFrameResolution::Module(Rc::new(NativeModule::new(
                Rc::clone(&path),
                Rc::clone(path.as_rc()),
                NativeModuleBase::Image(base),
            ))),
            is_python_runtime: false,
            kind: NativeFrameKind::Native,
        };
        let first = frame(0x1000, 0x1234);
        let second = frame(0x5000, 0x5234);

        assert_eq!(first.unresolved_identity(), second.unresolved_identity());
        assert_eq!(
            first.unresolved_identity(),
            UnresolvedFrameIdentity::ModuleOffset {
                module: path.as_rc(),
                offset: 0x234,
            }
        );
    }

    #[test]
    fn optional_fields_round_trip() {
        let symbol = NativeSymbol::new(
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
        );

        assert_eq!(symbol.line(), Some(12));
        assert_eq!(symbol.column(), None);
        assert_eq!(symbol.function_start_line(), Some(0));
        assert_eq!(symbol.function_start_column(), Some(u32::MAX));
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
    fn unresolved_module_display_name_hides_identity_encoding() {
        assert_eq!(
            unresolved_module_display_name("/plugins/a/libplugin.so"),
            "libplugin.so"
        );
        assert_eq!(
            unresolved_module_display_name(concat!("\0libplugin.so", "\0", "2f706c7567696e73")),
            "libplugin.so"
        );
    }
}

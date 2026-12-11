//! Native frame, symbol, and module types shared by capture and output.

use std::rc::Rc;

use crate::basename_start;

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

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[inline]
fn symbol_name_matches(name: &str, expected: &str) -> bool {
    name == expected
        || name
            .strip_prefix(expected)
            .is_some_and(|suffix| suffix.starts_with('.') || suffix.starts_with('@'))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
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

/// Hosts without a native unwinder have no bootstrap frames to classify.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn is_native_bootstrap(_func_name: &str, _module: &str) -> bool {
    false
}

/// Reference point for the byte offset of a native instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeOffsetOrigin {
    /// Start of the module image.
    Module,
    /// Start of the function's address range.
    Function,
}

#[derive(Clone, PartialEq)]
/// A resolved native symbol with compact source and path storage.
pub struct NativeSymbol {
    /// Function or inline-call name.
    pub name: Rc<str>,
    file: Option<Rc<NativeSymbolPath>>,
    module: Rc<NativeSymbolPath>,
    /// Byte offset supplied by the symbol producer.
    pub offset: u64,
    /// Reference point for `offset`. Constructors leave this `None` until the
    /// symbol producer identifies the origin.
    pub offset_origin: Option<NativeOffsetOrigin>,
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
            .field("offset_origin", &self.offset_origin)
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
            offset_origin: None,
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
    /// Return the offset supplied by the symbol or computed from the module image base.
    /// A JIT symbol can use a function-relative offset. Use [`Self::offset_with_origin`]
    /// when the caller needs the reference point.
    pub fn module_offset(&self) -> Option<u64> {
        self.symbol()
            .map(|symbol| symbol.offset)
            .or_else(|| self.module()?.offset(self.pc))
    }

    /// Return the byte offset and its reference point when both are known.
    #[must_use]
    pub fn offset_with_origin(&self) -> Option<(u64, NativeOffsetOrigin)> {
        match &self.resolution {
            NativeFrameResolution::Symbol(symbol) => Some((symbol.offset, symbol.offset_origin?)),
            NativeFrameResolution::Module(module) => {
                Some((module.offset(self.pc)?, NativeOffsetOrigin::Module))
            }
            NativeFrameResolution::Unknown => None,
        }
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

        assert_eq!(
            first.offset_with_origin(),
            Some((0x234, NativeOffsetOrigin::Module))
        );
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

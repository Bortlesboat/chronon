//! Error types for native engine internals.

use std::path::PathBuf;

pub type Result<T> = std::result::Result<T, Error>;

/// Failure from capture, module discovery, unwinding, or symbolization.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("native unwinder is unavailable")]
    NativeUnwinderUnavailable,
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[cfg(target_os = "linux")]
    #[error("failed to parse process mappings: {source}")]
    ProcMapsParse {
        #[source]
        source: chronon_process::proc_maps::ProcMapsParseError,
    },
    #[error("{0}")]
    Process(#[from] chronon_process::Error),
    /// A module's half-open range has `start >= end`.
    #[error("invalid module address range 0x{start:x}..0x{end:x}")]
    InvalidModuleRange { start: u64, end: u64 },
    /// Sorted module ranges overlap and cannot support unambiguous lookup.
    #[error(
        "module address range starting at 0x{start:x} overlaps the previous range ending at 0x{previous_end:x}"
    )]
    OverlappingModuleRange { previous_end: u64, start: u64 },
    /// Captured registers do not match the unwinder architecture.
    #[error("cannot use {actual} registers on {expected} platform")]
    RegisterArchitectureMismatch {
        expected: &'static str,
        actual: &'static str,
    },
    #[error("failed to parse ELF {path}: {source}", path = path.display())]
    ElfParse {
        path: PathBuf,
        #[source]
        source: goblin::error::Error,
    },
    /// Reconstructing an ELF image from live process memory failed.
    ///
    /// Some validation failures have text but no underlying source error.
    #[error("memory {stage} recovery (pid {pid}): {detail}")]
    ElfRecovery {
        pid: i32,
        stage: &'static str,
        detail: String,
        #[source]
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    },
    #[error("{operation}: kern_return {code}")]
    MachKernel { operation: String, code: i32 },
    #[error("remote memory {operation}: {detail}")]
    RemoteMemory {
        operation: &'static str,
        detail: String,
    },
    #[error("module {operation}: {detail}")]
    ModuleState {
        operation: &'static str,
        detail: String,
    },
    #[error("failed to parse Mach-O {path}: {source}", path = path.display())]
    MachOParse {
        path: PathBuf,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("fat Mach-O {} has no slice for the current architecture", path.display())]
    MachOArchitectureUnavailable { path: PathBuf },
    #[error("truncated Mach-O {structure}")]
    MachOTruncated { structure: &'static str },
    #[error("remote image at 0x{address:x} has invalid Mach-O magic 0x{magic:x}")]
    MachOMagic { address: u64, magic: u32 },
    #[error("invalid Mach-O load command size {size}")]
    MachOLoadCommandSize { size: usize },
    #[error("invalid Mach-O section table size")]
    MachOSectionTableSize,
    #[error("invalid remote mapping for Mach-O section {name}")]
    MachOSectionMapping { name: String },
    #[error("Mach-O {context} range {start}..{end} exceeds file size {file_size}")]
    MachORangeOutOfBounds {
        context: &'static str,
        start: usize,
        end: usize,
        file_size: usize,
    },
    /// A borrowed Mach-O data source rejected a requested range or read.
    #[error("invalid Mach-O {context}: {source}")]
    MachODataSource {
        context: &'static str,
        #[source]
        source: goblin::error::Error,
    },
    /// An owned or remote Mach-O data operation failed.
    #[error("failed to {operation} Mach-O data: {source}")]
    MachODataError {
        operation: &'static str,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("symbol manager failed to {operation} for {}: {source}", path.display())]
    SymbolManager {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("integer overflow in {0}")]
    IntegerOverflow(&'static str),
    #[error("failed to read memory at 0x{address:x} (size {size}): {source}")]
    MemoryRead {
        address: usize,
        size: usize,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}

impl Error {
    /// Test the full source chain for a permission-denied error.
    #[must_use]
    pub fn is_permission_denied(&self) -> bool {
        chronon_process::is_permission_denied(self)
    }

    /// Return the first raw OS error code in the source chain.
    pub fn os_error_code(&self) -> Option<i32> {
        chronon_process::os_error_code(self)
    }
}

/// Renders an error together with its `source` chain, joined by `: `.
///
/// Needed where an error is logged through `Display` alone. Several variants
/// here and in `chronon_process` name only their own context and leave the
/// operating system cause to `source`, so `%error` on its own drops the errno.
#[cfg(target_os = "linux")]
pub(crate) struct ErrorChain<'a>(pub &'a (dyn std::error::Error + 'static));

#[cfg(target_os = "linux")]
impl std::fmt::Display for ErrorChain<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut rendered = self.0.to_string();
        let mut current = self.0.source();
        while let Some(error) = current {
            let text = error.to_string();
            // The variants disagree on whether their own `Display` already
            // interpolates the source: `chronon_process::Error::Io` renders
            // "IO error: {0}" and also returns that error from `source`, while
            // `MemoryRead` names only the address and size. Appending
            // unconditionally prints the cause twice for the former.
            if !rendered.ends_with(&text) {
                rendered.push_str(": ");
                rendered.push_str(&text);
            }
            current = error.source();
        }
        f.write_str(&rendered)
    }
}

//! Error types for native engine internals.

use std::path::PathBuf;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[cfg(target_os = "linux")]
    #[error("failed to parse process mappings: {source}")]
    ProcMapsParse {
        #[source]
        source: chronon_process::proc_maps::ProcMapsParseError,
    },
    #[error(transparent)]
    Process(#[from] chronon_process::Error),
    #[error("invalid module address range 0x{start:x}..0x{end:x}")]
    InvalidModuleRange { start: u64, end: u64 },
    #[error(
        "module address range starting at 0x{start:x} overlaps the previous range ending at 0x{previous_end:x}"
    )]
    OverlappingModuleRange { previous_end: u64, start: u64 },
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
    #[error("invalid Mach-O {context}: {source}")]
    MachODataSource {
        context: &'static str,
        #[source]
        source: goblin::error::Error,
    },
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

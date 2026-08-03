//! Platform-specific knobs for attaching to a live process.

/// How to attach to a live process.
///
/// Upper layers carry this as one opaque value instead of naming the
/// platform-specific parts, so nothing above `chronon-process` needs to know
/// that Linux has a memory-reader choice and other platforms do not. It is
/// field-less off Linux, which keeps those builds free of `cfg` at every
/// construction site.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProcessAttachOptions {
    #[cfg(target_os = "linux")]
    memory_reader: super::linux::LinuxMemoryReader,
}

impl ProcessAttachOptions {
    /// Read remote memory through the given backend.
    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn with_memory_reader(mut self, reader: super::linux::LinuxMemoryReader) -> Self {
        self.memory_reader = reader;
        self
    }

    /// The memory reader to attach with, before any kernel fallback.
    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn memory_reader(self) -> super::linux::LinuxMemoryReader {
        self.memory_reader
    }
}

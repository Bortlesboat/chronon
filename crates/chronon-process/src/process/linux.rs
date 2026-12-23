//! Linux-specific process memory reading implementation.
//! Linux process memory access through `process_vm_*` or procfs.

use crate::process::{read_each, ProcessAttachOptions, ProcessMemory, RemoteRead};
use crate::RemoteAddress;
use crate::{Error, MemoryOperation, Result};
use nix::sys::uio::{process_vm_readv, process_vm_writev, RemoteIoVec};
use smallvec::SmallVec;
use std::fs::{File, OpenOptions};
use std::io::{IoSlice, IoSliceMut};
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

/// Map I/O errors from /proc file operations to appropriate Error types.
#[inline]
fn map_proc_file_error(pid: i32, e: std::io::Error) -> Error {
    if e.kind() == std::io::ErrorKind::NotFound {
        Error::ProcessNotFound { pid }
    } else if e.kind() == std::io::ErrorKind::PermissionDenied {
        Error::permission_denied(format!("pid {pid}"))
    } else {
        Error::Io(e)
    }
}

/// The one target whose memory file another process opened for us.
static INHERITED_MEMORY: OnceLock<(i32, File)> = OnceLock::new();

/// Open a process's memory for reading and writing.
///
/// The file can go to a process that may not open it itself, see
/// [`inherit_memory`].
///
/// # Errors
/// Returns an error if the process is gone or this process may not access it.
pub fn open_memory(pid: i32) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(format!("/proc/{pid}/mem"))
}

/// Access `pid` through `memory`, a file that a parent process opened with
/// [`open_memory`].
///
/// With Yama's `ptrace_scope=1`, only an ancestor of a process may access its
/// memory. The kernel checks this when the file is opened, so an open file
/// works for other processes too. If this process may open the memory itself,
/// `memory` is dropped because `process_vm_readv` is faster.
pub fn inherit_memory(pid: i32, memory: File) {
    if open_memory(pid).is_err() {
        let _ = INHERITED_MEMORY.set((pid, memory));
    }
}

fn inherited_memory(pid: i32) -> Option<&'static File> {
    let (owner, memory) = INHERITED_MEMORY.get()?;
    (*owner == pid).then_some(memory)
}

/// A handle to a Linux process for memory reading.
/// A cloneable handle for one Linux process address space.
#[derive(Clone)]
pub struct LinuxProcess {
    /// Target process ID.
    pid: i32,
    memory: Arc<MemoryAccessState>,
    /// What the caller asked for. The reader actually used is this narrowed by
    /// kernel support, see [`LinuxProcess::effective_reader`].
    chosen_reader: LinuxMemoryReader,
}

/// Shared state for Linux process-memory access.
///
/// `/proc/<pid>/mem` reads and writes get separate lazy handles. The live
/// thread ID is also shared by clones for `process_vm_readv`.
struct MemoryAccessState {
    // Memory is process-wide, but Linux memory APIs require a live thread ID.
    // If the current target disappears, this is replaced with a surviving
    // thread ID; successful reads add no lookup syscalls.
    memory_tid: AtomicI32,
    reader: RwLock<Option<File>>,
    writer: RwLock<Option<File>>,
    /// Replaces both handles when this process may not open them.
    inherited: Option<&'static File>,
}

impl MemoryAccessState {
    #[must_use]
    fn new(pid: i32) -> Self {
        Self {
            memory_tid: AtomicI32::new(pid),
            reader: RwLock::new(None),
            writer: RwLock::new(None),
            inherited: inherited_memory(pid),
        }
    }

    fn with_file<T>(
        &self,
        cell: &RwLock<Option<File>>,
        write: bool,
        operation: impl FnOnce(&File) -> Result<T>,
    ) -> Result<T> {
        if let Some(file) = self.inherited {
            return operation(file);
        }

        let cached = cell
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(file) = cached.as_ref() {
            return operation(file);
        }
        drop(cached);

        let mut slot = cell
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(file) = slot.as_ref() {
            return operation(file);
        }
        let pid = self.memory_tid.load(Ordering::Relaxed);
        let file = OpenOptions::new()
            .read(true)
            .write(write)
            .open(format!("/proc/{pid}/mem"))
            .map_err(|error| map_proc_file_error(pid, error))?;
        operation(slot.insert(file))
    }

    fn invalidate(&self) {
        *self
            .reader
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .writer
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Read at `address`, returning how many bytes were read.
    ///
    /// A short read is reported as-is; use [`Self::read_exact_at`] when the
    /// whole buffer must be filled.
    ///
    /// # Errors
    /// Returns an error if the procfs memory file cannot be opened or read.
    fn read_at(&self, address: usize, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.with_file(&self.reader, false, |file| read_at(file, address, buf))
    }

    fn read_exact_at(&self, address: usize, buf: &mut [u8]) -> Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        self.with_file(&self.reader, false, |file| {
            read_exact_at(file, address, buf)
        })
    }

    /// Fill each read in turn, reusing one open handle.
    fn read_each(&self, reads: &mut [RemoteRead<'_>]) -> Result<()> {
        if reads.iter().all(|read| read.buf.is_empty()) {
            return Ok(());
        }
        self.with_file(&self.reader, false, |file| {
            for read in reads.iter_mut().filter(|read| !read.buf.is_empty()) {
                read_exact_at(file, read.addr.as_usize(), read.buf)?;
            }
            Ok(())
        })
    }

    fn write_all_at(&self, address: usize, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        self.with_file(&self.writer, true, |file| {
            file.write_all_at(data, address as u64)
                .map_err(|source| Error::memory_write(address, data.len(), source))
        })
    }
}

fn read_at(file: &File, address: usize, buf: &mut [u8]) -> Result<usize> {
    file.read_at(buf, address as u64)
        .map_err(|source| Error::memory_read(address, buf.len(), source))
}

fn read_exact_at(file: &File, address: usize, buf: &mut [u8]) -> Result<()> {
    file.read_exact_at(buf, address as u64)
        .map_err(|source| Error::memory_read(address, buf.len(), source))
}

/// Linux remote-process memory access method.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LinuxMemoryReader {
    /// Use `process_vm_readv`, falling back to `/proc/<pid>/mem` on `ENOSYS`.
    #[default]
    ProcessVmReadv,
    /// Read through `/proc/<pid>/mem`.
    ProcMem,
}

/// Whether this kernel lacks `process_vm_readv`.
///
/// Global because `ENOSYS` describes the kernel, not the target: a process we
/// cannot read fails with `EPERM`/`EFAULT` instead. Only ever set.
static VM_READV_MISSING: AtomicBool = AtomicBool::new(false);

/// Resolve the reader to use. Call once when building a reader, not per read.
#[must_use]
pub fn resolve_reader(chosen: LinuxMemoryReader) -> LinuxMemoryReader {
    match chosen {
        LinuxMemoryReader::ProcMem => LinuxMemoryReader::ProcMem,
        LinuxMemoryReader::ProcessVmReadv => {
            chosen.on_kernel(!VM_READV_MISSING.load(Ordering::Relaxed))
        }
    }
}

/// Record that `process_vm_readv` is unavailable, so later readers skip it.
fn note_vm_readv_missing() {
    VM_READV_MISSING.store(true, Ordering::Relaxed);
}

/// Whether this error means the kernel has no `process_vm_readv`.
fn is_vm_readv_missing(error: &Error) -> bool {
    match error {
        Error::MemoryRead { source, .. } | Error::MemoryWrite { source, .. } => {
            source.raw_os_error() == Some(libc::ENOSYS)
        }
        _ => false,
    }
}

impl LinuxMemoryReader {
    /// Every reader, in the order they should be offered to users.
    pub const ALL: [Self; 2] = [Self::ProcessVmReadv, Self::ProcMem];

    /// The name this reader is selected by.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::ProcessVmReadv => "process-vm-readv",
            Self::ProcMem => "proc-mem",
        }
    }

    /// The syscall or file this reader goes through, for display.
    #[must_use]
    pub fn description(self) -> &'static str {
        match self {
            Self::ProcessVmReadv => "process_vm_readv",
            Self::ProcMem => "/proc/<pid>/mem",
        }
    }

    /// This reader as usable on a kernel that may lack `process_vm_readv`.
    #[must_use]
    pub fn on_kernel(self, has_vm_readv: bool) -> Self {
        match self {
            Self::ProcessVmReadv if !has_vm_readv => Self::ProcMem,
            reader => reader,
        }
    }
}

/// No memory reader goes by the given name.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown memory reader `{value}`, expected one of: {}", accepted())]
pub struct UnknownMemoryReader {
    /// Unrecognized command-line or configuration value.
    pub value: String,
}

fn accepted() -> String {
    LinuxMemoryReader::ALL
        .map(LinuxMemoryReader::name)
        .join(", ")
}

impl std::str::FromStr for LinuxMemoryReader {
    type Err = UnknownMemoryReader;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|reader| reader.name() == value)
            .ok_or_else(|| UnknownMemoryReader {
                value: value.to_owned(),
            })
    }
}

impl LinuxProcess {
    /// Attach to a process by PID.
    ///
    /// This does not actually attach via ptrace: it just sets up
    /// the structures needed to read memory. The actual read will
    /// fail if permissions are insufficient.
    ///
    /// # Errors
    /// Returns an error if the process does not exist.
    pub fn new(pid: i32) -> Result<Self> {
        Self::with_options(pid, ProcessAttachOptions::default())
    }

    /// Attach to a process by PID with the given options.
    ///
    /// # Errors
    /// Returns an error if the process does not exist.
    pub fn with_options(pid: i32, options: ProcessAttachOptions) -> Result<Self> {
        if !pid_exists(pid) {
            return Err(Error::ProcessNotFound { pid });
        }

        Ok(Self::without_liveness_check_with_options(pid, options))
    }

    /// Build a handle without the `/proc/<pid>` liveness precheck.
    ///
    /// The precheck only converts a later read failure into an earlier
    /// [`Error::ProcessNotFound`]; it guarantees nothing, since the target can
    /// exit immediately after it passes. Callers that already hold the target
    /// stopped skip it as redundant. Reads still fail if the process is gone.
    #[must_use]
    pub fn without_liveness_check(pid: i32) -> Self {
        Self::without_liveness_check_with_options(pid, ProcessAttachOptions::default())
    }

    /// Build a handle with the selected attach options and no liveness precheck.
    #[must_use]
    pub fn without_liveness_check_with_options(pid: i32, options: ProcessAttachOptions) -> Self {
        Self {
            pid,
            memory: Arc::new(MemoryAccessState::new(pid)),
            chosen_reader: options.memory_reader(),
        }
    }

    /// The reader the caller asked for, before any kernel fallback.
    #[must_use]
    pub fn chosen_reader(&self) -> LinuxMemoryReader {
        self.chosen_reader
    }

    /// The reader actually in use: the caller's choice narrowed by whether this
    /// kernel has `process_vm_readv` and lets this process use it.
    #[must_use]
    pub fn effective_reader(&self) -> LinuxMemoryReader {
        if self.memory.inherited.is_some() {
            return LinuxMemoryReader::ProcMem;
        }
        resolve_reader(self.chosen_reader)
    }

    /// Drop cached proc-mem descriptors and reset process-memory access to the
    /// process leader.
    pub fn invalidate_memory_handles(&self) {
        self.memory.memory_tid.store(self.pid, Ordering::Relaxed);
        self.memory.invalidate();
    }

    fn memory_tid(&self) -> i32 {
        self.memory.memory_tid.load(Ordering::Relaxed)
    }

    fn with_read_retry<T>(&self, mut operation: impl FnMut() -> Result<T>) -> Result<T> {
        match operation() {
            Err(error) if error.is_process_gone() => {
                // Stay off this path during normal reads: scan procfs only if
                // the current target disappears.
                // Some kernels need a live thread ID. Scan only after the current ID fails.
                let stale = self.memory_tid();
                let replacement = std::fs::read_dir(format!("/proc/{}/task", self.pid))
                    .map_err(|source| map_proc_file_error(self.pid, source))?
                    .filter_map(std::result::Result::ok)
                    .filter_map(|entry| entry.file_name().to_str()?.parse::<i32>().ok())
                    .find(|tid| *tid != stale && *tid != self.pid)
                    .ok_or(Error::ProcessNotFound { pid: self.pid })?;
                self.memory.memory_tid.store(replacement, Ordering::Relaxed);
                operation()
            }
            result => result,
        }
    }

    fn uses_proc_mem(&self) -> bool {
        self.effective_reader() == LinuxMemoryReader::ProcMem
    }

    fn with_enosys_fallback<T>(
        &self,
        primary: Result<T>,
        fallback: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        match primary {
            Err(ref error) if is_vm_readv_missing(error) => {
                note_vm_readv_missing();
                fallback()
            }
            result => result,
        }
    }

    /// Read using `process_vm_readv` (primary method).
    fn read_via_process_vm_readv(&self, addr: usize, buf: &mut [u8]) -> Result<()> {
        let buf_len = buf.len();
        let mut total_read = 0usize;

        while total_read < buf_len {
            let current_addr = addr + total_read;
            let bytes_read =
                self.read_partial_via_process_vm_readv(current_addr, &mut buf[total_read..])?;

            if bytes_read == 0 {
                return Err(Error::memory_unmapped(
                    MemoryOperation::Read,
                    addr,
                    buf_len,
                    total_read,
                ));
            }

            total_read += bytes_read;
        }

        Ok(())
    }

    /// Read several independent ranges using one `process_vm_readv` call.
    fn read_vectored_via_process_vm_readv(&self, reads: &mut [RemoteRead<'_>]) -> Result<()> {
        let mut nonempty_count: usize = 0;
        let mut first_addr: usize = 0;
        let mut total_len: usize = 0;
        for read in reads.iter() {
            if read.buf.is_empty() {
                continue;
            }
            if nonempty_count == 0 {
                first_addr = read.addr.as_usize();
            }
            nonempty_count += 1;
            total_len += read.buf.len();
        }

        if nonempty_count == 0 {
            return Ok(());
        }

        // Kernel caps iovec count at UIO_MAXIOV; fall back to per-range reads
        // when callers pass more than the syscall can ingest in one batch.
        if nonempty_count > libc::UIO_MAXIOV as usize {
            return read_each(self, reads);
        }

        let nix_pid = nix::unistd::Pid::from_raw(self.memory_tid());
        let bytes_read = {
            let mut local_iov: SmallVec<[IoSliceMut<'_>; 4]> = SmallVec::new();
            let mut remote_iov: SmallVec<[RemoteIoVec; 4]> = SmallVec::new();
            for read in reads.iter_mut().filter(|read| !read.buf.is_empty()) {
                remote_iov.push(RemoteIoVec {
                    base: read.addr.as_usize(),
                    len: read.buf.len(),
                });
                local_iov.push(IoSliceMut::new(read.buf));
            }
            process_vm_readv(nix_pid, local_iov.as_mut_slice(), remote_iov.as_slice()).map_err(
                |error| Error::memory_read(first_addr, total_len, std::io::Error::from(error)),
            )?
        };

        if bytes_read == total_len {
            return Ok(());
        }

        // process_vm_readv may short-read around an invalid iovec without
        // surfacing which one failed; re-read individually to expose the bad range.
        read_each(self, reads)
    }

    /// Read using `/proc/<pid>/mem` (fallback method).
    fn read_via_proc_mem(&self, addr: usize, buf: &mut [u8]) -> Result<()> {
        self.memory.read_exact_at(addr, buf)
    }

    fn read_vectored_via_proc_mem(&self, reads: &mut [RemoteRead<'_>]) -> Result<()> {
        self.memory.read_each(reads)
    }

    fn read_partial_via_proc_mem(&self, addr: usize, buf: &mut [u8]) -> Result<usize> {
        let bytes = self.memory.read_at(addr, buf)?;
        if bytes == 0 && !buf.is_empty() {
            return Err(Error::memory_unmapped(
                MemoryOperation::Read,
                addr,
                buf.len(),
                0,
            ));
        }
        Ok(bytes)
    }

    fn read_partial_via_process_vm_readv(&self, addr: usize, buf: &mut [u8]) -> Result<usize> {
        let nix_pid = nix::unistd::Pid::from_raw(self.memory_tid());
        let mut local_iov = [IoSliceMut::new(buf)];
        let remote_iov = [RemoteIoVec {
            base: addr,
            len: local_iov[0].len(),
        }];
        process_vm_readv(nix_pid, &mut local_iov, &remote_iov).map_err(|error| {
            Error::memory_read(addr, remote_iov[0].len, std::io::Error::from(error))
        })
    }

    /// Read page by page, keeping whatever prefix is mapped.
    ///
    /// `process_vm_readv` rejects the whole request when any part of the range
    /// is unmapped, which is common at the far end of a stack. Walking in pages
    /// recovers the readable prefix.
    fn read_partial_by_page(&self, addr: usize, buf: &mut [u8]) -> Result<usize> {
        let page_size = crate::elf::system_page_size() as usize;
        let mut filled = 0;
        while filled < buf.len() {
            let current_addr = addr + filled;
            let to_page_boundary = page_size - current_addr % page_size;
            let chunk = to_page_boundary.min(buf.len() - filled);
            match self.read_partial_via_process_vm_readv(current_addr, &mut buf[filled..][..chunk])
            {
                Ok(0) => break,
                Ok(bytes) => {
                    let bytes = bytes.min(chunk);
                    filled += bytes;
                    if bytes < chunk {
                        break;
                    }
                }
                Err(error) if filled == 0 => return Err(error),
                Err(_) => break,
            }
        }
        if filled == 0 && !buf.is_empty() {
            return Err(Error::memory_unmapped(
                MemoryOperation::Read,
                addr,
                buf.len(),
                0,
            ));
        }
        Ok(filled)
    }

    /// Write using `process_vm_writev` (primary method).
    fn write_via_process_vm_writev(&self, addr: usize, data: &[u8]) -> Result<()> {
        let data_len = data.len();
        let nix_pid = nix::unistd::Pid::from_raw(self.pid);

        let mut total_written = 0usize;

        while total_written < data_len {
            let remaining = data_len - total_written;
            let current_addr = addr + total_written;

            let local_iov = [IoSlice::new(&data[total_written..])];
            let remote_iov = [RemoteIoVec {
                base: current_addr,
                len: remaining,
            }];

            let bytes_written =
                process_vm_writev(nix_pid, &local_iov, &remote_iov).map_err(|error| {
                    Error::memory_write(current_addr, remaining, std::io::Error::from(error))
                })?;

            if bytes_written == 0 {
                return Err(Error::memory_unmapped(
                    MemoryOperation::Write,
                    addr,
                    data_len,
                    total_written,
                ));
            }

            total_written += bytes_written;
        }

        Ok(())
    }

    /// Write using `/proc/<pid>/mem` (fallback method).
    fn write_via_proc_mem(&self, addr: usize, data: &[u8]) -> Result<()> {
        self.memory.write_all_at(addr, data)
    }

    fn read_partial_once(&self, addr: RemoteAddress, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let addr = addr.as_usize();
        if self.uses_proc_mem() {
            return self.read_partial_via_proc_mem(addr, buf);
        }

        let result = self.read_partial_via_process_vm_readv(addr, buf);
        match self.with_enosys_fallback(result, || self.read_partial_via_proc_mem(addr, buf)) {
            Ok(bytes) if bytes > 0 => Ok(bytes),
            Ok(_) => self.read_partial_by_page(addr, buf),
            Err(Error::MemoryRead { ref source, .. })
                if source.raw_os_error() == Some(libc::EFAULT) =>
            {
                self.read_partial_by_page(addr, buf)
            }
            Err(error) => Err(error),
        }
    }

    /// Read a partial range, failing over to a thread known to be live.
    ///
    /// The address space is process-wide; only the syscall's thread ID changes.
    pub fn read_partial_with_live_tid(
        &self,
        live_tid: i32,
        addr: RemoteAddress,
        buf: &mut [u8],
    ) -> Result<usize> {
        let current = self.memory_tid();
        match self.read_partial_once(addr, buf) {
            Err(error) if current != live_tid && error.is_process_gone() => {
                self.memory.memory_tid.store(live_tid, Ordering::Relaxed);
                self.read_partial_once(addr, buf)
            }
            result => result,
        }
    }
}

fn format_nul_separated_cmdline(bytes: &[u8]) -> Option<String> {
    // Ignore procfs padding after the final non-NUL byte.
    let end = bytes.iter().rposition(|&b| b != 0)? + 1;
    let command_line = String::from_utf8_lossy(&bytes[..end]).replace('\0', " ");
    (!command_line.is_empty()).then_some(command_line)
}

/// Read `/proc/PID/cmdline` and join its NUL-separated arguments with spaces.
///
/// Returns `None` if the process is gone or if procfs contains no arguments.
///
/// # Errors
///
/// Returns an error for procfs failures other than a missing process.
pub fn command_line(pid: i32) -> Result<Option<String>> {
    let bytes = match std::fs::read(format!("/proc/{pid}/cmdline")) {
        Ok(bytes) => bytes,
        Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => {
            return Ok(None);
        }
        Err(error) => {
            return Err(
                Error::Io(error).with_context(format!("failed to read command line for pid {pid}"))
            );
        }
    };
    Ok(format_nul_separated_cmdline(&bytes))
}

/// Whether `/proc/<pid>` exists. Zombies still count as existing.
#[inline]
pub(crate) fn pid_exists(pid: i32) -> bool {
    std::fs::metadata(format!("/proc/{pid}")).is_ok()
}

/// Resolve the owning uid of a live process from `/proc/<pid>`, or `None` if it
/// is gone or `/proc` is unreadable.
#[must_use]
pub(super) fn process_owner_uid(pid: i32) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(format!("/proc/{pid}"))
        .ok()
        .map(|meta| meta.uid())
}

/// Resolve the executable path for a process ID.
///
/// # Errors
/// Returns an error when `/proc/<pid>/exe` cannot be read for a reason other
/// than the process exiting.
pub fn executable_path(pid: i32) -> Result<Option<std::path::PathBuf>> {
    match std::fs::read_link(format!("/proc/{pid}/exe")) {
        Ok(path) => Ok(Some(path)),
        Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => Ok(None),
        Err(error) => {
            Err(Error::from(error).with_context(format!("failed to read executable for pid {pid}")))
        }
    }
}

pub(super) fn environment_variables(
    pid: i32,
    names: &[&str],
) -> Result<Vec<Result<Option<String>>>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let bytes = std::fs::read(format!("/proc/{pid}/environ"))
        .map_err(|err| map_proc_file_error(pid, err))?;
    Ok(super::environment_variables_from_nul_separated(
        &bytes, names,
    ))
}

impl ProcessMemory for LinuxProcess {
    fn read(&self, addr: RemoteAddress, buf: &mut [u8]) -> Result<()> {
        self.with_read_retry(|| {
            let addr = addr.as_usize();
            if self.uses_proc_mem() {
                return self.read_via_proc_mem(addr, buf);
            }
            let result = self.read_via_process_vm_readv(addr, buf);
            self.with_enosys_fallback(result, || self.read_via_proc_mem(addr, buf))
        })
    }

    fn read_vectored(&self, reads: &mut [RemoteRead<'_>]) -> Result<()> {
        self.with_read_retry(|| {
            if self.uses_proc_mem() {
                return self.read_vectored_via_proc_mem(reads);
            }
            let result = self.read_vectored_via_process_vm_readv(reads);
            self.with_enosys_fallback(result, || self.read_vectored_via_proc_mem(reads))
        })
    }

    fn read_partial(&self, addr: RemoteAddress, buf: &mut [u8]) -> Result<usize> {
        self.with_read_retry(|| self.read_partial_once(addr, buf))
    }

    fn write(&self, addr: RemoteAddress, data: &[u8]) -> Result<()> {
        let addr = addr.as_usize();
        if self.uses_proc_mem() {
            return self.write_via_proc_mem(addr, data);
        }

        let result = self.write_via_process_vm_writev(addr, data);
        self.with_enosys_fallback(result, || self.write_via_proc_mem(addr, data))
    }

    fn attach_options(&self) -> Option<ProcessAttachOptions> {
        Some(ProcessAttachOptions::default().with_memory_reader(self.chosen_reader))
    }

    fn pid(&self) -> nix::unistd::Pid {
        nix::unistd::Pid::from_raw(self.pid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_with_reader(pid: i32, reader: LinuxMemoryReader) -> LinuxProcess {
        let options = ProcessAttachOptions::default().with_memory_reader(reader);
        LinuxProcess::with_options(pid, options).unwrap()
    }

    #[test]
    fn test_linux_process_nonexistent() {
        let result = LinuxProcess::new(999_999_999);
        assert!(matches!(result, Err(Error::ProcessNotFound { .. })));
    }

    #[test]
    fn test_linux_process_self() {
        let pid = i32::try_from(std::process::id()).expect("pid must fit in i32");
        let process = LinuxProcess::new(pid).unwrap();
        assert_eq!(process.pid(), nix::unistd::Pid::from_raw(pid));
    }

    #[test]
    fn test_linux_process_read_self() {
        let pid = i32::try_from(std::process::id()).expect("pid must fit in i32");
        let process = LinuxProcess::new(pid).unwrap();

        // Read some known data from our own memory
        let test_data: u64 = 0x1234_5678_9ABC_DEF0;
        let addr = RemoteAddress::new((&raw const test_data) as usize);

        let value: u64 = process.read_value(addr).unwrap();
        assert_eq!(value, test_data);
    }

    #[test]
    fn typed_reads_preserve_unaligned_large_values_and_empty_ranges() {
        let pid = i32::try_from(std::process::id()).unwrap();
        let data: [u64; 17] = std::array::from_fn(|i| i as u64 * 0x0102_0304_0506_0708);
        let bytes = bytemuck::bytes_of(&data);
        let addr = RemoteAddress::new(bytes.as_ptr() as usize + 1);
        let expected: [u64; 16] = std::array::from_fn(|i| {
            u64::from_ne_bytes(bytes[1 + i * 8..1 + (i + 1) * 8].try_into().unwrap())
        });

        for reader in LinuxMemoryReader::ALL {
            let process = open_with_reader(pid, reader);
            assert_eq!(process.read_value::<[u64; 16]>(addr).unwrap(), expected);
            assert_eq!(process.read_value::<[u8; 0]>(addr).unwrap(), []);
        }
    }

    #[test]
    fn typed_read_preserves_memory_error_details() {
        let pid = i32::try_from(std::process::id()).unwrap();
        for reader in LinuxMemoryReader::ALL {
            let process = open_with_reader(pid, reader);
            let error = process
                .read_value::<[u64; 16]>(RemoteAddress::new(0))
                .unwrap_err();
            assert_eq!(error.to_string(), "failed to read 128 bytes at address 0x0");
            let Error::MemoryRead {
                address,
                size,
                source,
            } = error
            else {
                panic!("typed reads must preserve the underlying memory error");
            };
            assert_eq!((address, size), (0, 128));
            assert!(source.raw_os_error().is_some());
        }
    }

    #[test]
    fn test_linux_process_read_vectored_self() {
        let pid = i32::try_from(std::process::id()).expect("pid must fit in i32");
        let process = LinuxProcess::new(pid).unwrap();

        let first: u64 = 0x0123_4567_89AB_CDEF;
        let second: u32 = 0xDEAD_BEEF;
        let mut first_buf = [0u8; std::mem::size_of::<u64>()];
        let mut empty_buf = [];
        let mut second_buf = [0u8; std::mem::size_of::<u32>()];

        let mut reads = [
            RemoteRead::new(
                RemoteAddress::new((&raw const first) as usize),
                &mut first_buf,
            ),
            RemoteRead::new(RemoteAddress::new(0x1234), &mut empty_buf),
            RemoteRead::new(
                RemoteAddress::new((&raw const second) as usize),
                &mut second_buf,
            ),
        ];

        process.read_vectored(&mut reads).unwrap();

        assert_eq!(u64::from_ne_bytes(first_buf), first);
        assert_eq!(u32::from_ne_bytes(second_buf), second);
    }

    #[test]
    fn test_linux_process_read_vectored_invalid_later_range_errors() {
        let pid = i32::try_from(std::process::id()).expect("pid must fit in i32");
        let process = LinuxProcess::new(pid).unwrap();

        let value: u8 = 0x5A;
        let mut valid_buf = [0u8; 1];
        let mut invalid_buf = [0u8; 1];
        let mut reads = [
            RemoteRead::new(
                RemoteAddress::new((&raw const value) as usize),
                &mut valid_buf,
            ),
            RemoteRead::new(RemoteAddress::new(usize::MAX), &mut invalid_buf),
        ];

        let result = process.read_vectored(&mut reads);

        assert!(matches!(result, Err(Error::MemoryRead { .. })));
    }

    #[test]
    fn proc_mem_handle_reopens_for_writes() {
        let pid = i32::try_from(std::process::id()).expect("pid must fit in i32");
        let process = LinuxProcess::new(pid).unwrap();
        let mut value = Box::new(0x1234_5678_9abc_def0_u64.to_ne_bytes());
        let addr = value.as_mut_ptr() as usize;
        let mut readback = [0u8; 8];

        process.read_via_proc_mem(addr, &mut readback).unwrap();
        assert_eq!(readback, *value);

        let replacement = 0xfedc_ba98_7654_3210_u64.to_ne_bytes();
        process.write_via_proc_mem(addr, &replacement).unwrap();

        process.read_via_proc_mem(addr, &mut readback).unwrap();
        assert_eq!(readback, replacement);
    }

    #[test]
    fn a_kernel_without_vm_readv_forces_proc_mem() {
        use LinuxMemoryReader::{ProcMem, ProcessVmReadv};

        assert_eq!(ProcessVmReadv.on_kernel(true), ProcessVmReadv);
        assert_eq!(ProcessVmReadv.on_kernel(false), ProcMem);
        assert_eq!(ProcMem.on_kernel(true), ProcMem);
        assert_eq!(ProcMem.on_kernel(false), ProcMem);
    }

    /// Only `ENOSYS` on a memory transfer means the syscall is absent.
    ///
    /// This is what `with_enosys_fallback` branches on. Testing the predicate
    /// keeps the check honest without latching the process-wide flag, which
    /// nothing can reset and which would leak into every later test.
    #[test]
    fn only_enosys_transfers_mean_the_syscall_is_missing() {
        let with_errno = |errno| std::io::Error::from_raw_os_error(errno);

        assert!(is_vm_readv_missing(&Error::MemoryRead {
            address: 0x1234,
            size: 8,
            source: with_errno(libc::ENOSYS),
        }));
        assert!(is_vm_readv_missing(&Error::MemoryWrite {
            address: 0x5678,
            size: 4,
            source: with_errno(libc::ENOSYS),
        }));
        assert!(!is_vm_readv_missing(&Error::MemoryWrite {
            address: 0x5678,
            size: 4,
            source: with_errno(libc::EFAULT),
        }));
        assert!(!is_vm_readv_missing(&Error::ProcessNotFound { pid: 1 }));
    }

    /// Both readers fill the whole buffer when the range is mapped.
    ///
    /// The short-read-at-a-hole case is deliberately not tested here: a hole in
    /// our own address space can be claimed by a sibling test's allocation
    /// mid-read, and `PROT_NONE` is not a stand-in because procfs reads through
    /// it. Any such test would be a race. The stack-capture path covers it.
    #[test]
    fn read_partial_fills_a_mapped_range() {
        let pid = i32::try_from(std::process::id()).expect("pid must fit in i32");
        let source = vec![0xABu8; 4096];

        for reader in LinuxMemoryReader::ALL {
            let process = open_with_reader(pid, reader);
            let mut buf = vec![0u8; source.len()];
            let bytes = process
                .read_partial(RemoteAddress::new(source.as_ptr() as usize), &mut buf)
                .unwrap_or_else(|error| panic!("{} returned an error: {error}", reader.name()));

            assert_eq!(bytes, source.len(), "{} short-read", reader.name());
            assert_eq!(buf, source, "{} returned the wrong bytes", reader.name());
        }
    }

    #[test]
    fn forced_proc_mem_reads_and_writes_self() {
        let pid = i32::try_from(std::process::id()).expect("pid must fit in i32");
        let process = open_with_reader(pid, LinuxMemoryReader::ProcMem);
        let mut value = 0x1234_5678_9abc_def0_u64;
        let addr = RemoteAddress::new((&raw mut value) as usize);

        assert_eq!(process.read_u64(addr).unwrap(), value);
        process
            .write(addr, &0xfedc_ba98_7654_3210_u64.to_ne_bytes())
            .unwrap();
        assert_eq!(value, 0xfedc_ba98_7654_3210_u64);
    }

    /// The handle names a process that is not ours, so only the inherited file
    /// can lead to our own values.
    #[test]
    fn inherited_memory_replaces_access_by_pid() {
        let own_pid = i32::try_from(std::process::id()).expect("pid must fit in i32");
        let memory: &'static File = Box::leak(Box::new(open_memory(own_pid).unwrap()));
        let init_pid = 1;
        let process = LinuxProcess {
            pid: init_pid,
            memory: Arc::new(MemoryAccessState {
                inherited: Some(memory),
                ..MemoryAccessState::new(init_pid)
            }),
            chosen_reader: LinuxMemoryReader::ProcessVmReadv,
        };
        let mut value = 0x1234_5678_9abc_def0_u64;
        let addr = RemoteAddress::new((&raw mut value) as usize);
        let mut partial = [0u8; 8];
        let mut vectored = [0u8; 8];

        assert_eq!(process.effective_reader(), LinuxMemoryReader::ProcMem);
        assert_eq!(process.read_u64(addr).unwrap(), value);
        assert_eq!(process.read_partial(addr, &mut partial).unwrap(), 8);
        process
            .read_vectored(&mut [RemoteRead::new(addr, &mut vectored)])
            .unwrap();
        assert_eq!([partial, vectored], [value.to_ne_bytes(); 2]);

        process
            .write(addr, &0xfedc_ba98_7654_3210_u64.to_ne_bytes())
            .unwrap();
        assert_eq!(value, 0xfedc_ba98_7654_3210_u64);
    }

    #[test]
    fn forced_proc_mem_reads_vectored_ranges() {
        let pid = i32::try_from(std::process::id()).expect("pid must fit in i32");
        let process = open_with_reader(pid, LinuxMemoryReader::ProcMem);
        let values = [0x1234_5678_u32, 0x9abc_def0_u32];
        let mut first = [0u8; std::mem::size_of::<u32>()];
        let mut second = [0u8; std::mem::size_of::<u32>()];
        let mut reads = [
            RemoteRead::new(
                RemoteAddress::new((&raw const values[0]) as usize),
                &mut first,
            ),
            RemoteRead::new(
                RemoteAddress::new((&raw const values[1]) as usize),
                &mut second,
            ),
        ];

        process.read_vectored(&mut reads).unwrap();

        assert_eq!(
            [u32::from_ne_bytes(first), u32::from_ne_bytes(second)],
            values
        );
    }

    #[test]
    fn clones_share_and_invalidate_proc_mem_handles() {
        let pid = i32::try_from(std::process::id()).expect("pid must fit in i32");
        let process = open_with_reader(pid, LinuxMemoryReader::ProcMem);
        let clone = process.clone();
        let value = 42_u64;

        assert!(Arc::ptr_eq(&process.memory, &clone.memory));
        assert_eq!(
            process
                .read_u64(RemoteAddress::new((&raw const value) as usize))
                .unwrap(),
            value
        );
        assert!(process.memory.reader.read().unwrap().is_some());

        clone.invalidate_memory_handles();
        assert!(process.memory.reader.read().unwrap().is_none());
    }

    #[test]
    fn test_format_nul_separated_cmdline_joins_args() {
        assert_eq!(
            format_nul_separated_cmdline(b"python\0-c\0print(1)\0"),
            Some("python -c print(1)".to_string())
        );
        assert_eq!(format_nul_separated_cmdline(b""), None);
        assert_eq!(format_nul_separated_cmdline(b"\0\0"), None);
    }

    #[test]
    fn parses_selected_environment_variable() {
        let bytes = b"FIRST=one\0EMPTY=\0WITH_EQUALS=a=b\0";
        assert_eq!(
            crate::process::environment_variables_from_nul_separated(
                bytes,
                &["FIRST", "EMPTY", "WITH_EQUALS", "MISSING"],
            )
            .into_iter()
            .map(Result::unwrap)
            .collect::<Vec<_>>(),
            [
                Some("one".to_string()),
                Some(String::new()),
                Some("a=b".to_string()),
                None,
            ]
        );
    }

    #[test]
    fn invalid_environment_value_does_not_hide_other_values() {
        let values = crate::process::environment_variables_from_nul_separated(
            b"BAD=\xff\0GOOD=value\0",
            &["BAD", "GOOD"],
        );
        assert!(matches!(values[0], Err(Error::InvalidData(_))));
        assert_eq!(values[1].as_ref().unwrap().as_deref(), Some("value"));
    }
}

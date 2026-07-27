//! Common utilities for collectors.

use std::fmt::Write as FmtWrite;
use std::fs::{File, OpenOptions};
use std::hash::{BuildHasher, Hash, Hasher};
use std::io::{self, BufWriter, Read, Write as IoWrite};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use chronon_unwind::native::{NativeFrame, NativeSymbol};
use chronon_unwind::types::FrameInfo;
use hashbrown::hash_table::Entry;
use hashbrown::HashTable;
use rustc_hash::{FxBuildHasher, FxHashMap};

/// `Rc<str>` newtype with content-based `Hash`/`Eq` and a `Rc::ptr_eq`
/// short-circuit on the equality fast-path. Equivalent allocations from
/// different symbolizer invocations compare equal; consecutive samples that
/// reuse the same `Rc` allocation skip the byte walk entirely.
///
/// `#[repr(transparent)]` lets us reborrow an existing `&Rc<str>` as
/// `&InternedString` for free, so cache lookups don't have to clone.
#[derive(Clone)]
#[repr(transparent)]
pub struct InternedString(Rc<str>);

impl InternedString {
    /// Borrow as the underlying `Rc<str>`. Lets external caches keyed by
    /// `Rc::as_ptr` (such as [`StringHashCache`]) share this string's memo.
    #[inline]
    #[must_use]
    pub fn as_rc(&self) -> &Rc<str> {
        &self.0
    }

    /// Reborrow an existing `&Rc<str>` as `&InternedString` without
    /// allocating. Sound because of `#[repr(transparent)]`.
    #[inline]
    #[must_use]
    pub fn from_rc(rc: &Rc<str>) -> &Self {
        // SAFETY: `#[repr(transparent)]` guarantees that `InternedString`
        // and `Rc<str>` have the same layout.
        unsafe { &*(rc as *const Rc<str>).cast::<Self>() }
    }
}

impl PartialEq for InternedString {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0) || *self.0 == *other.0
    }
}
impl Eq for InternedString {}

impl Hash for InternedString {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        (*self.0).hash(state);
    }
}

/// Dedup key for frame interners.
///
/// Hashes by string contents (not `Rc` pointer identity) so logically-equal
/// frames produced by separate symbolizer invocations collapse to one entry.
/// Native frames deliberately omit the per-PC byte offset: two samples landing
/// on different return addresses inside the same function are one flame node,
/// not siblings.
#[derive(Eq, PartialEq, Hash, Clone)]
pub enum FrameKey {
    Python {
        func: InternedString,
        file: InternedString,
        line: i32,
        col: i32,
    },
    NativeSymbol {
        name: InternedString,
        module: InternedString,
        file: Option<InternedString>,
        line: i32,
        col: i32,
    },
    NativeAddress {
        pc: u64,
    },
}

/// Borrowed counterpart to [`FrameKey`] for cache lookups that don't want to
/// pay an `Rc::clone` per probe.
#[derive(Clone, Copy)]
pub enum FrameKeyRef<'a> {
    Python {
        func: &'a InternedString,
        file: &'a InternedString,
        line: i32,
        col: i32,
    },
    NativeSymbol {
        name: &'a InternedString,
        module: &'a InternedString,
        file: Option<&'a InternedString>,
        line: i32,
        col: i32,
    },
    NativeAddress {
        pc: u64,
    },
}

const TAG_PYTHON: u8 = 0;
const TAG_NATIVE_SYMBOL: u8 = 1;
const TAG_NATIVE_ADDRESS: u8 = 2;

impl FrameKeyRef<'_> {
    /// True when `self` and `key` would compare equal as owned [`FrameKey`]s.
    #[inline]
    #[must_use]
    pub fn matches(&self, key: &FrameKey) -> bool {
        match (*self, key) {
            (
                Self::Python {
                    func,
                    file,
                    line,
                    col,
                },
                FrameKey::Python {
                    func: kf,
                    file: kfi,
                    line: kl,
                    col: kc,
                },
            ) => line == *kl && col == *kc && func == kf && file == kfi,

            (
                Self::NativeSymbol {
                    name,
                    module,
                    file,
                    line,
                    col,
                },
                FrameKey::NativeSymbol {
                    name: kn,
                    module: km,
                    file: kfi,
                    line: kl,
                    col: kc,
                },
            ) => line == *kl && col == *kc && name == kn && module == km && file == kfi.as_ref(),

            (Self::NativeAddress { pc }, FrameKey::NativeAddress { pc: kp }) => pc == *kp,

            _ => false,
        }
    }

    /// Build the owned [`FrameKey`] from this borrowed view, sharing each
    /// `Rc<str>` rather than reallocating. Called only on cache miss.
    #[inline]
    #[must_use]
    pub fn to_owned_key(&self) -> FrameKey {
        match *self {
            Self::Python {
                func,
                file,
                line,
                col,
            } => FrameKey::Python {
                func: func.clone(),
                file: file.clone(),
                line,
                col,
            },
            Self::NativeSymbol {
                name,
                module,
                file,
                line,
                col,
            } => FrameKey::NativeSymbol {
                name: name.clone(),
                module: module.clone(),
                file: file.cloned(),
                line,
                col,
            },
            Self::NativeAddress { pc } => FrameKey::NativeAddress { pc },
        }
    }
}

impl<'a> FrameKeyRef<'a> {
    #[inline]
    #[must_use]
    pub fn from_python(frame: &'a FrameInfo) -> Self {
        Self::Python {
            func: InternedString::from_rc(&frame.func_name),
            file: InternedString::from_rc(&frame.file_name),
            line: frame.location.lineno,
            col: frame.location.column,
        }
    }

    #[inline]
    #[must_use]
    pub fn from_native_symbol(sym: &'a NativeSymbol) -> Self {
        Self::NativeSymbol {
            name: InternedString::from_rc(&sym.name),
            module: InternedString::from_rc(&sym.module),
            file: sym.file.as_ref().map(InternedString::from_rc),
            line: sym
                .line
                .and_then(|line| i32::try_from(line).ok())
                .unwrap_or(-1),
            col: sym
                .column
                .and_then(|column| i32::try_from(column).ok())
                .unwrap_or(-1),
        }
    }

    /// Returns either [`Self::NativeSymbol`] (when the symbol is resolved) or
    /// [`Self::NativeAddress`] (raw PC fallback).
    #[inline]
    #[must_use]
    pub fn from_native_frame(frame: &'a NativeFrame) -> Self {
        match frame.symbol.as_ref() {
            Some(sym) => Self::from_native_symbol(sym),
            None => Self::NativeAddress { pc: frame.pc },
        }
    }
}

/// Display name for an unresolved native frame ("<0x{pc:x}>"). Centralized so
/// every collector emits the same shape — Perfetto/speedscope users learn one
/// pattern.
#[inline]
#[must_use]
pub fn unknown_pc_name(pc: u64) -> String {
    format!("<0x{pc:x}>")
}

/// Write the unresolved-PC display name into an existing `fmt::Write` buffer.
/// Lets hot paths reuse a scratch `String` instead of heap-allocating per call.
#[inline]
pub fn write_unknown_pc_name(w: &mut impl FmtWrite, pc: u64) -> std::fmt::Result {
    write!(w, "<0x{pc:x}>")
}

/// One slot in a [`FrameKeyTable`]: the owned key, its frame index, and the
/// hash that was used when it was inserted. The cached hash lets the rehash
/// closure passed to `HashTable::entry` return exactly the hash we stored
/// originally — without it, table growth would re-bucket entries against a
/// different hash function and subsequent lookups would miss.
pub struct FrameSlot {
    pub key: FrameKey,
    pub idx: u32,
    pub hash: u64,
}

/// Frame interner cache: stores [`FrameSlot`]s and looks up by the borrowed
/// [`FrameKeyRef`] so the hit path does no `Rc::clone`s.
pub type FrameKeyTable = HashTable<FrameSlot>;

/// Pointer-keyed memo table for `Rc<str>` values.
///
/// The stored strong `Rc<str>` pins each allocation so an address cannot be
/// reused for different contents while its memo entry is still live.
pub(crate) struct RcStrPtrCache<T> {
    map: FxHashMap<*const (), (Rc<str>, T)>,
}

impl<T> Default for RcStrPtrCache<T> {
    fn default() -> Self {
        Self {
            map: FxHashMap::default(),
        }
    }
}

impl<T> RcStrPtrCache<T> {
    #[inline]
    pub(crate) fn get(&self, s: &Rc<str>) -> Option<&T> {
        self.map
            .get(&Rc::as_ptr(s).cast::<()>())
            .map(|(_, value)| value)
    }

    #[inline]
    pub(crate) fn get_or_insert_with(
        &mut self,
        s: &Rc<str>,
        compute: impl FnOnce(&str) -> T,
    ) -> &T {
        let ptr = Rc::as_ptr(s).cast::<()>();
        &self
            .map
            .entry(ptr)
            .or_insert_with(|| (Rc::clone(s), compute(s.as_ref())))
            .1
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }

    #[inline]
    pub(crate) fn clear(&mut self) {
        self.map.clear();
    }
}

/// Side cache of pre-computed FxHash output, keyed by `Rc<str>` pointer.
///
/// Different `Rc<str>` allocations holding identical contents resolve to the
/// same dedup index via [`FrameKeyRef::matches`], but their per-Rc hash work
/// repeats unless we cache it. This map keeps one hash per unique `Rc<str>`
/// instance — the full FrameKey hash is then a few u8/u64 mixes plus a
/// pointer-keyed lookup per string.
///
/// The cache stores a strong `Rc<str>` alongside each cached hash to pin the
/// allocation. Without this, a freed `Rc<str>` could be reused at the same
/// data address with different contents (ABA) and we'd hand back the previous
/// occupant's hash.
#[derive(Default)]
pub struct StringHashCache {
    map: RcStrPtrCache<u64>,
}

const STRING_HASH_CACHE_CAPACITY: usize = 4096;

impl StringHashCache {
    /// Hash `s` once per unique `Rc<str>` pointer.
    #[inline]
    pub fn hash_str(&mut self, s: &Rc<str>) -> u64 {
        if let Some(hash) = self.map.get(s) {
            return *hash;
        }
        if self.map.len() >= STRING_HASH_CACHE_CAPACITY {
            self.map.clear();
        }
        *self
            .map
            .get_or_insert_with(s, |s| FxBuildHasher.hash_one::<&str>(s))
    }

    #[cfg(feature = "pyroscope")]
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }

    #[cfg(feature = "pyroscope")]
    #[inline]
    pub(crate) fn clear(&mut self) {
        self.map.clear();
    }
}

/// FxHash of a [`FrameKeyRef`], reusing per-string hashes from `string_cache`
/// so each unique string is byte-hashed at most once across the whole profile.
#[inline]
#[must_use]
pub fn frame_key_hash(string_cache: &mut StringHashCache, key: &FrameKeyRef<'_>) -> u64 {
    #[inline]
    fn write_str(h: &mut impl Hasher, c: &mut StringHashCache, s: &InternedString) {
        h.write_u64(c.hash_str(s.as_rc()));
    }
    let mut hasher = FxBuildHasher.build_hasher();
    match *key {
        FrameKeyRef::Python {
            func,
            file,
            line,
            col,
        } => {
            hasher.write_u8(TAG_PYTHON);
            write_str(&mut hasher, string_cache, func);
            write_str(&mut hasher, string_cache, file);
            hasher.write_i32(line);
            hasher.write_i32(col);
        }
        FrameKeyRef::NativeSymbol {
            name,
            module,
            file,
            line,
            col,
        } => {
            hasher.write_u8(TAG_NATIVE_SYMBOL);
            write_str(&mut hasher, string_cache, name);
            write_str(&mut hasher, string_cache, module);
            hasher.write_u8(u8::from(file.is_some()));
            if let Some(f) = file {
                write_str(&mut hasher, string_cache, f);
            }
            hasher.write_i32(line);
            hasher.write_i32(col);
        }
        FrameKeyRef::NativeAddress { pc } => {
            hasher.write_u8(TAG_NATIVE_ADDRESS);
            hasher.write_u64(pc);
        }
    }
    hasher.finish()
}

/// Cache hits perform no `Rc::clone`s; the miss path clones each held
/// `Rc<str>` exactly once and runs `build` to materialize the new frame.
#[inline]
pub fn intern_frame<F>(
    table: &mut FrameKeyTable,
    string_cache: &mut StringHashCache,
    key_ref: &FrameKeyRef<'_>,
    build: F,
) -> u32
where
    F: FnOnce() -> u32,
{
    let hash = frame_key_hash(string_cache, key_ref);
    match table.entry(hash, |slot| key_ref.matches(&slot.key), |slot| slot.hash) {
        Entry::Occupied(entry) => entry.get().idx,
        Entry::Vacant(entry) => {
            let idx = build();
            entry.insert(FrameSlot {
                key: key_ref.to_owned_key(),
                idx,
                hash,
            });
            idx
        }
    }
}

/// Comma placement for a JSON array or object being streamed element by
/// element. Call [`Separator::next`] before writing each element: it writes a
/// comma for every call but the first.
#[derive(Default)]
pub struct Separator(bool);

impl Separator {
    #[inline]
    pub fn next(&mut self, w: &mut impl IoWrite) -> io::Result<()> {
        if std::mem::replace(&mut self.0, true) {
            w.write_all(b",")?;
        }
        Ok(())
    }
}

#[inline]
pub fn write_escaped_json(writer: &mut impl IoWrite, s: &str) -> io::Result<()> {
    let bytes = s.as_bytes();
    let mut start = 0usize;

    for (i, &b) in bytes.iter().enumerate() {
        let escape: &[u8] = match b {
            b'"' => br#"\""#,
            b'\\' => br"\\",
            b'\n' => br"\n",
            b'\r' => br"\r",
            b'\t' => br"\t",
            b if b < 0x20 => {
                if start < i {
                    writer.write_all(&bytes[start..i])?;
                }
                writer.write_fmt(format_args!("\\u{:04x}", b))?;
                start = i + 1;
                continue;
            }
            _ => continue,
        };

        if start < i {
            writer.write_all(&bytes[start..i])?;
        }
        writer.write_all(escape)?;
        start = i + 1;
    }

    if start < bytes.len() {
        writer.write_all(&bytes[start..])?;
    }

    Ok(())
}

/// Write a `KEY=VALUE` label list as a JSON object: `{"k":"v",...}`.
fn write_labels_json(writer: &mut impl IoWrite, labels: &[(String, String)]) -> io::Result<()> {
    writer.write_all(b"{")?;
    let mut separator = Separator::default();
    for (key, value) in labels {
        separator.next(writer)?;
        writer.write_all(b"\"")?;
        write_escaped_json(writer, key)?;
        writer.write_all(b"\":\"")?;
        write_escaped_json(writer, value)?;
        writer.write_all(b"\"")?;
    }
    writer.write_all(b"}")
}

fn write_optional_string_field(
    writer: &mut impl IoWrite,
    name: &str,
    value: Option<&str>,
) -> io::Result<()> {
    if let Some(value) = value {
        write!(writer, r#","{name}":""#)?;
        write_escaped_json(writer, value)?;
        writer.write_all(b"\"")?;
    }
    Ok(())
}

/// Render [`CaptureMetadata`](crate::collectors::capture::CaptureMetadata)
/// as a JSON object value (host, user, command line, labels, per-process info).
///
/// The caller writes the surrounding key; this writes just the `{...}` value so
/// it can slot into any of the JSON output formats.
pub fn write_capture_metadata_json(
    writer: &mut impl IoWrite,
    metadata: &crate::collectors::capture::CaptureMetadata,
) -> io::Result<()> {
    writer.write_all(b"{")?;
    if let Some(version) = &metadata.profiler_version {
        write!(writer, r#""profilerVersion":""#)?;
        write_escaped_json(writer, version)?;
        writer.write_all(br#"","#)?;
    }

    writer.write_all(br#""processes":["#)?;
    let mut separator = Separator::default();
    for process in &metadata.processes {
        separator.next(writer)?;
        write!(writer, r#"{{"pid":{}"#, process.pid)?;
        write_optional_string_field(writer, "host", process.host.as_deref())?;
        write_optional_string_field(writer, "user", process.user.as_deref())?;
        write_optional_string_field(writer, "commandLine", process.command_line.as_deref())?;
        write_optional_string_field(writer, "name", process.name.as_deref())?;
        if !process.labels.is_empty() {
            writer.write_all(br#","labels":"#)?;
            write_labels_json(writer, &process.labels)?;
        }
        writer.write_all(b"}")?;
    }
    writer.write_all(b"]}")
}

#[inline]
#[must_use]
pub fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut base = path.as_os_str().to_os_string();
    base.push(".");
    base.push(suffix);
    PathBuf::from(base)
}

static NEXT_TEMPORARY_ID: AtomicU64 = AtomicU64::new(0);

pub(super) fn create_unique_sidecar<T>(
    destination: &Path,
    suffix: &str,
    mut create: impl FnMut(&Path) -> io::Result<T>,
) -> io::Result<(PathBuf, T)> {
    loop {
        let id = NEXT_TEMPORARY_ID.fetch_add(1, Ordering::Relaxed);
        let unique_suffix = format!("{suffix}.{}.{id}", std::process::id());
        let path = sidecar_path(destination, &unique_suffix);
        match create(&path) {
            Ok(value) => return Ok((path, value)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
}

/// Reserve a fresh, uniquely-named file in `parent`. The name is `.{suffix}.{pid}.{id}`.
fn reserve_unique_file(parent: &Path, suffix: &str) -> io::Result<(PathBuf, File)> {
    loop {
        let id = NEXT_TEMPORARY_ID.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(".{suffix}.{}.{id}", std::process::id()));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
}

pub(crate) fn write_atomic(
    destination: &Path,
    temporary_suffix: &str,
    capacity: usize,
    write: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>,
) -> io::Result<()> {
    let (cleanup, file) = TemporaryFileGuard::create_file(destination, temporary_suffix)?;
    let mut writer = BufWriter::with_capacity(capacity, file);
    write(&mut writer)?;
    writer.flush()?;
    drop(writer);

    cleanup.persist()
}

/// A file staged at a temporary path that will eventually replace `destination`.
///
/// Deletes the temporary file on drop unless it has been persisted. Streaming
/// collectors write into [`Self::path`] for the whole run and call
/// [`Self::persist`] to promote it onto `destination` once the output is
/// complete. Any early return — an I/O error, a panic, dropping the collector
/// without finishing — unlinks the temporary instead of leaving a partial file
/// at the destination name.
pub(super) struct TemporaryFileGuard {
    path: PathBuf,
    destination: PathBuf,
    armed: bool,
}

impl TemporaryFileGuard {
    pub(super) fn new(path: PathBuf, destination: PathBuf) -> Self {
        Self {
            path,
            destination,
            armed: true,
        }
    }

    /// Reserve a temporary file beside `destination` and wrap it in a guard.
    pub(super) fn create_file(destination: &Path, suffix: &str) -> io::Result<(Self, File)> {
        let destination = std::path::absolute(destination)?;
        let parent: &Path = destination.parent().unwrap_or_else(|| Path::new("."));
        let (path, file) = reserve_unique_file(parent, suffix)?;
        Ok((Self::new(path, destination), file))
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Rename the temporary file onto its destination, consuming the guard.
    ///
    /// The guard is disarmed only after a successful rename, so a rename failure
    /// drops the still-armed guard: [`Drop`] removes the temporary and any
    /// pre-existing file at the destination survives untouched. Taking `self` by
    /// value makes a double-persist or post-persist use a compile error.
    pub(super) fn persist(mut self) -> io::Result<()> {
        if let Ok(existing) = std::fs::metadata(&self.destination) {
            std::fs::set_permissions(&self.path, existing.permissions())?;
        }
        std::fs::rename(&self.path, &self.destination)?;
        self.armed = false;
        Ok(())
    }
}

impl Drop for TemporaryFileGuard {
    fn drop(&mut self) {
        if self.armed {
            remove_file_quiet(&self.path);
        }
    }
}

/// Process-scoped thread identity used as a collector map key.
///
/// The packed representation is `[process_id:u32 | thread_id:u64]`. Converting
/// the process id through `u32` prevents negative ids from sign-extending into
/// the unused high bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ThreadKey(u128);

impl ThreadKey {
    pub(crate) fn from_profile_ids(
        thread_id: chronon_unwind::NativeThreadId,
        process_id: crate::collectors::binary_format::ProfileProcessId,
    ) -> Self {
        Self::from_wire(process_id.as_u32(), thread_id.as_u64())
    }

    /// Combine a process id and its native thread id.
    #[inline]
    #[must_use]
    pub fn new(process_id: i32, thread_id: u64) -> Self {
        Self::from_wire(process_id as u32, thread_id)
    }

    #[inline]
    #[must_use]
    pub(crate) fn from_wire(process_id: u32, thread_id: u64) -> Self {
        Self((u128::from(process_id) << 64) | u128::from(thread_id))
    }

    #[inline]
    #[must_use]
    pub(crate) fn process_id(self) -> u32 {
        (self.0 >> 64) as u32
    }

    /// Return the native thread id stored in this key.
    #[inline]
    #[must_use]
    pub fn tid(self) -> u64 {
        self.0 as u64
    }

    /// Return whether the thread id matches its process id.
    #[inline]
    #[must_use]
    pub fn is_main_thread(self) -> bool {
        self.tid() == u64::from(self.process_id())
    }
}

impl std::fmt::Display for ThreadKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

#[inline]
pub fn remove_file_quiet(path: &Path) {
    let _ = std::fs::remove_file(path);
}

#[inline]
pub fn stream_file(writer: &mut impl IoWrite, path: &Path) -> io::Result<()> {
    let mut file = std::io::BufReader::new(std::fs::File::open(path)?);
    std::io::copy(&mut file, writer)?;
    Ok(())
}

#[inline]
pub fn read_u64_opt(
    reader: &mut impl Read,
    truncated_msg: &'static str,
) -> io::Result<Option<u64>> {
    let mut bytes = [0u8; 8];
    let mut read = 0usize;
    while read < bytes.len() {
        let n = reader.read(&mut bytes[read..])?;
        if n == 0 {
            if read == 0 {
                return Ok(None);
            }
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, truncated_msg));
        }
        read += n;
    }
    Ok(Some(u64::from_le_bytes(bytes)))
}

#[inline]
pub fn read_u64(reader: &mut impl Read) -> io::Result<u64> {
    let mut bytes = [0u8; 8];
    reader.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

#[inline]
pub fn read_u32(reader: &mut impl Read) -> io::Result<u32> {
    let mut bytes = [0u8; 4];
    reader.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

#[inline]
pub fn read_i32(reader: &mut impl Read) -> io::Result<i32> {
    let mut bytes = [0u8; 4];
    reader.read_exact(&mut bytes)?;
    Ok(i32::from_le_bytes(bytes))
}

#[inline]
pub fn read_and_validate_magic(
    reader: &mut impl Read,
    expected: &[u8],
    invalid_msg: &'static str,
) -> io::Result<()> {
    let mut buf = [0u8; 16];
    assert!(
        expected.len() <= buf.len(),
        "spool magic exceeds stack buffer"
    );
    let magic = &mut buf[..expected.len()];
    reader.read_exact(magic)?;
    if magic == expected {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::InvalidData, invalid_msg))
    }
}

/// Insert a process display name into the given map, trimming whitespace
/// and skipping empty names.
#[inline]
pub fn insert_process_name<S: std::hash::BuildHasher>(
    map: &mut std::collections::HashMap<i32, String, S>,
    process_id: i32,
    process_name: &str,
) {
    let trimmed = process_name.trim();
    if trimmed.is_empty() {
        return;
    }
    map.insert(process_id, trimmed.to_string());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temporary_files(parent: &Path, suffix: &str) -> Vec<PathBuf> {
        // Reserved temp names are `.{suffix}.{pid}.{id}`, independent of the
        // destination basename.
        let prefix = format!(".{suffix}.");
        parent
            .read_dir()
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(&prefix))
            })
            .collect()
    }

    #[test]
    fn write_atomic_removes_temporary_file_after_write_error() {
        let parent = tempfile::tempdir().unwrap();
        let destination = parent.path().join("profile.json");

        let error = write_atomic(&destination, "final.tmp", 16, |writer| {
            writer.write_all(b"partial")?;
            Err(io::Error::other("injected write failure"))
        })
        .unwrap_err();

        assert_eq!(error.to_string(), "injected write failure");
        assert!(temporary_files(parent.path(), "final.tmp").is_empty());
        assert!(!destination.exists());
    }

    #[test]
    fn write_atomic_removes_temporary_file_after_rename_error() {
        let parent = tempfile::tempdir().unwrap();
        let destination = parent.path().join("profile.json");
        std::fs::create_dir(&destination).unwrap();

        write_atomic(&destination, "final.tmp", 16, |writer| {
            writer.write_all(b"complete")
        })
        .unwrap_err();

        assert!(temporary_files(parent.path(), "final.tmp").is_empty());
        assert!(destination.is_dir());
    }

    #[test]
    fn write_atomic_keeps_destination_and_removes_temporary_file_on_success() {
        let parent = tempfile::tempdir().unwrap();
        let destination = parent.path().join("profile.json");

        write_atomic(&destination, "final.tmp", 16, |writer| {
            writer.write_all(b"complete")
        })
        .unwrap();

        assert_eq!(std::fs::read(&destination).unwrap(), b"complete");
        assert!(temporary_files(parent.path(), "final.tmp").is_empty());
    }

    #[test]
    fn temporary_file_guard_persist_renames_and_disarms() {
        let parent = tempfile::tempdir().unwrap();
        let temporary = parent.path().join("scratch.tmp");
        let destination = parent.path().join("final");
        std::fs::write(&temporary, b"payload").unwrap();

        let guard = TemporaryFileGuard::new(temporary.clone(), destination.clone());
        guard.persist().unwrap();

        assert!(!temporary.exists());
        assert_eq!(std::fs::read(&destination).unwrap(), b"payload");
    }

    #[test]
    fn temporary_file_guard_removes_temporary_on_drop() {
        let parent = tempfile::tempdir().unwrap();
        let temporary = parent.path().join("scratch.tmp");
        let destination = parent.path().join("final");
        std::fs::write(&temporary, b"payload").unwrap();

        drop(TemporaryFileGuard::new(temporary.clone(), destination));

        assert!(!temporary.exists());
    }

    #[test]
    fn temporary_file_guard_failed_persist_keeps_temporary_armed() {
        let parent = tempfile::tempdir().unwrap();
        let temporary = parent.path().join("scratch.tmp");
        std::fs::write(&temporary, b"payload").unwrap();
        // A pre-existing directory at the destination makes the rename fail.
        let destination = parent.path().join("final");
        std::fs::create_dir(&destination).unwrap();

        let guard = TemporaryFileGuard::new(temporary.clone(), destination.clone());
        // `persist` consumes the guard; on the failed rename it drops still
        // armed, removing the temporary and leaving the destination untouched.
        assert!(guard.persist().is_err());

        assert!(!temporary.exists());
        assert!(destination.is_dir());
    }

    #[test]
    fn create_file_reserves_a_temporary_beside_the_destination() {
        let parent = tempfile::tempdir().unwrap();
        let destination = parent.path().join("profile.json");

        let (guard, _file) = TemporaryFileGuard::create_file(&destination, "final.tmp").unwrap();

        // Reserved in the destination's own directory, under a short name that
        // does not embed the destination basename.
        assert_eq!(guard.path().parent(), Some(parent.path()));
        let name = guard.path().file_name().unwrap().to_string_lossy();
        assert!(name.starts_with(".final.tmp."), "{name}");
        assert!(!name.contains("profile.json"), "{name}");
        assert!(guard.path().exists());
    }

    #[test]
    fn create_file_tolerates_a_destination_basename_near_name_max() {
        let parent = tempfile::tempdir().unwrap();
        // A valid destination basename right up against NAME_MAX (255 on Linux).
        // Appending the temp suffix onto this basename would overflow it; the
        // parent-anchored short name must not.
        let destination = parent.path().join("z".repeat(255));

        let (guard, _file) =
            TemporaryFileGuard::create_file(&destination, "chronon.tmp").expect("reserve temp");
        assert!(guard.path().exists());
        guard.persist().unwrap();
        assert!(destination.exists());
    }

    #[cfg(unix)]
    #[test]
    fn persist_carries_the_previous_destination_mode() {
        use std::os::unix::fs::PermissionsExt;

        let parent = tempfile::tempdir().unwrap();
        let destination = parent.path().join("profile.bin");
        // A pre-existing 0600 file at the destination.
        std::fs::write(&destination, b"old").unwrap();
        std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(0o600)).unwrap();

        let (guard, mut file) = TemporaryFileGuard::create_file(&destination, "final.tmp").unwrap();
        file.write_all(b"new").unwrap();
        drop(file);
        guard.persist().unwrap();

        assert_eq!(std::fs::read(&destination).unwrap(), b"new");
        let mode = std::fs::metadata(&destination)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "existing mode must be carried over");
    }

    #[test]
    fn concurrent_atomic_writes_own_separate_temporary_files() {
        let parent = tempfile::tempdir().unwrap();
        let destination = parent.path().join("profile.json");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));

        let handles: Vec<_> = [b"first".as_slice(), b"second".as_slice()]
            .into_iter()
            .map(|content| {
                let destination = destination.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    write_atomic(&destination, "final.tmp", 16, |writer| {
                        writer.write_all(content)?;
                        barrier.wait();
                        Ok(())
                    })
                })
            })
            .collect();
        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();

        assert!(results.iter().any(Result::is_ok));
        assert!(matches!(
            std::fs::read(&destination).unwrap().as_slice(),
            b"first" | b"second"
        ));
        assert!(temporary_files(parent.path(), "final.tmp").is_empty());
    }

    #[test]
    fn thread_key_preserves_ids() {
        // Normal positive values
        let key = ThreadKey::new(100, 200);
        assert_eq!(key.0 >> 64, 100);
        assert_eq!(key.tid(), 200);
    }

    #[test]
    fn thread_key_accepts_zero_ids() {
        let key = ThreadKey::new(0, 0);
        assert_eq!(key.0, 0);
    }

    #[test]
    fn thread_key_distinguishes_id_pairs() {
        // Different (pid, tid) pairs must produce different keys
        let k1 = ThreadKey::new(1, 2);
        let k2 = ThreadKey::new(2, 1);
        assert_ne!(k1, k2);

        // Same tid, different pid
        let k3 = ThreadKey::new(100, 1);
        let k4 = ThreadKey::new(200, 1);
        assert_ne!(k3, k4);
    }

    #[test]
    fn thread_key_preserves_negative_process_id_bits() {
        // Negative pid wraps via u32 cast (should not sign-extend)
        let key = ThreadKey::new(-1, 1);
        assert_eq!(key.process_id(), u32::MAX);
        assert_eq!(key.tid(), 1);
    }

    #[test]
    fn thread_key_preserves_wire_process_id() {
        let key = ThreadKey::from_wire(u32::MAX, 1);
        assert_eq!(key.process_id(), u32::MAX);
    }

    #[test]
    fn thread_key_preserves_full_64_bit_thread_id() {
        let thread_id = 0x1_0000_0001;
        let key = ThreadKey::new(123, thread_id);
        assert_eq!(key.0 >> 64, 123);
        assert_eq!(key.tid(), thread_id);
    }

    #[test]
    fn test_insert_process_name_normal() {
        let mut map = std::collections::HashMap::new();
        insert_process_name(&mut map, 1, "python3");
        assert_eq!(map.get(&1).unwrap(), "python3");
    }

    #[test]
    fn test_insert_process_name_trims_whitespace() {
        let mut map = std::collections::HashMap::new();
        insert_process_name(&mut map, 1, "  python3  \n");
        assert_eq!(map.get(&1).unwrap(), "python3");
    }

    #[test]
    fn test_insert_process_name_skips_empty() {
        let mut map = std::collections::HashMap::new();
        insert_process_name(&mut map, 1, "");
        assert!(map.is_empty());
    }

    #[test]
    fn test_insert_process_name_skips_whitespace_only() {
        let mut map = std::collections::HashMap::new();
        insert_process_name(&mut map, 1, "   \t\n  ");
        assert!(map.is_empty());
    }

    #[test]
    fn test_insert_process_name_overwrites() {
        let mut map = std::collections::HashMap::new();
        insert_process_name(&mut map, 1, "old");
        insert_process_name(&mut map, 1, "new");
        assert_eq!(map.get(&1).unwrap(), "new");
    }

    #[test]
    fn intern_frame_returns_cached_idx_on_repeat_lookup() {
        let func: Rc<str> = Rc::from("worker");
        let file: Rc<str> = Rc::from("app.py");
        let mut table = FrameKeyTable::new();
        let mut cache = StringHashCache::default();
        let mut next: u32 = 0;
        let key = FrameKeyRef::Python {
            func: InternedString::from_rc(&func),
            file: InternedString::from_rc(&file),
            line: 1,
            col: 0,
        };
        let a = intern_frame(&mut table, &mut cache, &key, || {
            let i = next;
            next += 1;
            i
        });
        let b = intern_frame(&mut table, &mut cache, &key, || {
            let i = next;
            next += 1;
            i
        });
        assert_eq!(a, 0);
        assert_eq!(b, 0);
        assert_eq!(next, 1, "build must run exactly once");
    }

    #[test]
    fn intern_frame_dedupes_distinct_rcs_with_equal_contents() {
        let func1: Rc<str> = Rc::from("worker");
        let file1: Rc<str> = Rc::from("app.py");
        let func2: Rc<str> = Rc::from("worker");
        let file2: Rc<str> = Rc::from("app.py");
        assert!(!Rc::ptr_eq(&func1, &func2));

        let mut table = FrameKeyTable::new();
        let mut cache = StringHashCache::default();
        let mut next: u32 = 0;
        let bump = |next: &mut u32| {
            let i = *next;
            *next += 1;
            i
        };

        let a = intern_frame(
            &mut table,
            &mut cache,
            &FrameKeyRef::Python {
                func: InternedString::from_rc(&func1),
                file: InternedString::from_rc(&file1),
                line: 7,
                col: 0,
            },
            || bump(&mut next),
        );
        let b = intern_frame(
            &mut table,
            &mut cache,
            &FrameKeyRef::Python {
                func: InternedString::from_rc(&func2),
                file: InternedString::from_rc(&file2),
                line: 7,
                col: 0,
            },
            || bump(&mut next),
        );
        assert_eq!(a, b, "content-equal Rcs must collapse to the same idx");
        assert_eq!(next, 1);
    }

    #[test]
    fn intern_frame_survives_table_growth() {
        // Provoke a resize: hashbrown::HashTable starts capacity 0, grows on insert.
        let mut table = FrameKeyTable::new();
        let mut cache = StringHashCache::default();
        let mut keys: Vec<(Rc<str>, Rc<str>)> = Vec::new();
        for i in 0..1024 {
            keys.push((Rc::from(format!("f{i}").as_str()), Rc::from("file.py")));
        }
        let mut next: u32 = 0;
        let bump = |next: &mut u32| {
            let i = *next;
            *next += 1;
            i
        };
        for (func, file) in &keys {
            intern_frame(
                &mut table,
                &mut cache,
                &FrameKeyRef::Python {
                    func: InternedString::from_rc(func),
                    file: InternedString::from_rc(file),
                    line: 0,
                    col: 0,
                },
                || bump(&mut next),
            );
        }
        // Re-look up every key: must hit (no extra builds).
        let next_before_relookup = next;
        for (func, file) in &keys {
            intern_frame(
                &mut table,
                &mut cache,
                &FrameKeyRef::Python {
                    func: InternedString::from_rc(func),
                    file: InternedString::from_rc(file),
                    line: 0,
                    col: 0,
                },
                || bump(&mut next),
            );
        }
        assert_eq!(
            next, next_before_relookup,
            "rehash on growth must preserve lookup hits"
        );
    }

    #[test]
    fn string_hash_cache_holds_strong_ref_to_pin_allocation() {
        // The cache must keep its source `Rc<str>` alive so the data pointer
        // can't be freed and reused by another allocation under us (ABA).
        // Verify the strong count goes up when we hash and stays up after the
        // caller drops their handle.
        let mut cache = StringHashCache::default();
        let s: Rc<str> = Rc::from("alpha");
        assert_eq!(Rc::strong_count(&s), 1);
        cache.hash_str(&s);
        assert_eq!(
            Rc::strong_count(&s),
            2,
            "cache must clone the Rc to pin the allocation"
        );
        // Caller drops their handle; cache's clone keeps the alloc alive.
        let weak = Rc::downgrade(&s);
        drop(s);
        assert!(
            weak.upgrade().is_some(),
            "cache pin should outlive the caller's Rc handle"
        );
    }

    #[test]
    fn string_hash_cache_returns_same_hash_for_distinct_rcs_with_equal_content() {
        let mut cache = StringHashCache::default();
        let a: Rc<str> = Rc::from("alpha");
        let b: Rc<str> = Rc::from("alpha");
        assert!(!Rc::ptr_eq(&a, &b));
        let ha = cache.hash_str(&a);
        let hb = cache.hash_str(&b);
        assert_eq!(ha, hb);
        assert_eq!(ha, FxBuildHasher.hash_one::<&str>("alpha"));
    }

    #[test]
    fn string_hash_cache_is_bounded() {
        let mut cache = StringHashCache::default();
        let strings: Vec<Rc<str>> = (0..=STRING_HASH_CACHE_CAPACITY)
            .map(|index| Rc::from(index.to_string()))
            .collect();

        for string in &strings {
            cache.hash_str(string);
        }

        assert_eq!(cache.map.len(), 1);
    }
}

//! Common utilities for collectors.

use std::fmt::Write as FmtWrite;
use std::hash::{BuildHasher, Hash, Hasher};
use std::io::{self, Read, Write as IoWrite};
use std::path::{Path, PathBuf};
use std::rc::Rc;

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
    #[inline]
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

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
        // Hash the bytes, not the pointer, so distinct allocations of the
        // same content land in the same bucket.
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

    /// Native line/column come from DWARF/MachO as `u32` and won't exceed
    /// `i32::MAX` in any real binary; clamp `None` to `-1` to share the
    /// `(i32, i32)` shape with Python frames.
    #[inline]
    #[must_use]
    pub fn from_native_symbol(sym: &'a NativeSymbol) -> Self {
        Self::NativeSymbol {
            name: InternedString::from_rc(&sym.name),
            module: InternedString::from_rc(&sym.module),
            file: sym.file.as_ref().map(InternedString::from_rc),
            line: sym.line.map_or(-1, |l| l as i32),
            col: sym.column.map_or(-1, |c| c as i32),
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
    let mut s = String::new();
    write_unknown_pc_name(&mut s, pc).expect("writing to String never fails");
    s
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
    map: FxHashMap<*const (), (Rc<str>, u64)>,
}

impl StringHashCache {
    /// Hash `s` once per unique `Rc<str>` pointer.
    #[inline]
    pub fn hash_str(&mut self, s: &Rc<str>) -> u64 {
        let ptr = Rc::as_ptr(s).cast::<()>();
        self.map
            .entry(ptr)
            .or_insert_with(|| (Rc::clone(s), FxBuildHasher.hash_one::<&str>(s)))
            .1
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

/// 64-bit FNV-1a prime for stack fingerprinting.
pub const FNV_PRIME: u64 = 0x0100_0000_01b3;
/// 64-bit FNV-1a offset basis.
pub const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

#[inline]
#[must_use]
pub fn escape_json_string(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => result.push_str("\\\""),
            '\\' => result.push_str("\\\\"),
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(result, "\\u{:04x}", c as u32);
            }
            c => result.push(c),
        }
    }
    result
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

#[inline]
#[must_use]
pub fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut base = path.as_os_str().to_os_string();
    base.push(".");
    base.push(suffix);
    PathBuf::from(base)
}

/// Packs a (process_id, thread_id) pair into a single u128 key for use as
/// a HashMap key in multi-process merged profiles.
///
/// Layout: `[process_id:u32 | thread_id:u64]`
///
/// The intermediate `i32 -> u32` cast on process_id prevents sign-extension
/// that would corrupt the upper 32 bits (where process_id lives).
#[inline]
#[must_use]
pub fn process_thread_key(process_id: i32, thread_id: u64) -> u128 {
    ((process_id as u32 as u128) << 64) | u128::from(thread_id)
}

/// Extract the thread ID (lower 64 bits) from a composite process-thread key.
#[inline]
#[must_use]
pub fn thread_id_from_key(key: u128) -> u64 {
    key as u64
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
pub fn read_f64(reader: &mut impl Read) -> io::Result<f64> {
    let mut bytes = [0u8; 8];
    reader.read_exact(&mut bytes)?;
    Ok(f64::from_le_bytes(bytes))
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

    #[test]
    fn test_escape_json_string_basic() {
        assert_eq!(escape_json_string("hello"), "hello");
        assert_eq!(escape_json_string("hello\"world"), "hello\\\"world");
        assert_eq!(escape_json_string("path\\to\\file"), "path\\\\to\\\\file");
    }

    #[test]
    fn test_escape_json_string_control_chars() {
        assert_eq!(escape_json_string("line1\nline2"), "line1\\nline2");
        assert_eq!(escape_json_string("col1\tcol2"), "col1\\tcol2");
        assert_eq!(escape_json_string("text\rmore"), "text\\rmore");
    }

    #[test]
    fn test_process_thread_key_basic() {
        // Normal positive values
        let key = process_thread_key(100, 200);
        assert_eq!(key >> 64, 100); // upper bits = pid
        assert_eq!(thread_id_from_key(key), 200);
    }

    #[test]
    fn test_process_thread_key_zero() {
        let key = process_thread_key(0, 0);
        assert_eq!(key, 0);
    }

    #[test]
    fn test_process_thread_key_no_collision() {
        // Different (pid, tid) pairs must produce different keys
        let k1 = process_thread_key(1, 2);
        let k2 = process_thread_key(2, 1);
        assert_ne!(k1, k2);

        // Same tid, different pid
        let k3 = process_thread_key(100, 1);
        let k4 = process_thread_key(200, 1);
        assert_ne!(k3, k4);
    }

    #[test]
    fn test_process_thread_key_negative_pid() {
        // Negative pid wraps via u32 cast (should not sign-extend)
        let key = process_thread_key(-1, 1);
        // -1i32 as u32 = 0xFFFF_FFFF, so upper bits = 0xFFFF_FFFF
        assert_eq!(key >> 64, 0xFFFF_FFFF);
        assert_eq!(thread_id_from_key(key), 1);
    }

    #[test]
    fn test_process_thread_key_preserves_full_64_bit_thread_id() {
        let thread_id = 0x1_0000_0001;
        let key = process_thread_key(123, thread_id);
        assert_eq!(key >> 64, 123);
        assert_eq!(thread_id_from_key(key), thread_id);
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
}

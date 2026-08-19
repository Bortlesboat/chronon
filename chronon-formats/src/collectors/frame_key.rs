//! Content-based frame keys and interning caches.

use std::hash::{BuildHasher, Hash, Hasher};
use std::rc::Rc;

use chronon_unwind::FrameInfo;
use chronon_unwind::{NativeFrame, NativeSymbol, UnresolvedFrameIdentity};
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
pub(super) struct InternedString(Rc<str>);

impl InternedString {
    /// Borrow as the underlying `Rc<str>`. Lets external caches keyed by
    /// `Rc::as_ptr` (such as [`StringHashCache`]) share this string's memo.
    #[inline]
    #[must_use]
    fn as_rc(&self) -> &Rc<str> {
        &self.0
    }

    /// Reborrow an existing `&Rc<str>` as `&InternedString` without
    /// allocating. Sound because of `#[repr(transparent)]`.
    #[inline]
    #[must_use]
    pub(super) fn from_rc(rc: &Rc<str>) -> &Self {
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
pub(super) enum FrameKey {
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
    NativeUnresolved(UnresolvedFrameIdentity<InternedString>),
}

/// Borrowed counterpart to [`FrameKey`] for cache lookups that don't want to
/// pay an `Rc::clone` per probe.
#[derive(Clone, Copy)]
pub(super) enum FrameKeyRef<'a> {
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
    NativeUnresolved(UnresolvedFrameIdentity<&'a InternedString>),
}

const TAG_PYTHON: u8 = 0;
const TAG_NATIVE_SYMBOL: u8 = 1;
const TAG_NATIVE_ADDRESS: u8 = 2;
const TAG_NATIVE_MODULE_OFFSET: u8 = 3;

impl FrameKeyRef<'_> {
    /// True when `self` and `key` would compare equal as owned [`FrameKey`]s.
    #[inline]
    #[must_use]
    pub(super) fn matches(&self, key: &FrameKey) -> bool {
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

            (Self::NativeUnresolved(identity), FrameKey::NativeUnresolved(key_identity)) => {
                match (identity, key_identity) {
                    (
                        UnresolvedFrameIdentity::Address(address),
                        UnresolvedFrameIdentity::Address(key_address),
                    ) => address == *key_address,
                    (
                        UnresolvedFrameIdentity::ModuleOffset { module, offset },
                        UnresolvedFrameIdentity::ModuleOffset {
                            module: key_module,
                            offset: key_offset,
                        },
                    ) => module == key_module && offset == *key_offset,
                    _ => false,
                }
            }

            _ => false,
        }
    }

    /// Build the owned [`FrameKey`] from this borrowed view, sharing each
    /// `Rc<str>` rather than reallocating. Called only on cache miss.
    #[inline]
    #[must_use]
    fn to_owned_key(self) -> FrameKey {
        match self {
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
            Self::NativeUnresolved(identity) => {
                FrameKey::NativeUnresolved(identity.map_module(Clone::clone))
            }
        }
    }
}

impl<'a> FrameKeyRef<'a> {
    #[inline]
    #[must_use]
    pub(super) fn from_python(frame: &'a FrameInfo) -> Self {
        Self::Python {
            func: InternedString::from_rc(&frame.func_name),
            file: InternedString::from_rc(&frame.file_name),
            line: frame.location.lineno,
            col: frame.location.column,
        }
    }

    #[inline]
    #[must_use]
    pub(super) fn from_native_symbol(sym: &'a NativeSymbol) -> Self {
        Self::NativeSymbol {
            name: InternedString::from_rc(&sym.name),
            module: InternedString::from_rc(sym.module_rc()),
            file: sym.file_rc().map(InternedString::from_rc),
            line: sym
                .line()
                .and_then(|line| i32::try_from(line).ok())
                .unwrap_or(-1),
            col: sym
                .column()
                .and_then(|column| i32::try_from(column).ok())
                .unwrap_or(-1),
        }
    }

    /// Returns a symbol key, module-relative fallback, or raw-address fallback.
    #[inline]
    #[must_use]
    pub(super) fn from_native_frame(frame: &'a NativeFrame) -> Self {
        match frame.symbol() {
            Some(sym) => Self::from_native_symbol(sym),
            None => Self::NativeUnresolved(
                frame
                    .unresolved_identity()
                    .map_module(InternedString::from_rc),
            ),
        }
    }
}

/// One slot in a [`FrameKeyTable`]: the owned key, its frame index, and the
/// hash that was used when it was inserted. The cached hash lets the rehash
/// closure passed to `HashTable::entry` return exactly the hash we stored
/// originally. Without it, table growth would re-bucket entries against a
/// different hash function and subsequent lookups would miss.
pub(super) struct FrameSlot {
    pub(super) key: FrameKey,
    pub(super) idx: u32,
    pub(super) hash: u64,
}

/// Frame interner cache: stores [`FrameSlot`]s and looks up by the borrowed
/// [`FrameKeyRef`] so the hit path does no `Rc::clone`s.
pub(super) type FrameKeyTable = HashTable<FrameSlot>;

/// Pointer-keyed memo table for `Rc<str>` values.
///
/// The stored strong `Rc<str>` pins each allocation so an address cannot be
/// reused for different contents while its memo entry is still live.
pub(super) struct RcStrPtrCache<T> {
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
    pub(super) fn get(&self, s: &Rc<str>) -> Option<&T> {
        self.map
            .get(&Rc::as_ptr(s).cast::<()>())
            .map(|(_, value)| value)
    }

    #[inline]
    pub(super) fn get_or_insert_with(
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
    pub(super) fn len(&self) -> usize {
        self.map.len()
    }

    #[inline]
    pub(super) fn clear(&mut self) {
        self.map.clear();
    }
}

/// Side cache of pre-computed FxHash output, keyed by `Rc<str>` pointer.
///
/// Different `Rc<str>` allocations holding identical contents resolve to the
/// same dedup index via [`FrameKeyRef::matches`], but their per-Rc hash work
/// repeats unless we cache it. This map keeps one hash per unique `Rc<str>`
/// instance. The full FrameKey hash is then a few u8/u64 mixes plus a
/// pointer-keyed lookup per string.
///
/// The cache stores a strong `Rc<str>` alongside each cached hash to pin the
/// allocation. Without this, a freed `Rc<str>` could be reused at the same
/// data address with different contents (ABA) and we'd hand back the previous
/// occupant's hash.
#[derive(Default)]
pub(super) struct StringHashCache {
    pub(super) map: RcStrPtrCache<u64>,
}

pub(super) const STRING_HASH_CACHE_CAPACITY: usize = 4096;

impl StringHashCache {
    /// Hash `s` once per unique `Rc<str>` pointer.
    #[inline]
    pub(super) fn hash_str(&mut self, s: &Rc<str>) -> u64 {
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
}

/// FxHash of a [`FrameKeyRef`], reusing per-string hashes from `string_cache`
/// so each unique string is byte-hashed at most once across the whole profile.
#[inline]
#[must_use]
fn frame_key_hash(string_cache: &mut StringHashCache, key: &FrameKeyRef<'_>) -> u64 {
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
        FrameKeyRef::NativeUnresolved(UnresolvedFrameIdentity::Address(pc)) => {
            hasher.write_u8(TAG_NATIVE_ADDRESS);
            hasher.write_u64(pc);
        }
        FrameKeyRef::NativeUnresolved(UnresolvedFrameIdentity::ModuleOffset { module, offset }) => {
            hasher.write_u8(TAG_NATIVE_MODULE_OFFSET);
            write_str(&mut hasher, string_cache, module);
            hasher.write_u64(offset);
        }
    }
    hasher.finish()
}

/// Cache hits perform no `Rc::clone`s; the miss path clones each held
/// `Rc<str>` exactly once and runs `build` to materialize the new frame.
#[inline]
pub(super) fn intern_frame<F>(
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

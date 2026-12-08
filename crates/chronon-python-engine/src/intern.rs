//! Session-wide interning for strings and Python code metadata.
//!
//! String handles remain stable for the session. Code IDs are valid only until
//! CPython's generation counter changes, when code metadata and cached locations
//! are cleared because code-object addresses can be reused.

use std::collections::hash_map::Entry;
use std::num::{NonZeroU128, NonZeroU32, NonZeroU64};
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::objects::code::{parse_linetable, LineTableCheckpoints};
use crate::{Error, Result};
use chronon_process::RemoteAddress;
use rustc_hash::{FxBuildHasher, FxHashMap};

use crate::types::address::CodeObjectAddr;
use chronon_process::LocationInfo;

// String handles store a 32-bit owner and index. Code metadata churns much
// faster, so its handles use a 64-bit owner and index.
static NEXT_OWNER_ID: AtomicU32 = AtomicU32::new(1);
static NEXT_CODE_OWNER_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct OwnerId(Option<u32>);

impl OwnerId {
    fn get(&mut self) -> Result<u32> {
        if let Some(id) = self.0 {
            return Ok(id);
        }
        let id = allocate_owner_id(&NEXT_OWNER_ID)?;
        self.0 = Some(id);
        Ok(id)
    }
}

fn allocate_owner_id(next: &AtomicU32) -> Result<u32> {
    next.try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .map_err(|_| Error::InvalidData("intern table identity space exhausted".into()))
}

#[derive(Default)]
struct CodeOwnerId(Option<u64>);

impl CodeOwnerId {
    fn get(&mut self) -> Result<u64> {
        if let Some(id) = self.0 {
            return Ok(id);
        }
        let id = allocate_code_owner_id(&NEXT_CODE_OWNER_ID)?;
        self.0 = Some(id);
        Ok(id)
    }
}

fn allocate_code_owner_id(next: &AtomicU64) -> Result<u64> {
    next.try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .map_err(|_| Error::InvalidData("code table identity space exhausted".into()))
}

#[inline]
fn handle_from_index(owner: &mut OwnerId, index: usize) -> Result<NonZeroU64> {
    let one_based = u32::try_from(index)
        .ok()
        .and_then(|index| index.checked_add(1))
        .and_then(NonZeroU32::new)
        .ok_or_else(|| Error::InvalidData("intern table index space exhausted".into()))?;
    Ok(NonZeroU64::from(one_based) | (u64::from(owner.get()?) << 32))
}

/// Handle to an interned string. The private high bits identify the owning
/// [`Interner`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(transparent)]
pub struct Sym(NonZeroU64);

impl Sym {
    #[inline]
    fn from_index(owner: &mut OwnerId, index: usize) -> Result<Self> {
        handle_from_index(owner, index).map(Self)
    }

    #[inline]
    #[must_use]
    fn owner(self) -> u32 {
        (self.0.get() >> 32) as u32
    }

    #[inline]
    #[must_use]
    fn index(self) -> usize {
        (self.0.get() as u32) as usize - 1
    }
}

/// Handle to interned code-object metadata. The private high 64 bits identify
/// the owning [`CodeTable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(transparent)]
pub struct CodeId(NonZeroU128);

impl CodeId {
    #[inline]
    fn from_index(owner: &mut CodeOwnerId, index: usize) -> Result<Self> {
        let one_based = u64::try_from(index)
            .ok()
            .and_then(|index| index.checked_add(1))
            .and_then(NonZeroU64::new)
            .ok_or_else(|| Error::InvalidData("code table index space exhausted".into()))?;
        Ok(Self(
            NonZeroU128::from(one_based) | (u128::from(owner.get()?) << 64),
        ))
    }

    #[inline]
    #[must_use]
    fn owner(self) -> u64 {
        (self.0.get() >> 64) as u64
    }

    #[inline]
    #[must_use]
    fn index(self) -> usize {
        (self.0.get() as u64) as usize - 1
    }
}

#[derive(Debug, Default)]
pub struct InternerStats {
    /// Strings newly interned (allocations).
    pub interned: u64,
    /// `intern` calls answered from the table.
    pub hits: u64,
}

/// Append-only string interner.
pub struct Interner {
    owner: OwnerId,
    strings: Vec<Rc<str>>,
    by_content: FxHashMap<Rc<str>, Sym>,
    stats: InternerStats,
}

impl Interner {
    #[must_use]
    pub fn new() -> Self {
        Self {
            owner: OwnerId::default(),
            strings: Vec::with_capacity(1024),
            by_content: FxHashMap::with_capacity_and_hasher(1024, FxBuildHasher),
            stats: InternerStats::default(),
        }
    }

    /// Intern `s`, returning its stable handle.
    pub fn intern(&mut self, s: &str) -> Result<Sym> {
        if let Some(&sym) = self.by_content.get(s) {
            self.stats.hits += 1;
            return Ok(sym);
        }
        let sym = Sym::from_index(&mut self.owner, self.strings.len())?;
        let string: Rc<str> = Rc::from(s);
        self.by_content.insert(Rc::clone(&string), sym);
        self.strings.push(string);
        self.stats.interned += 1;
        Ok(sym)
    }

    /// Clone the stored `Rc<str>` without copying the string bytes.
    #[inline]
    #[must_use]
    pub fn resolve_rc(&self, sym: Sym) -> Option<Rc<str>> {
        (Some(sym.owner()) == self.owner.0).then(|| Rc::clone(&self.strings[sym.index()]))
    }

    #[must_use]
    pub fn stats(&self) -> &InternerStats {
        &self.stats
    }
}

impl Default for Interner {
    fn default() -> Self {
        Self::new()
    }
}

/// Interned metadata for one Python code object.
#[derive(Debug, PartialEq)]
pub struct CodeMeta {
    pub func_name: Sym,
    pub file_name: Sym,
    /// Offset where the basename starts in the resolved `file_name`.
    pub basename_start: u32,
    pub first_lineno: i32,
    pub linetable: Rc<[u8]>,
    pub addr_code_adaptive: RemoteAddress,
}

#[derive(Debug, Default)]
pub struct CodeTableStats {
    pub hits: u64,
    pub misses: u64,
    /// Wholesale address-map flushes triggered by CPython's generation counter.
    pub invalidations: u64,
}

/// Code-object metadata keyed by remote address.
pub struct CodeTable {
    owner: CodeOwnerId,
    metas: Vec<CodeMeta>,
    by_addr: FxHashMap<CodeObjectAddr, CodeId>,
    location_cache: FxHashMap<(CodeId, usize), LocationInfo>,
    line_checkpoints: FxHashMap<CodeId, LineTableCheckpoints>,
    generation: u64,
    stats: CodeTableStats,
}

impl Default for CodeTable {
    fn default() -> Self {
        Self::new()
    }
}

impl CodeTable {
    #[must_use]
    pub fn new() -> Self {
        Self {
            owner: CodeOwnerId::default(),
            metas: Vec::with_capacity(1024),
            by_addr: FxHashMap::with_capacity_and_hasher(1024, FxBuildHasher),
            location_cache: FxHashMap::with_capacity_and_hasher(1024, FxBuildHasher),
            line_checkpoints: FxHashMap::default(),
            generation: 0,
            stats: CodeTableStats::default(),
        }
    }

    #[must_use]
    /// Look up an address and update hit or miss statistics.
    pub fn lookup(&mut self, addr: CodeObjectAddr) -> Option<CodeId> {
        match self.by_addr.get(&addr) {
            Some(&id) => {
                self.stats.hits += 1;
                Some(id)
            }
            None => {
                self.stats.misses += 1;
                None
            }
        }
    }

    /// Intern metadata for `addr`.
    pub fn insert(&mut self, addr: CodeObjectAddr, meta: CodeMeta) -> Result<CodeId> {
        let id = CodeId::from_index(&mut self.owner, self.metas.len())?;
        self.metas.push(meta);
        self.by_addr.insert(addr, id);
        Ok(id)
    }

    /// Resolve an id minted by this table.
    #[inline]
    #[must_use]
    pub fn meta(&self, id: CodeId) -> Option<&CodeMeta> {
        self.owns(id).then(|| &self.metas[id.index()])
    }

    #[inline]
    fn owns(&self, id: CodeId) -> bool {
        Some(id.owner()) == self.owner.0 && id.index() < self.metas.len()
    }

    /// Exchange cached contents while keeping each cache's cumulative statistics.
    pub fn swap_contents(&mut self, other: &mut Self) {
        std::mem::swap(self, other);
        std::mem::swap(&mut self.stats, &mut other.stats);
    }

    /// Flush address-keyed state and reclaim code metadata if CPython's
    /// generation counter moved.
    pub fn check_generation(&mut self, new_generation: u64) -> bool {
        if new_generation == self.generation {
            return false;
        }
        self.generation = new_generation;
        self.invalidate();
        true
    }

    /// Forget address-derived metadata when the owning interpreter changes.
    pub fn invalidate(&mut self) {
        self.owner = CodeOwnerId::default();
        self.by_addr.clear();
        self.location_cache.clear();
        self.line_checkpoints.clear();
        self.metas.clear();
        self.stats.invalidations += 1;
    }

    /// Parse an instruction offset with the same semantics as [`parse_linetable`].
    /// Repeated lookups deep in a table save checkpoints for this code object.
    ///
    /// # Errors
    /// Returns an error when the code ID belongs to another table or generation.
    pub fn parse_location(
        &mut self,
        code_id: CodeId,
        offset: usize,
    ) -> Result<Option<LocationInfo>> {
        if !self.owns(code_id) {
            return Err(Error::InvalidData(
                "code metadata handle is no longer valid".into(),
            ));
        }
        let meta = &self.metas[code_id.index()];
        // Each line-table byte can cover at most eight instructions.
        if offset / 8 >= meta.linetable.len() {
            return Ok(None);
        }
        if LineTableCheckpoints::can_index(offset, &meta.linetable) {
            match self.line_checkpoints.entry(code_id) {
                Entry::Occupied(mut slot) => {
                    return Ok(slot
                        .get_mut()
                        .locate(offset, &meta.linetable, meta.first_lineno));
                }
                Entry::Vacant(slot) => {
                    // The first lookup has no checkpoints to reuse.
                    slot.insert(LineTableCheckpoints::default());
                }
            }
        }
        Ok(parse_linetable(offset, &meta.linetable, meta.first_lineno))
    }

    #[inline]
    #[must_use]
    /// Return a cached location only when `code_id` belongs to this generation.
    pub fn get_location(&self, code_id: CodeId, bytecode_offset: usize) -> Option<&LocationInfo> {
        if !self.owns(code_id) {
            return None;
        }
        self.location_cache.get(&(code_id, bytecode_offset))
    }

    #[inline]
    /// Cache a location when `code_id` belongs to this generation.
    ///
    /// Stale IDs are ignored because their address may have been reused.
    pub fn insert_location(&mut self, code_id: CodeId, bytecode_offset: usize, info: LocationInfo) {
        if self.owns(code_id) {
            self.location_cache.insert((code_id, bytecode_offset), info);
        }
    }

    #[must_use]
    pub fn stats(&self) -> &CodeTableStats {
        &self.stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exhausted_owner_ids_never_wrap_or_reuse_an_identity() {
        let next = AtomicU32::new(u32::MAX - 1);
        assert_eq!(allocate_owner_id(&next).unwrap(), u32::MAX - 1);
        for _ in 0..2 {
            assert!(allocate_owner_id(&next).is_err());
            assert_eq!(next.load(Ordering::Relaxed), u32::MAX);
        }
    }

    #[test]
    fn code_owner_ids_cross_the_old_u32_limit() {
        let next = AtomicU64::new(u64::from(u32::MAX) - 1);
        for expected in [
            u64::from(u32::MAX) - 1,
            u64::from(u32::MAX),
            u64::from(u32::MAX) + 1,
        ] {
            let mut owner = CodeOwnerId(Some(allocate_code_owner_id(&next).unwrap()));
            let id = CodeId::from_index(&mut owner, 3).unwrap();
            assert_eq!(id.owner(), expected);
            assert_eq!(id.index(), 3);
        }
    }

    #[test]
    fn oversized_indices_fail_without_allocating_an_owner() {
        let mut owner = OwnerId::default();
        for index in [u32::MAX as usize, usize::MAX] {
            assert!(handle_from_index(&mut owner, index).is_err());
            assert_eq!(owner.0, None);
        }
        let handle = handle_from_index(&mut owner, u32::MAX as usize - 1).unwrap();
        assert_eq!(handle.get() as u32, u32::MAX);
    }

    #[test]
    fn intern_dedupes_and_resolves() {
        let mut interner = Interner::new();
        let a = interner.intern("foo.py").unwrap();
        let b = interner.intern("foo.py").unwrap();
        let c = interner.intern("bar.py").unwrap();
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(interner.resolve_rc(a).as_deref(), Some("foo.py"));
        assert_eq!(interner.resolve_rc(c).as_deref(), Some("bar.py"));
        assert_eq!(interner.stats().interned, 2);
        assert_eq!(interner.stats().hits, 1);
    }

    #[test]
    fn resolve_rc_shares_the_allocation() {
        let mut interner = Interner::new();
        let sym = interner.intern("shared").unwrap();
        let first = interner.resolve_rc(sym).expect("same interner");
        let second = interner.resolve_rc(sym).expect("same interner");
        assert!(Rc::ptr_eq(&first, &second));
    }

    #[test]
    fn foreign_symbols_are_rejected_even_when_the_index_exists() {
        let mut first = Interner::new();
        let foreign = first.intern("first").unwrap();
        let mut second = Interner::new();
        let local = second.intern("second").unwrap();

        assert_eq!(foreign.index(), local.index());
        assert_eq!(second.resolve_rc(foreign), None);
    }

    fn meta(interner: &mut Interner, func: &str, file: &str) -> CodeMeta {
        CodeMeta {
            func_name: interner.intern(func).unwrap(),
            file_name: interner.intern(file).unwrap(),
            basename_start: 0,
            first_lineno: 1,
            linetable: Rc::from([]),
            addr_code_adaptive: RemoteAddress::NULL,
        }
    }

    #[test]
    fn code_table_roundtrip_and_generation_flush() {
        let mut interner = Interner::new();
        let mut table = CodeTable::new();
        let addr = CodeObjectAddr::new(0x1000);

        assert_eq!(table.lookup(addr), None);
        let mut code = meta(&mut interner, "func", "file.py");
        code.linetable = Rc::from([0xff; 100]);
        let id = table.insert(addr, code).unwrap();
        assert_eq!(table.parse_location(id, usize::MAX).unwrap(), None);
        assert!(table.line_checkpoints.is_empty());
        assert!(table.parse_location(id, 799).unwrap().is_some());
        assert!(table.line_checkpoints[&id].is_empty());
        assert!(table.parse_location(id, 798).unwrap().is_some());
        assert!(!table.line_checkpoints[&id].is_empty());
        assert_eq!(table.lookup(addr), Some(id));
        assert_eq!(
            table.meta(id).map(|meta| meta.func_name),
            Some(interner.intern("func").unwrap())
        );

        table.check_generation(1);
        assert_eq!(table.meta(id), None);
        assert!(table.line_checkpoints.is_empty());
        assert_eq!(table.lookup(addr), None);
        let invalidations = table.stats().invalidations;
        table.check_generation(1);
        assert_eq!(table.stats().invalidations, invalidations);

        let id2 = table
            .insert(addr, meta(&mut interner, "func", "file.py"))
            .unwrap();
        assert_ne!(id2, id);
        assert!(table.parse_location(id, 0).is_err());
        assert_eq!(
            table.meta(id2).map(|meta| meta.func_name),
            Some(interner.intern("func").unwrap())
        );
    }

    #[test]
    fn foreign_code_ids_are_rejected_even_when_the_index_exists() {
        let mut interner = Interner::new();
        let mut first = CodeTable::new();
        let foreign = first
            .insert(
                CodeObjectAddr::new(0x1000),
                meta(&mut interner, "first", "first.py"),
            )
            .unwrap();
        let mut second = CodeTable::new();
        let local = second
            .insert(
                CodeObjectAddr::new(0x2000),
                meta(&mut interner, "second", "second.py"),
            )
            .unwrap();

        assert_eq!(foreign.index(), local.index());
        assert_eq!(second.meta(foreign), None);
        second.insert_location(foreign, 0, LocationInfo::default());
        assert_eq!(second.get_location(foreign, 0), None);
    }

    #[test]
    fn location_cache_flushes_with_generation() {
        let mut table = CodeTable::new();
        let addr = CodeObjectAddr::new(0x1000);
        let mut interner = Interner::new();
        let code_id = table
            .insert(addr, meta(&mut interner, "func", "file.py"))
            .unwrap();
        let info = LocationInfo {
            lineno: 7,
            end_lineno: 7,
            column: 0,
            end_column: 4,
        };
        table.insert_location(code_id, 42, info);
        assert_eq!(table.get_location(code_id, 42), Some(&info));
        table.check_generation(9);
        assert_eq!(table.get_location(code_id, 42), None);
    }
}

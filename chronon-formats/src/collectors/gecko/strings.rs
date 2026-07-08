//! String interning for Gecko format.

use std::rc::Rc;

use rustc_hash::{FxBuildHasher, FxHashMap};

use super::StringIdx;
use crate::collectors::utils::RcStrPtrCache;

const POINTER_CACHE_CAPACITY: usize = 4096;

pub(super) struct StringTable {
    pub(super) strings: Vec<Rc<str>>,
    map: FxHashMap<Rc<str>, StringIdx>,
    ptr_map: RcStrPtrCache<StringIdx>,
}

impl Default for StringTable {
    fn default() -> Self {
        Self::new()
    }
}

impl StringTable {
    #[must_use]
    pub(super) fn new() -> Self {
        let mut table = Self {
            strings: Vec::with_capacity(1024),
            map: FxHashMap::with_capacity_and_hasher(1024, FxBuildHasher),
            ptr_map: RcStrPtrCache::default(),
        };
        // Pre-populate with root string at index 0
        let root: Rc<str> = Rc::from("(root)");
        table.strings.push(root.clone());
        table.ptr_map.get_or_insert_with(&root, |_| StringIdx(0));
        table.map.insert(root, StringIdx(0));
        table
    }

    #[inline]
    pub(super) fn intern(&mut self, s: &Rc<str>) -> std::io::Result<StringIdx> {
        if let Some(&idx) = self.ptr_map.get(s) {
            return Ok(idx);
        }
        if self.ptr_map.len() >= POINTER_CACHE_CAPACITY {
            self.ptr_map.clear();
        }
        if let Some(&idx) = self.map.get(s) {
            self.ptr_map.get_or_insert_with(s, |_| idx);
            return Ok(idx);
        }
        let idx = StringIdx::from_len(self.strings.len())?;
        let rc = s.clone();
        self.strings.push(rc.clone());
        self.map.insert(rc.clone(), idx);
        self.ptr_map.get_or_insert_with(&rc, |_| idx);
        Ok(idx)
    }

    #[inline]
    pub(super) fn intern_str(&mut self, s: &str) -> std::io::Result<StringIdx> {
        if let Some(&idx) = self.map.get(s) {
            return Ok(idx);
        }
        let rc: Rc<str> = Rc::from(s);
        let idx = StringIdx::from_len(self.strings.len())?;
        self.strings.push(rc.clone());
        self.ptr_map.get_or_insert_with(&rc, |_| idx);
        self.map.insert(rc, idx);
        Ok(idx)
    }
}

//! String interning for Gecko format.

use std::rc::Rc;

use rustc_hash::{FxBuildHasher, FxHashMap};

pub struct StringTable {
    pub(super) strings: Vec<Rc<str>>,
    map: FxHashMap<Rc<str>, u32>,
    ptr_map: FxHashMap<*const u8, u32>,
}

impl Default for StringTable {
    fn default() -> Self {
        Self::new()
    }
}

impl StringTable {
    #[must_use]
    pub fn new() -> Self {
        let mut table = Self {
            strings: Vec::with_capacity(1024),
            map: FxHashMap::with_capacity_and_hasher(1024, FxBuildHasher),
            ptr_map: FxHashMap::with_capacity_and_hasher(1024, FxBuildHasher),
        };
        // Pre-populate with root string at index 0
        table.intern_str("(root)");
        table
    }

    #[inline]
    pub fn intern(&mut self, s: &Rc<str>) -> u32 {
        let ptr = Rc::as_ptr(s).cast::<u8>();
        if let Some(&idx) = self.ptr_map.get(&ptr) {
            return idx;
        }
        if let Some(&idx) = self.map.get(s) {
            self.ptr_map.insert(ptr, idx);
            return idx;
        }
        // String count fits in u32
        let idx = self.strings.len() as u32;
        let rc = s.clone();
        self.strings.push(rc.clone());
        self.map.insert(rc.clone(), idx);
        self.ptr_map.insert(Rc::as_ptr(&rc).cast::<u8>(), idx);
        idx
    }

    #[inline]
    pub fn intern_str(&mut self, s: &str) -> u32 {
        if let Some(&idx) = self.map.get(s) {
            return idx;
        }
        let rc: Rc<str> = Rc::from(s);
        // String count fits in u32
        let idx = self.strings.len() as u32;
        self.strings.push(rc.clone());
        self.ptr_map.insert(Rc::as_ptr(&rc).cast::<u8>(), idx);
        self.map.insert(rc, idx);
        idx
    }
}

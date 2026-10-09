use rustc_hash::{FxHashMap, FxHashSet};

use super::{FrameCache, FrameCacheConfig, TLBCCache};
use chronon_python_engine::intern::{CodeTable, Interner};
use chronon_python_engine::{InterpreterStateAddr, PythonRuntime, ThreadStateAddr};

/// Address-derived data belonging to one interpreter lifetime.
struct InterpreterCaches {
    frame: Option<FrameCache>,
    code: CodeTable,
    tlbc: Option<TLBCCache>,
}

impl InterpreterCaches {
    fn new(free_threaded: bool, frame_cache: Option<FrameCacheConfig>) -> Self {
        Self {
            frame: frame_cache.map(FrameCache::new),
            code: CodeTable::new(),
            tlbc: free_threaded.then(TLBCCache::default),
        }
    }

    fn invalidate(&mut self) {
        self.code.invalidate();
        if let Some(frame) = &mut self.frame {
            frame.clear();
        }
        if let Some(tlbc) = &mut self.tlbc {
            tlbc.clear();
        }
    }

    fn swap_contents(&mut self, other: &mut Self) {
        self.code.swap_contents(&mut other.code);
        if let (Some(frame), Some(other)) = (&mut self.frame, &mut other.frame) {
            frame.swap_contents(other);
        }
        if let (Some(tlbc), Some(other)) = (&mut self.tlbc, &mut other.tlbc) {
            tlbc.swap_contents(other);
        }
    }
}

/// Cache contents are interpreter-local; strings and cumulative statistics are shared.
pub(crate) struct PythonCaches {
    interpreter: Option<(InterpreterStateAddr, i64)>,
    active: InterpreterCaches,
    inactive: FxHashMap<InterpreterStateAddr, (i64, InterpreterCaches)>,
    frame_cache_config: Option<FrameCacheConfig>,
    predicted_tstates: FxHashMap<InterpreterStateAddr, ThreadStateAddr>,
    interner: Interner,
}

impl PythonCaches {
    pub(crate) fn new(runtime: PythonRuntime, frame_cache: Option<FrameCacheConfig>) -> Self {
        Self {
            interpreter: None,
            active: InterpreterCaches::new(runtime.is_free_threaded(), frame_cache),
            inactive: FxHashMap::default(),
            frame_cache_config: frame_cache,
            predicted_tstates: FxHashMap::default(),
            interner: Interner::new(),
        }
    }

    /// Keep caches across switches, but never across interpreter address reuse.
    pub(crate) fn select_interpreter(&mut self, address: InterpreterStateAddr, id: i64) {
        if self
            .interpreter
            .is_some_and(|(previous, _)| previous == address)
        {
            if self.interpreter != Some((address, id)) {
                self.active.invalidate();
                self.predicted_tstates.remove(&address);
            }
        } else if self.interpreter.is_some() || self.inactive.contains_key(&address) {
            let (cached_id, mut next) = self.inactive.remove(&address).unwrap_or_else(|| {
                (
                    id,
                    InterpreterCaches::new(self.active.tlbc.is_some(), self.frame_cache_config),
                )
            });
            self.active.swap_contents(&mut next);
            if let Some((previous_address, previous_id)) = self.interpreter {
                self.inactive.insert(previous_address, (previous_id, next));
            }
            if cached_id != id {
                self.active.invalidate();
                self.predicted_tstates.remove(&address);
            }
        }
        self.interpreter = Some((address, id));
    }

    /// Discard address-derived data after a speculative read failed validation.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn invalidate(&mut self) {
        self.active.invalidate();
        for (_, caches) in self.inactive.values_mut() {
            caches.invalidate();
        }
        self.predicted_tstates.clear();
    }

    pub(crate) fn disable_frame_cache(&mut self) {
        // Predictions depend on the frame-cache validation protocol.
        self.frame_cache_config = None;
        self.active.frame = None;
        for (_, caches) in self.inactive.values_mut() {
            caches.frame = None;
        }
        self.predicted_tstates.clear();
    }

    pub(crate) fn frame_cache(&self) -> Option<&FrameCache> {
        self.active.frame.as_ref()
    }

    pub(crate) fn frame_cache_mut(&mut self) -> Option<&mut FrameCache> {
        self.active.frame.as_mut()
    }

    pub(crate) fn begin_sample(&mut self) {
        // One sweep is one eviction epoch for every interpreter's frame cache.
        for caches in std::iter::once(&mut self.active)
            .chain(self.inactive.values_mut().map(|(_, caches)| caches))
        {
            if let Some(frame) = &mut caches.frame {
                frame.begin_sweep();
            }
        }
    }

    pub(crate) fn predicted_tstate(
        &self,
        interp_addr: InterpreterStateAddr,
    ) -> Option<ThreadStateAddr> {
        self.predicted_tstates
            .get(&interp_addr)
            .copied()
            .filter(|tstate_addr| !tstate_addr.is_null())
    }

    pub(crate) fn remember_tstate(
        &mut self,
        interp_addr: InterpreterStateAddr,
        tstate_addr: ThreadStateAddr,
    ) {
        if self.predicted_tstates.get(&interp_addr) != Some(&tstate_addr) {
            self.predicted_tstates.insert(interp_addr, tstate_addr);
        }
    }

    pub(crate) fn forget_tstate(&mut self, interp_addr: InterpreterStateAddr) {
        self.predicted_tstates.remove(&interp_addr);
    }

    pub(crate) fn prune_interpreters(
        &mut self,
        seen_interpreters: &FxHashSet<InterpreterStateAddr>,
    ) {
        // Prune only after a full interpreter sweep. Targeted sampling does not
        // prove that an absent interpreter was removed.
        self.predicted_tstates
            .retain(|addr, _| seen_interpreters.contains(addr));
        self.inactive
            .retain(|address, _| seen_interpreters.contains(address));
        if self
            .interpreter
            .is_some_and(|(address, _)| !seen_interpreters.contains(&address))
        {
            self.active.invalidate();
            self.interpreter = None;
        }
    }

    pub(crate) fn interner(&self) -> &Interner {
        &self.interner
    }

    pub(crate) fn code_table_mut(&mut self) -> &mut CodeTable {
        &mut self.active.code
    }

    pub(crate) fn code_table(&self) -> &CodeTable {
        &self.active.code
    }

    /// Split borrow for the code-metadata miss path: interning needs the
    /// interner and the code table at the same time.
    pub(crate) fn intern_state_mut(&mut self) -> (&mut Interner, &mut CodeTable) {
        (&mut self.interner, &mut self.active.code)
    }

    pub(crate) fn tlbc(&self) -> Option<&TLBCCache> {
        self.active.tlbc.as_ref()
    }

    pub(crate) fn tlbc_mut(&mut self) -> Option<&mut TLBCCache> {
        self.active.tlbc.as_mut()
    }

    pub(crate) fn tlbc_generation(&self) -> u32 {
        self.active.tlbc.as_ref().map_or(0, TLBCCache::generation)
    }

    pub(crate) fn check_tlbc_generation(&mut self, generation: u32) -> bool {
        self.active
            .tlbc
            .as_mut()
            .is_some_and(|cache| cache.check_generation(generation))
    }

    pub(crate) fn check_code_object_generation(&mut self, generation: u64) {
        if self.active.code.check_generation(generation) {
            if let Some(tlbc) = &mut self.active.tlbc {
                tlbc.clear();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_interpreter_lifetimes_invalidates_equal_generations() {
        let mut caches = PythonCaches::new(PythonRuntime::FreeThreaded, None);
        let address = InterpreterStateAddr::new(0x1000);
        caches.select_interpreter(address, 1);
        caches.check_code_object_generation(7);
        caches.check_tlbc_generation(3);
        caches.remember_tstate(address, ThreadStateAddr::new(0x2000));
        let invalidations = caches.active.code.stats().invalidations;
        caches.select_interpreter(address, 1);
        assert_eq!(caches.active.code.stats().invalidations, invalidations);
        assert!(caches.predicted_tstate(address).is_some());
        caches.select_interpreter(address, 2);
        caches.check_code_object_generation(7);
        caches.check_tlbc_generation(3);
        assert_eq!(caches.active.code.stats().invalidations, invalidations + 1);
        assert!(caches.predicted_tstate(address).is_none());
        caches.prune_interpreters(&FxHashSet::default());
        assert!(caches.interpreter.is_none());
    }

    #[test]
    fn active_interpreters_reuse_their_own_caches() {
        use super::super::tlbc::TLBCCacheEntry;
        use chronon_process::RemoteAddress;
        use chronon_python_engine::{CodeObjectAddr, TLBCIndex};

        let mut caches = PythonCaches::new(PythonRuntime::FreeThreaded, None);
        let first = InterpreterStateAddr::new(0x1000);
        let second = InterpreterStateAddr::new(0x2000);
        let code = CodeObjectAddr::new(0x3000);
        caches.select_interpreter(first, 1);
        caches.check_tlbc_generation(7);
        caches.tlbc_mut().unwrap().insert(
            code,
            TLBCCacheEntry {
                tlbc_array: vec![RemoteAddress::new(0x4000)],
                generation: 7,
            },
        );
        caches.select_interpreter(second, 2);
        caches.check_tlbc_generation(9);
        assert!(caches.tlbc_mut().unwrap().get(code, 9).is_none());
        caches.select_interpreter(first, 1);
        assert_eq!(caches.tlbc_generation(), 7);
        assert_eq!(
            caches
                .tlbc_mut()
                .unwrap()
                .get(code, 7)
                .unwrap()
                .get(TLBCIndex::main()),
            Some(RemoteAddress::new(0x4000))
        );
        assert_eq!(caches.tlbc().unwrap().stats().hits, 1);
        assert_eq!(caches.tlbc().unwrap().stats().misses, 1);
        assert_eq!(caches.tlbc().unwrap().stats().invalidations, 2);

        // Removing the active interpreter must retain the other interpreter's cache.
        caches.prune_interpreters(&FxHashSet::from_iter([second]));
        assert!(caches.interpreter.is_none());
        caches.select_interpreter(second, 2);
        assert_eq!(caches.tlbc_generation(), 9);
        assert!(caches.inactive.is_empty());
        caches.select_interpreter(first, 3);
        assert!(caches.tlbc_mut().unwrap().get(code, 7).is_none());
        caches.prune_interpreters(&FxHashSet::from_iter([first]));
        assert!(caches.inactive.is_empty());

        // Reusing a parked interpreter address must also discard its entries.
        caches.tlbc_mut().unwrap().insert(
            code,
            TLBCCacheEntry {
                tlbc_array: vec![RemoteAddress::new(0x5000)],
                generation: 7,
            },
        );
        caches.select_interpreter(second, 4);
        caches.select_interpreter(first, 5);
        assert!(caches.tlbc_mut().unwrap().get(code, 7).is_none());
    }

    #[test]
    fn invalidation_clears_every_interpreter_and_preserves_configuration() {
        use crate::cache::FrameWalkBuffer;
        use chronon_python_engine::{FrameAddr, FrameInfo};

        let mut caches = PythonCaches::new(
            PythonRuntime::FreeThreaded,
            Some(FrameCacheConfig::default()),
        );
        let interpreters = [
            (InterpreterStateAddr::new(0x1000), 1),
            (InterpreterStateAddr::new(0x2000), 2),
        ];
        let tstate = ThreadStateAddr::new(0x4000);
        let frame = FrameAddr::new(0x5000);
        let symbol = caches.interner.intern("cached").unwrap();
        for (address, id) in interpreters {
            caches.select_interpreter(address, id);
            caches.remember_tstate(address, tstate);
            let mut buffer = FrameWalkBuffer::default();
            buffer.set_record_links(true);
            buffer.walked_frames = 1;
            buffer.push(FrameInfo::synthetic("cached"), frame, FrameAddr::NULL);
            let (_, stored) =
                caches
                    .frame_cache_mut()
                    .unwrap()
                    .store_full_walk(tstate, 7, &mut buffer);
            assert!(stored);
        }

        caches.invalidate();
        assert!(caches.predicted_tstates.is_empty());
        assert!(caches.frame_cache_config.is_some());
        assert_eq!(
            caches.interner.resolve_rc(symbol).unwrap().as_ref(),
            "cached"
        );

        for interpreter in
            std::iter::once(&caches.active).chain(caches.inactive.values().map(|(_, cache)| cache))
        {
            assert_eq!(interpreter.code.stats().invalidations, 1);
            assert_eq!(interpreter.tlbc.as_ref().unwrap().stats().invalidations, 1);
            assert!(interpreter
                .frame
                .as_ref()
                .unwrap()
                .predicted_top_frame(tstate)
                .is_none());
        }
    }

    #[test]
    fn configuration_disable_clears_predictions() {
        let mut caches = PythonCaches::new(PythonRuntime::Gil, Some(FrameCacheConfig::default()));
        let interp = InterpreterStateAddr::new(0x1000);
        let tstate = ThreadStateAddr::new(0x2000);

        caches.select_interpreter(interp, 1);
        caches.remember_tstate(interp, tstate);
        let other = InterpreterStateAddr::new(0x3000);
        caches.select_interpreter(other, 2);
        caches.disable_frame_cache();

        assert_eq!(caches.predicted_tstate(interp), None);
        assert!(caches.frame_cache().is_none());
        caches.select_interpreter(interp, 1);
        assert!(caches.frame_cache().is_none());
        caches.select_interpreter(InterpreterStateAddr::new(0x4000), 3);
        assert!(caches.frame_cache().is_none());
    }

    #[test]
    fn tlbc_cache_owns_its_generation() {
        let mut caches = PythonCaches::new(PythonRuntime::FreeThreaded, None);

        assert_eq!(caches.tlbc_generation(), 0);
        assert!(caches.check_tlbc_generation(7));
        assert_eq!(caches.tlbc_generation(), 7);
        assert!(!caches.check_tlbc_generation(7));
    }

    #[test]
    fn pruning_predictions_uses_traversal_owned_seen_set() {
        let mut caches = PythonCaches::new(PythonRuntime::Gil, None);
        let kept_interp = InterpreterStateAddr::new(0x1000);
        let stale_interp = InterpreterStateAddr::new(0x2000);

        caches.remember_tstate(kept_interp, ThreadStateAddr::new(0x3000));
        caches.remember_tstate(stale_interp, ThreadStateAddr::new(0x4000));

        let seen = FxHashSet::from_iter([kept_interp]);
        caches.prune_interpreters(&seen);

        assert!(caches.predicted_tstate(kept_interp).is_some());
        assert_eq!(caches.predicted_tstate(stale_interp), None);
    }
}

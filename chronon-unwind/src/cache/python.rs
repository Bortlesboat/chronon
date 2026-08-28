use rustc_hash::{FxHashMap, FxHashSet};

use super::{FrameCache, FrameCacheConfig, TLBCCache};
use crate::types::NativeThreadId;
use chronon_python_engine::intern::{CodeTable, Interner};
use chronon_python_engine::{InterpreterStateAddr, PythonRuntime, ThreadStateAddr};

/// State reused across Python samples. The frame cache reuses caller frames;
/// `CodeTable` caches code metadata; the TLBC cache maps free-threaded bytecode
/// copies; and the interner shares strings.
pub(crate) struct PythonCaches {
    frame: Option<FrameCache>,
    observing_threads: bool,
    observed_threads: FxHashSet<NativeThreadId>,
    predicted_tstates: FxHashMap<InterpreterStateAddr, ThreadStateAddr>,
    interner: Interner,
    code: CodeTable,
    tlbc: Option<TLBCCache>,
}

impl PythonCaches {
    pub(crate) fn new(runtime: PythonRuntime, frame_cache: Option<FrameCacheConfig>) -> Self {
        Self {
            frame: frame_cache.map(FrameCache::new),
            observing_threads: false,
            observed_threads: FxHashSet::default(),
            predicted_tstates: FxHashMap::default(),
            interner: Interner::new(),
            code: CodeTable::new(),
            tlbc: runtime.is_free_threaded().then(TLBCCache::default),
        }
    }

    pub(crate) fn disable_frame_cache(&mut self) {
        self.frame = None;
        self.predicted_tstates.clear();
    }

    pub(crate) fn frame_cache(&self) -> Option<&FrameCache> {
        self.frame.as_ref()
    }

    pub(crate) fn frame_cache_mut(&mut self) -> Option<&mut FrameCache> {
        self.frame.as_mut()
    }

    pub(crate) fn begin_sample(&mut self, track_native_threads: bool) {
        if let Some(frame) = &mut self.frame {
            frame.begin_sweep();
        }
        self.observing_threads = track_native_threads;
        if track_native_threads {
            self.observed_threads.clear();
        }
    }

    pub(crate) fn finish_sample(&mut self) {
        self.observing_threads = false;
    }

    pub(crate) fn cancel_sample(&mut self) {
        self.observing_threads = false;
        self.observed_threads.clear();
    }

    pub(crate) fn observe_thread(&mut self, thread_id: NativeThreadId) {
        if self.observing_threads {
            self.observed_threads.insert(thread_id);
        }
    }

    pub(crate) fn observed_thread(&self, thread_id: NativeThreadId) -> bool {
        self.observing_threads && self.observed_threads.contains(&thread_id)
    }

    pub(crate) fn observed_thread_count(&self) -> usize {
        if self.observing_threads {
            self.observed_threads.len()
        } else {
            0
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

    pub(crate) fn prune_tstates(&mut self, seen_interpreters: &FxHashSet<InterpreterStateAddr>) {
        self.predicted_tstates
            .retain(|addr, _| seen_interpreters.contains(addr));
    }

    pub(crate) fn interner(&self) -> &Interner {
        &self.interner
    }

    pub(crate) fn code_table_mut(&mut self) -> &mut CodeTable {
        &mut self.code
    }

    pub(crate) fn code_table(&self) -> &CodeTable {
        &self.code
    }

    /// Split borrow for the code-metadata miss path: interning needs the
    /// interner and the code table at the same time.
    pub(crate) fn intern_state_mut(&mut self) -> (&mut Interner, &mut CodeTable) {
        (&mut self.interner, &mut self.code)
    }

    pub(crate) fn tlbc(&self) -> Option<&TLBCCache> {
        self.tlbc.as_ref()
    }

    pub(crate) fn tlbc_mut(&mut self) -> Option<&mut TLBCCache> {
        self.tlbc.as_mut()
    }

    pub(crate) fn tlbc_generation(&self) -> u32 {
        self.tlbc.as_ref().map_or(0, TLBCCache::generation)
    }

    pub(crate) fn check_tlbc_generation(&mut self, generation: u32) -> bool {
        self.tlbc
            .as_mut()
            .is_some_and(|cache| cache.check_generation(generation))
    }

    pub(crate) fn check_code_object_generation(&mut self, generation: u64) {
        self.code.check_generation(generation);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configuration_disable_clears_predictions() {
        let mut caches =
            PythonCaches::new(PythonRuntime::Gil314Plus, Some(FrameCacheConfig::default()));
        let interp = InterpreterStateAddr::new(0x1000);
        let tstate = ThreadStateAddr::new(0x2000);

        caches.remember_tstate(interp, tstate);
        caches.disable_frame_cache();

        assert_eq!(caches.predicted_tstate(interp), None);
    }

    #[test]
    fn tlbc_cache_owns_its_generation() {
        let mut caches = PythonCaches::new(PythonRuntime::FreeThreaded314Plus, None);

        assert_eq!(caches.tlbc_generation(), 0);
        assert!(caches.check_tlbc_generation(7));
        assert_eq!(caches.tlbc_generation(), 7);
        assert!(!caches.check_tlbc_generation(7));
    }

    #[test]
    fn pruning_predictions_uses_traversal_owned_seen_set() {
        let mut caches = PythonCaches::new(PythonRuntime::Gil314Plus, None);
        let kept_interp = InterpreterStateAddr::new(0x1000);
        let stale_interp = InterpreterStateAddr::new(0x2000);

        caches.remember_tstate(kept_interp, ThreadStateAddr::new(0x3000));
        caches.remember_tstate(stale_interp, ThreadStateAddr::new(0x4000));

        let seen = FxHashSet::from_iter([kept_interp]);
        caches.prune_tstates(&seen);

        assert!(caches.predicted_tstate(kept_interp).is_some());
        assert_eq!(caches.predicted_tstate(stale_interp), None);
    }
}

use rustc_hash::{FxHashMap, FxHashSet};

use super::{CodeObjectCache, FrameCache, FrameCacheConfig, TLBCCache};
use crate::types::NativeThreadId;
use chronon_python_engine::{InterpreterStateAddr, PythonRuntime, ThreadStateAddr};

pub(crate) struct PythonCaches {
    frame: FrameCache,
    predicted_tstates: FxHashMap<InterpreterStateAddr, ThreadStateAddr>,
    code_objects: CodeObjectCache,
    tlbc: Option<TLBCCache>,
}

impl PythonCaches {
    pub(crate) fn new(runtime: PythonRuntime) -> Self {
        Self {
            frame: FrameCache::disabled(),
            predicted_tstates: FxHashMap::default(),
            code_objects: CodeObjectCache::new(),
            tlbc: runtime.is_free_threaded().then(TLBCCache::new),
        }
    }

    pub(crate) fn configure_frame_cache(&mut self, enabled: bool) {
        if enabled {
            self.enable_frame_cache();
        } else {
            self.disable_frame_cache();
        }
    }

    pub(crate) fn frame_cache_enabled(&self) -> bool {
        self.frame.is_enabled()
    }

    pub(crate) fn enable_frame_cache(&mut self) {
        if !self.frame.is_enabled() {
            self.frame = FrameCache::new(FrameCacheConfig::default());
        }
    }

    pub(crate) fn enable_frame_cache_with_config(&mut self, config: FrameCacheConfig) {
        self.frame = FrameCache::new(config);
    }

    pub(crate) fn disable_frame_cache(&mut self) {
        self.frame = FrameCache::disabled();
        self.predicted_tstates.clear();
    }

    pub(crate) fn frame_cache(&self) -> Option<&FrameCache> {
        self.frame.is_enabled().then_some(&self.frame)
    }

    pub(crate) fn frame_cache_mut(&mut self) -> Option<&mut FrameCache> {
        self.frame.is_enabled().then_some(&mut self.frame)
    }

    pub(crate) fn begin_sample(&mut self, track_native_threads: bool) {
        self.frame.begin_sample(track_native_threads);
    }

    pub(crate) fn finish_sample(&mut self) {
        self.frame.finish_sample();
    }

    pub(crate) fn cancel_sample(&mut self) {
        self.frame.cancel_sample();
    }

    pub(crate) fn observe_thread(&mut self, thread_id: NativeThreadId) {
        self.frame.observe_thread(thread_id);
    }

    pub(crate) fn observed_thread(&self, thread_id: NativeThreadId) -> bool {
        self.frame.observed_thread(thread_id)
    }

    pub(crate) fn observed_thread_count(&self) -> usize {
        self.frame.observed_thread_count()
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

    pub(crate) fn code_objects(&self) -> &CodeObjectCache {
        &self.code_objects
    }

    pub(crate) fn code_objects_mut(&mut self) -> &mut CodeObjectCache {
        &mut self.code_objects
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
        self.code_objects.check_generation(generation);
    }

    pub(crate) fn clear(&mut self) {
        self.frame.clear();
        self.predicted_tstates.clear();
        self.code_objects.clear();
        if let Some(cache) = self.tlbc.as_mut() {
            cache.clear();
        }
    }

    pub(crate) fn cleanup_reusable(&mut self) {
        self.frame.clear();
        self.code_objects.clear();
        if let Some(cache) = self.tlbc.as_mut() {
            cache.clear();
        }
    }

    #[cfg(test)]
    pub(crate) fn disable_tlbc(&mut self) {
        self.tlbc = None;
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use chronon_process::RemoteAddress;

    use super::*;
    use crate::cache::CachedCodeMetadata;

    fn metadata() -> CachedCodeMetadata {
        CachedCodeMetadata {
            func_name: Rc::from("function"),
            file_name: Rc::from("module.py"),
            basename_start: 0,
            first_lineno: 1,
            linetable: Rc::from([]),
            addr_code_adaptive: RemoteAddress::NULL,
        }
    }

    #[test]
    fn configuration_disable_clears_predictions() {
        let mut caches = PythonCaches::new(PythonRuntime::Gil314Plus);
        let interp = InterpreterStateAddr::new(0x1000);
        let tstate = ThreadStateAddr::new(0x2000);

        caches.remember_tstate(interp, tstate);
        caches.configure_frame_cache(false);

        assert_eq!(caches.predicted_tstate(interp), None);
    }

    #[test]
    fn clear_resets_every_cache_without_disabling_frame_cache() {
        let mut caches = PythonCaches::new(PythonRuntime::Gil314Plus);
        let interp = InterpreterStateAddr::new(0x1000);
        let tstate = ThreadStateAddr::new(0x2000);
        let code = chronon_python_engine::CodeObjectAddr::new(0x3000);

        caches.enable_frame_cache();
        caches.remember_tstate(interp, tstate);
        caches.code_objects_mut().insert(code, metadata());
        caches.clear();

        assert!(caches.frame_cache_enabled());
        assert_eq!(caches.predicted_tstate(interp), None);
        assert!(caches.code_objects().is_empty());
    }

    #[test]
    fn reusable_cleanup_preserves_interpreter_predictions() {
        let mut caches = PythonCaches::new(PythonRuntime::Gil314Plus);
        let interp = InterpreterStateAddr::new(0x1000);
        let tstate = ThreadStateAddr::new(0x2000);

        caches.remember_tstate(interp, tstate);
        caches.cleanup_reusable();

        assert_eq!(caches.predicted_tstate(interp), Some(tstate));
    }

    #[test]
    fn tlbc_cache_owns_its_generation() {
        let mut caches = PythonCaches::new(PythonRuntime::FreeThreaded314Plus);

        assert_eq!(caches.tlbc_generation(), 0);
        assert!(caches.check_tlbc_generation(7));
        assert_eq!(caches.tlbc_generation(), 7);
        assert!(!caches.check_tlbc_generation(7));
    }

    #[test]
    fn pruning_predictions_uses_traversal_owned_seen_set() {
        let mut caches = PythonCaches::new(PythonRuntime::Gil314Plus);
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

//! On-disk symbol-map loading and Linux debug redirects.

use super::*;

impl SymbolizerWrapper {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn symbolize_with_wholesym(
        &mut self,
        path: &Path,
        lookup_address: LookupAddress,
        module_offset: u64,
        module_rc: &Rc<NativeSymbolPath>,
        is_python_runtime: bool,
    ) -> Option<Vec<NativeSymbol>> {
        self.ensure_symbol_map_loaded(path);
        let symbol_map = Rc::clone(self.image_states.get(path)?.symbol_map.get()?);
        let addr_info = self.runtime.block_on(symbol_map.lookup(lookup_address))?;
        let include_inlines = self.include_inlines;
        let source_paths = &mut self.image_states.get_mut(path)?.source_paths;
        Some(build_native_symbols_from_wholesym(
            addr_info,
            &symbol_map,
            source_paths,
            module_rc,
            module_offset,
            is_python_runtime,
            include_inlines,
        ))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn ensure_symbol_map_loaded(&mut self, path: &Path) {
        self.ensure_symbol_map_loaded_after_prefetch(path);
    }

    pub(super) fn ensure_symbol_map_loaded_after_prefetch(&mut self, path: &Path) {
        if self.symbol_map_attempted(path) {
            return;
        }

        #[cfg(target_os = "linux")]
        let load_path = {
            self.ensure_linux_debug_file(path);
            self.image_states
                .get(path)
                .and_then(|state| state.debug_file.get().cloned())
                .unwrap_or_else(|| path.to_path_buf())
        };
        #[cfg(target_os = "macos")]
        let load_path = path.to_path_buf();

        let shared = self
            .shared_symbol_maps
            .clone()
            .and_then(|maps| Some((maps, ImageKey::for_path(path)?)));

        if let Some((maps, key)) = &shared {
            let cached = maps.take_cached(key);
            if cached.is_attempted() {
                #[cfg(target_os = "linux")]
                let failed = matches!(cached, LoadState::Failed);
                self.image_state_mut(path).symbol_map = cached;
                #[cfg(target_os = "linux")]
                if failed {
                    self.fail_symbol_map(path);
                }
                return;
            }
        }

        let started_at = Instant::now();
        #[cfg(target_os = "macos")]
        let disambiguator = Some(MultiArchDisambiguator::BestMatchForNative);
        #[cfg(target_os = "linux")]
        let disambiguator = None;
        let loaded = self.runtime.block_on(
            self.symbol_manager
                .load_symbol_map_for_binary_at_path(&load_path, disambiguator),
        );
        if let Err(err) = &loaded {
            tracing::debug!(target: "chronon::native::symbols",
                module = %path.display(),
                error = %err,
                "wholesym failed to load symbols for module"
            );
        }
        let succeeded = loaded.is_ok();
        let state = self.image_state_mut(path);
        state.symbol_map = loaded
            .map(Rc::new)
            .map_or(LoadState::Failed, LoadState::Loaded);
        if let Some((maps, key)) = shared {
            // Do not publish a map under stale metadata if the image was
            // replaced while wholesym was opening it.
            if key.matches_path_metadata(path) {
                maps.store(key, &state.symbol_map);
            }
        }
        tracing::debug!(
            target: "chronon::native::symbols",
            module = %path.display(),
            elapsed_ms = started_at.elapsed().as_millis(),
            loaded = succeeded,
            "native symbol map load completed"
        );
        #[cfg(target_os = "linux")]
        if !succeeded {
            self.fail_symbol_map(path);
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn ensure_linux_debug_file(&mut self, path: &Path) {
        if self
            .image_states
            .get(path)
            .is_some_and(|state| state.debug_file.is_attempted())
        {
            return;
        }
        let debug_file = find_linux_debug_file(path, &self.local_debug_dirs);
        let state = self.image_state_mut(path);
        match debug_file {
            Some(debug_file) => state.debug_file.store(debug_file),
            None => state.debug_file.store_failure(),
        }
    }
}

//! On-disk symbol-map loading and Linux debug redirects.

use super::*;

impl SymbolizerWrapper {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn symbolize_with_wholesym(
        &mut self,
        path: &Path,
        lookup_address: LookupAddress,
        module_offset: u64,
        module_rc: &Rc<str>,
        is_python_runtime: bool,
    ) -> Option<Vec<NativeSymbol>> {
        self.ensure_symbol_map_loaded(path);
        let symbol_map = self.image_states.get(path)?.symbol_map.get()?;
        let addr_info = self.runtime.block_on(symbol_map.lookup(lookup_address))?;
        Some(build_native_symbols_from_wholesym(
            addr_info,
            symbol_map,
            module_rc,
            module_offset,
            is_python_runtime,
            self.include_inlines,
        ))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn ensure_symbol_map_loaded(&mut self, path: &Path) {
        if self.symbol_map_attempted(path) {
            return;
        }

        #[cfg(target_os = "linux")]
        self.prefetch_linux_debug_redirects([path]);

        self.ensure_symbol_map_loaded_after_prefetch(path);
    }

    pub(super) fn ensure_symbol_map_loaded_after_prefetch(&mut self, path: &Path) {
        if self.symbol_map_attempted(path) {
            return;
        }

        let shared = self
            .shared_symbol_maps
            .clone()
            .and_then(|maps| Some((maps, ImageKey::for_path(path)?)));

        if let Some((maps, key)) = &shared {
            let cached = maps.take_cached(key);
            if cached.is_attempted() {
                self.image_states
                    .entry(path.to_path_buf())
                    .or_default()
                    .symbol_map = cached;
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
                .load_symbol_map_for_binary_at_path(path, disambiguator),
        );
        if let Err(err) = &loaded {
            tracing::debug!(name: "wholesym load failed", target: "chronon_native_engine::symbols",
                module = %path.display(),
                error = %err,
                "wholesym failed to load symbols for module"
            );
        }
        let succeeded = loaded.is_ok();
        let state = self.image_states.entry(path.to_path_buf()).or_default();
        state.symbol_map = match loaded {
            Ok(symbol_map) => LoadState::Loaded(Rc::new(symbol_map)),
            Err(_) => LoadState::Failed,
        };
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
    }

    /// Discover and cache debug-file redirects for `paths` (skipping ones
    /// already cached); rebuild the `SymbolManager` once if anything new.
    #[cfg(target_os = "linux")]
    pub(crate) fn prefetch_linux_debug_redirects<P>(&mut self, paths: impl IntoIterator<Item = P>)
    where
        P: AsRef<Path>,
    {
        let started_at = Instant::now();
        let mut attempted = 0usize;
        let mut discovered = 0usize;
        for path in paths {
            let path = path.as_ref();
            if self
                .image_states
                .get(path)
                .is_some_and(|state| state.debug_redirect.is_some())
            {
                continue;
            }
            attempted += 1;
            let module_started_at = Instant::now();
            let redirect =
                discover_linux_debug_file_redirect(&self.runtime, path, &self.local_debug_dirs);
            tracing::debug!(
                target: "chronon::native::symbols",
                module = %path.display(),
                elapsed_ms = module_started_at.elapsed().as_millis(),
                found = redirect.is_some(),
                "debug-file redirect discovery completed"
            );
            if let Some(redirect) = redirect {
                self.image_states
                    .entry(path.to_path_buf())
                    .or_default()
                    .debug_redirect = Some(redirect);
                discovered += 1;
            }
        }
        if discovered != 0 {
            self.rebuild_symbol_manager();
        }
        tracing::debug!(
            target: "chronon::native::symbols",
            attempted,
            discovered,
            elapsed_ms = started_at.elapsed().as_millis(),
            "debug-file redirect discovery phase completed"
        );
    }
}

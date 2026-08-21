//! On-disk symbol-map loading and Linux debug redirects.

use super::*;
use std::time::Instant;

impl SymbolizerWrapper {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn symbolize_with_wholesym(
        &mut self,
        image: &ResolvedImage,
        lookup_address: LookupAddress,
    ) -> Option<Vec<NativeSymbol>> {
        self.ensure_symbol_map_loaded(&image.path);
        let symbol_map = Rc::clone(
            self.image_states
                .get(image.path.as_ref())?
                .symbol_map
                .get()?,
        );
        let addr_info = self.runtime.block_on(symbol_map.lookup(lookup_address))?;
        let include_inlines = self.include_inlines;
        let source_paths = &mut self.image_states.get_mut(image.path.as_ref())?.source_paths;
        Some(build_native_symbols_from_wholesym(
            addr_info,
            &symbol_map,
            source_paths,
            image,
            include_inlines,
        ))
    }

    pub(super) fn ensure_symbol_map_loaded(&mut self, path: &Path) {
        if self.symbol_map_attempted(path) {
            return;
        }

        #[cfg(target_os = "linux")]
        let load_path = {
            self.ensure_linux_debug_file(path);
            // Build-ID-less debuglink files need the linked ELF as Wholesym's
            // entry point; direct loading retains names but loses DWARF lines.
            self.image_states
                .get(path)
                .and_then(|state| match state.debug_file.get() {
                    Some(LinuxDebugFile::BuildId(debug_file)) => Some(debug_file.clone()),
                    Some(LinuxDebugFile::DebugLink) | None => None,
                })
                .unwrap_or_else(|| path.to_path_buf())
        };
        #[cfg(target_os = "macos")]
        let load_path = path.to_path_buf();

        self.load_symbol_map_from_path(path, &load_path);
    }

    pub(super) fn load_symbol_map_from_path(&mut self, path: &Path, load_path: &Path) {
        let shared = self
            .shared_symbol_maps
            .clone()
            .zip(ImageKey::for_path(load_path));

        if let Some((maps, key)) = &shared {
            if let Some(cached) = maps.take_cached(key) {
                self.image_state_mut(path).symbol_map = LoadState::Loaded(cached);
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
                .load_symbol_map_for_binary_at_path(load_path, disambiguator),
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
            if key.matches_path_metadata(load_path) {
                if let LoadState::Loaded(map) = &state.symbol_map {
                    maps.store(key, map);
                }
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

    #[cfg(target_os = "linux")]
    fn ensure_linux_debug_file(&mut self, path: &Path) {
        if self
            .image_states
            .get(path)
            .is_some_and(|state| state.debug_file.is_attempted())
        {
            return;
        }
        let debug_file = find_linux_debug_file(path, &self.local_debug_dirs)
            .map(LinuxDebugFile::BuildId)
            .or_else(|| {
                gnu_debuglink_file(path).map(|debuglink| {
                    if debuglink.has_build_id {
                        LinuxDebugFile::BuildId(debuglink.path)
                    } else {
                        LinuxDebugFile::DebugLink
                    }
                })
            });
        self.image_state_mut(path)
            .debug_file
            .store_option(debug_file);
    }
}

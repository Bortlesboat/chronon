//! Native symbolizer adapter used by perf replay.

use super::*;
use std::collections::hash_map::Entry;

/// Adapts Chronon's native symbolizer to StackPulse replay batches.
///
/// Mapping IDs identify one load of an image. Several mapping IDs can refer to
/// the same image, so they share an `ExactSymModuleIdentity` until the last
/// mapping retires. An initialization error is logged and leaves native frames
/// unresolved; it does not stop replay.
pub(super) struct ChrononNativeSymbolizer {
    inner: Option<SymbolizerWrapper>,
    modules: FxHashMap<u32, CachedModule>,
    image_identities: FxHashMap<NativeImageId, ExactSymModuleIdentity>,
    next_image_identity: u64,
    results: Vec<chronon_native_engine::SymbolsRc>,
}

struct CachedModule {
    module: ChrononSymModule,
    image_id: NativeImageId,
}

impl ChrononNativeSymbolizer {
    fn new(pid: Pid, shared_symbol_maps: SharedSymbolMaps) -> Self {
        let inner = match SymbolizerWrapper::with_shared_symbol_maps(
            pid.get() as u32,
            shared_symbol_maps,
        ) {
            Ok(symbolizer) => Some(symbolizer),
            Err(error) => {
                // Native symbols are optional during perf replay. Keep replay
                // active and leave these frames unresolved.
                tracing::warn!(target: "chronon_perf::linux", pid = pid.get(), error = %error, "native symbolizer initialization failed");
                None
            }
        };
        Self {
            inner,
            modules: FxHashMap::default(),
            image_identities: FxHashMap::default(),
            next_image_identity: 0,
            results: Vec::new(),
        }
    }
}

impl NativeSymbolizer for ChrononNativeSymbolizer {
    type Error = std::io::Error;

    fn symbolize(&mut self, mut batch: NativeBatch<'_>) -> std::result::Result<(), Self::Error> {
        let Some(inner) = self.inner.as_mut() else {
            return Ok(());
        };
        for request in batch.lookups() {
            // Give each image one identity even when it has several mappings.
            // Chronon's exact-module cache uses that identity across requests.
            if let Entry::Vacant(entry) = self.modules.entry(request.mapping_id()) {
                let identity = match self.image_identities.entry(request.image_id()) {
                    Entry::Occupied(identity) => *identity.get(),
                    Entry::Vacant(entry) => {
                        let next_identity =
                            self.next_image_identity.checked_add(1).ok_or_else(|| {
                                std::io::Error::other("native image identity space exhausted")
                            })?;
                        let identity = ExactSymModuleIdentity::new(self.next_image_identity);
                        self.next_image_identity = next_identity;
                        *entry.insert(identity)
                    }
                };
                entry.insert(CachedModule {
                    module: convert_sym_module(request.mapping(), identity),
                    image_id: request.image_id(),
                });
            }
        }
        inner.symbolize_modules_direct_into(
            batch.lookups().iter().map(|request| {
                (
                    &self.modules[&request.mapping_id()].module,
                    direct_image(request),
                    request.absolute_address(),
                )
            }),
            &mut self.results,
        );
        if self.results.len() != batch.lookups().len() {
            return Err(std::io::Error::other(
                "native symbolizer returned an incomplete batch",
            ));
        }
        for ((_, output), resolved) in batch.entries().zip(self.results.drain(..)) {
            *output = convert_symbols(resolved);
        }
        Ok(())
    }

    fn refresh(&mut self) -> std::result::Result<u64, Self::Error> {
        Ok(self
            .inner
            .as_mut()
            .map_or(0, SymbolizerWrapper::refresh_symbols))
    }

    fn retire_mapping(&mut self, module: &NativeMapping) {
        let Some(cached) = self.modules.remove(&module.mapping_id()) else {
            return;
        };
        if !self
            .modules
            .values()
            .any(|module| module.image_id == cached.image_id)
        {
            if let Some(inner) = self.inner.as_mut() {
                inner.retire_exact_module(&cached.module);
            }
            self.image_identities.remove(&cached.image_id);
        }
    }
}

fn direct_image(request: &NativeLookup) -> DirectImageSource<'_> {
    match request.image() {
        NativeImageSource::File(image) => DirectImageSource::ExactPath(image.proc_path()),
        NativeImageSource::Vdso => DirectImageSource::ProcessMemory,
    }
}

pub(super) fn native_symbolizer_factory() -> impl FnMut(Pid) -> ChrononNativeSymbolizer {
    let shared_symbol_maps = SharedSymbolMaps::new();
    move |pid| ChrononNativeSymbolizer::new(pid, shared_symbol_maps.clone())
}

fn convert_sym_module(
    module: &NativeMapping,
    identity: ExactSymModuleIdentity,
) -> ChrononSymModule {
    let image_base = module.image_base();
    ChrononSymModule::new(
        SymModule::new(
            module.normalized_path().to_path_buf(),
            module.address_range(),
            Some((image_base.avma, image_base.svma)),
            true,
            module.is_python_runtime(),
        ),
        identity,
    )
}

fn convert_symbols(symbols: chronon_native_engine::SymbolsRc) -> NativeSymbols {
    symbols
        .as_ref()
        .iter()
        .map(|symbol| convert_chronon_symbol(symbol.as_ref()))
        .collect()
}

fn convert_chronon_symbol(symbol: &ChrononNativeSymbol) -> StackpulseNativeSymbol {
    let converted =
        StackpulseNativeSymbol::new(Rc::clone(&symbol.name), Rc::clone(symbol.module_rc()))
            .with_source(StackpulseSourceLocation {
                file: symbol.file_rc().map(Rc::clone),
                line: symbol.line(),
                column: symbol.column(),
                function_start_line: symbol.function_start_line(),
                function_start_column: symbol.function_start_column(),
            })
            .with_offset(symbol.offset);
    if symbol.hidden_by_default {
        converted.hidden_by_default()
    } else {
        converted
    }
}

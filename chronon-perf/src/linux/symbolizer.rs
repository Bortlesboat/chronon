//! Native symbolizer adapter used by perf replay.

use super::*;

pub(super) struct ChrononNativeSymbolizer {
    inner: Option<SymbolizerWrapper>,
    symbols_buf: Vec<chronon_native_engine::SymbolsRc>,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ChrononNativeSymbolizerInitError {
    #[error("invalid process id {pid}")]
    InvalidProcessId { pid: i32 },
    #[error(transparent)]
    NativeEngine(#[from] chronon_native_engine::Error),
}

impl ChrononNativeSymbolizer {
    fn new(pid: i32, shared_symbol_maps: SharedSymbolMaps) -> Self {
        match Self::try_new(pid, shared_symbol_maps) {
            Ok(symbolizer) => symbolizer,
            Err(error) => {
                tracing::warn!(target: "chronon_perf::linux", pid, error = %error, "native symbolizer initialization failed");
                Self {
                    inner: None,
                    symbols_buf: Vec::new(),
                }
            }
        }
    }

    pub(super) fn try_new(
        pid: i32,
        shared_symbol_maps: SharedSymbolMaps,
    ) -> std::result::Result<Self, ChrononNativeSymbolizerInitError> {
        let pid = u32::try_from(pid)
            .map_err(|_| ChrononNativeSymbolizerInitError::InvalidProcessId { pid })?;
        Ok(Self {
            inner: Some(SymbolizerWrapper::with_shared_symbol_maps(
                pid,
                shared_symbol_maps,
            )?),
            symbols_buf: Vec::with_capacity(1),
        })
    }
}

impl NativeSymbolizer for ChrononNativeSymbolizer {
    fn set_modules(&mut self, modules: Vec<StackpulseSymModule>) {
        if let Some(inner) = self.inner.as_mut() {
            inner.set_modules(modules.into_iter().map(convert_sym_module).collect());
        }
    }

    fn symbolize_one(&mut self, addr: u64) -> StackpulseSymbolsRc {
        let Some(inner) = self.inner.as_mut() else {
            return Rc::from([]);
        };
        inner.symbolize_batch_into(&[addr], &mut self.symbols_buf);
        self.symbols_buf
            .first()
            .cloned()
            .map(convert_symbols)
            .unwrap_or_else(|| Rc::from([]))
    }
}

/// Build the per-process symbolizer factory used for one replay.
///
/// Stackpulse asks for a symbolizer per process id and never shares one across
/// processes, so every process in the tree gets its own. They all read the same
/// binaries, though, so the factory hands each one the same symbol-map cache:
/// a 40-worker tree then loads libpython's debug info once instead of 40 times.
pub(super) fn native_symbolizer_factory() -> impl FnMut(i32) -> Box<dyn NativeSymbolizer> {
    let shared_symbol_maps = SharedSymbolMaps::new();
    move |pid| {
        Box::new(ChrononNativeSymbolizer::new(
            pid,
            shared_symbol_maps.clone(),
        ))
    }
}

pub(super) fn convert_sym_module(module: StackpulseSymModule) -> ChrononSymModule {
    let is_python_runtime = is_python_runtime_module(module.is_python_runtime, &module.path);
    ChrononSymModule::new(
        module.path,
        module.avma_range,
        module.image_base.map(|base| (base.avma, base.svma)),
        module.is_executable,
        is_python_runtime,
    )
}

pub(super) fn is_python_runtime_module(reported: bool, path: &Path) -> bool {
    reported
        || path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(stackpulse::is_python_module)
}

fn convert_symbols(symbols: chronon_native_engine::SymbolsRc) -> StackpulseSymbolsRc {
    Rc::from(
        symbols
            .iter()
            .map(|symbol| convert_chronon_symbol(symbol.as_ref()))
            .collect::<Box<[_]>>(),
    )
}

fn convert_chronon_symbol(symbol: &ChrononNativeSymbol) -> stackpulse::NativeSymbol {
    stackpulse::NativeSymbol::new(
        Rc::clone(&symbol.name),
        StackpulseSourceLocation {
            file: symbol.file_rc().map(Rc::clone),
            line: symbol.line(),
            column: symbol.column(),
            function_start_line: symbol.function_start_line(),
            function_start_column: symbol.function_start_column(),
        },
        Rc::clone(symbol.module_rc()),
        symbol.offset,
        symbol.is_eval_frame,
        symbol.should_ignore,
    )
}

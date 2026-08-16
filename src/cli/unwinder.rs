//! CLI presentation around profiler-owned unwinder initialization.

use colored::Colorize;

use chronon::ThreadSelection;

pub(crate) use crate::profiler::unwinder::{AnyUnwinder, InitUnwinder, InitializedAnyUnwinder};

use super::output::{internal_subprocess_profiler_active, symbols, write_status_line};

pub(crate) fn initialize(
    unwinder: AnyUnwinder,
    selection: ThreadSelection,
) -> chronon::Result<InitializedAnyUnwinder> {
    if unwinder.has_native() {
        write_native_initialization_status();
    }
    unwinder.init(selection)
}

pub(crate) fn write_native_initialization_status() {
    if !internal_subprocess_profiler_active() {
        write_status_line(format_args!(
            "{} Initializing native profiling and warming metadata...",
            symbols::BULLET.cyan()
        ));
    }
}

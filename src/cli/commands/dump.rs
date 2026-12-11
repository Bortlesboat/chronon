//! Dump command implementation.

use std::io;
use std::path::PathBuf;

use crate::cli::output::with_buffered_stdout;
use crate::cli::CoreLibMethod;

mod json;
mod live;
mod model;
mod render;
mod target;

#[cfg(test)]
use crate::profiler::dump::{
    format_lineage, plan_descendant_dumps_with, DescendantDump, SiblingRelation,
    MAX_LINEAGE_RELATIONSHIPS,
};
#[cfg(test)]
use live::format_non_python_dump_diagnostic;
#[cfg(test)]
use model::{
    attach_syscalls, print_dump_header, DumpHeader, RenderedDump, RenderedInterpreter,
    RenderedThread,
};
#[cfg(test)]
use render::{display_filters, dump_thread_sort_key};

#[derive(Clone, Copy, Default)]
pub(crate) enum DumpFormat {
    #[default]
    Text,
    Json,
}

/// Display settings for dump command.
#[derive(Default)]
pub(crate) struct DumpDisplayOptions {
    /// Disable source code display.
    pub(crate) no_source: bool,
    /// Number of source lines to show before and after the active line.
    pub(crate) source_context: usize,
    /// Show the syscall each live Linux thread is blocked in.
    pub syscalls: bool,
    pub(crate) format: DumpFormat,
}

/// Capture and display settings for one dump command.
pub(crate) struct DumpOptions {
    pub(crate) display: DumpDisplayOptions,
    pub(crate) capture: crate::cli::CaptureOptions,
    /// Also dump every descendant process (one stack dump per process).
    pub(crate) subprocesses: bool,
}

/// Live process or Linux core file selected for a dump.
pub(crate) enum DumpTarget {
    Pid(i32),
    Core(PathBuf),
}

pub(crate) fn run(
    target: Result<DumpTarget, crate::cli::output::CliDiagnostic>,
    lib_method: &CoreLibMethod,
    opts: &DumpOptions,
) -> io::Result<()> {
    with_buffered_stdout(|out| target::dispatch_dump(out, target, lib_method, opts))
}

#[cfg(test)]
#[path = "dump_tests.rs"]
mod tests;

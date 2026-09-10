//! Rendered dump model and headers.

use std::io::{self, Write};
#[cfg(target_os = "linux")]
use std::path::Path;

use chronon::{NativeThreadId, ThreadStatus};
use colored::Colorize;

use crate::cli::output::symbols;
use crate::cli::PythonVersion;
use crate::profiler::dump::CollectedDump;

/// One thread after frame and source formatting.
pub(super) struct RenderedThread {
    pub(super) thread_id: NativeThreadId,
    pub(super) status: ThreadStatus,
    pub(super) syscall: Option<String>,
    pub(super) frames: Vec<String>,
    pub(super) incomplete_reason: Option<chronon::IncompleteFrameWalkReason>,
    /// Reason the native stack is missing, or `None` if no reason was recorded.
    pub(super) native_stack_omission: Option<chronon_unwind::DumpThreadStopIssue>,
}

/// Rendered threads grouped under their Python interpreter, when present.
pub(super) struct RenderedInterpreter {
    pub(super) interpreter_id: Option<i64>,
    pub(super) threads: Vec<RenderedThread>,
}

/// Complete display model for one process dump.
pub(super) struct RenderedDump {
    pub(super) interpreters: Vec<RenderedInterpreter>,
}

impl CollectedDump for RenderedDump {
    fn has_usable_frames(&self) -> bool {
        self.interpreters
            .iter()
            .flat_map(|interpreter| &interpreter.threads)
            .any(|thread| !thread.frames.is_empty())
    }

    fn thread_states(&self) -> impl Iterator<Item = (NativeThreadId, ThreadStatus)> + '_ {
        self.interpreters
            .iter()
            .flat_map(|interpreter| &interpreter.threads)
            .map(|thread| (thread.thread_id, thread.status))
    }
}

impl RenderedDump {
    pub(super) fn counts(&self) -> (usize, usize) {
        self.interpreters
            .iter()
            .flat_map(|interpreter| &interpreter.threads)
            .fold((0, 0), |(threads, frames), thread| {
                (threads + 1, frames + thread.frames.len())
            })
    }
}

/// Target identity printed before a rendered dump.
pub(super) struct DumpHeader<'a> {
    pub(super) source_desc: String,
    pub(super) command_line: Option<String>,
    pub(super) lineage: Option<&'a str>,
}

impl<'a> DumpHeader<'a> {
    #[cfg(target_os = "linux")]
    pub(super) fn new(source_desc: String, command_line: Option<String>) -> Self {
        Self {
            source_desc,
            command_line,
            lineage: None,
        }
    }

    pub(super) fn for_live_pid(pid: i32, lineage: Option<&'a str>) -> Self {
        Self {
            source_desc: format!("PID {pid}"),
            command_line: live_cmdline_for_pid(pid),
            lineage,
        }
    }
}

pub(super) fn trace_unwinder_initialized(header: &DumpHeader<'_>, version: PythonVersion) {
    tracing::debug!(
        target: "chronon::dump",
        source = header.source_desc,
        python_version = %version,
        "unwinder initialized"
    );
}

pub(super) fn print_dump_header(out: &mut impl Write, header: &DumpHeader<'_>) -> io::Result<()> {
    write!(
        out,
        "\n{} Stack dump for {}",
        symbols::BULLET.cyan(),
        header.source_desc.yellow().bold()
    )?;
    if let Some(lineage) = header.lineage {
        write!(out, " {}", lineage.bright_black())?;
    }
    writeln!(out)?;
    if let Some(cmdline) = header.command_line.as_deref() {
        writeln!(out, "  {} {}", "Command line:".bright_black(), cmdline)?;
    }
    Ok(())
}

fn live_cmdline_for_pid(pid: i32) -> Option<String> {
    chronon_process::command_line(pid)
}

#[cfg(target_os = "linux")]
pub(super) fn core_file_cmdline(core_path: &Path) -> Option<String> {
    match chronon_process::CoreFileProcess::command_line_from_path(core_path) {
        Ok(command_line) => command_line,
        Err(error) => {
            tracing::debug!(
                target: "chronon::dump",
                path = %core_path.display(),
                %error,
                "could not read command line from core file"
            );
            None
        }
    }
}

pub(super) fn attach_syscalls(
    rendered: &mut RenderedDump,
    syscalls: &std::collections::HashMap<NativeThreadId, String>,
) {
    for thread in rendered
        .interpreters
        .iter_mut()
        .flat_map(|interpreter| &mut interpreter.threads)
    {
        thread.syscall = syscalls.get(&thread.thread_id).cloned();
    }
}

//! Live-process and descendant dump orchestration.

use std::fmt::Display;
use std::io::{self, Write};

use colored::Colorize;

use crate::cli::output::{
    detected_unsupported_python_runtime, error_chain_summary, fatal_with, non_python_summary,
    process_missing_diagnostic, symbols, target_error_diagnostic, target_pid_diagnostic, warn_with,
    write_status_line, write_summary_line, CliDiagnostic, UnsupportedPythonRuntimeMessage,
};
use crate::cli::source::{SourceProvider, SourceSnapshot};
use crate::cli::value_render::{output_width, FormatOptions};
use crate::profiler::dump::{
    discover_descendant_dumps, dump_live_process, DescendantDiscoveryError, DumpCollectionError,
    DumpReport, DumpStacks, LiveDump, LiveDumpError,
};
use crate::subprocess_tracker::log_subprocess_warning;

use super::model::{attach_syscalls, trace_unwinder_initialized, DumpHeader, NativeThreads};
use super::render::{
    display_filters, primary_thread_id_for_pid, print_results, render_python_results,
    visible_frames, CollectNativeDump,
};
use super::{DumpFormat, DumpOptions};

#[cfg(target_os = "linux")]
fn warn_dump_issue(issue: crate::profiler::dump::SyscallIssue) {
    crate::cli::syscall::warn_dump_issue(issue);
}

#[cfg(target_os = "macos")]
fn warn_dump_issue(_issue: crate::profiler::dump::SyscallIssue) {}

/// Whether a live-process dump is the user's explicit target or a descendant
/// swept up by `--subprocesses`. The primary target fails loudly; descendants
/// are best-effort.
#[derive(Clone, Copy)]
pub(super) enum TargetRole<'a> {
    Primary,
    Subprocess(&'a str),
}

impl<'a> TargetRole<'a> {
    fn lineage(self) -> Option<&'a str> {
        match self {
            Self::Primary => None,
            Self::Subprocess(lineage) => Some(lineage),
        }
    }
}

#[derive(Clone, Copy)]
/// Result used to count one descendant dump attempt.
pub(super) enum LiveDumpOutcome {
    Dumped,
    Skipped,
    Failed,
}

#[derive(Default)]
/// Counts emitted in the descendant dump summary.
struct DescendantDumpSummary {
    dumped: usize,
    skipped: usize,
    failed: usize,
}

impl DescendantDumpSummary {
    fn record(&mut self, outcome: LiveDumpOutcome) {
        match outcome {
            LiveDumpOutcome::Dumped => self.dumped += 1,
            LiveDumpOutcome::Skipped => self.skipped += 1,
            LiveDumpOutcome::Failed => self.failed += 1,
        }
    }
}

/// Handle an expected miss: a descendant that vanished or simply isn't
/// Python. The primary target still fails with the rich diagnostic; a
/// descendant is skipped quietly (debug-logged, not warned, since this is
/// routine when sweeping a process tree). `rich` is built lazily so descendants
/// never pay to render a diagnostic they don't show.
fn skip_or_fatal(
    role: TargetRole<'_>,
    pid: i32,
    reason: &str,
    rich: impl FnOnce() -> CliDiagnostic,
) -> LiveDumpOutcome {
    match role {
        TargetRole::Primary => fatal_with(rich()),
        TargetRole::Subprocess(_) => {
            tracing::debug!(target: "chronon::dump", pid, reason, "skipping subprocess");
            LiveDumpOutcome::Skipped
        }
    }
}

/// Handle a genuine attach/probe *failure*. The primary target fails with the
/// rich diagnostic; a descendant warns through the same per-subprocess UI
/// channel as `run --subprocesses` (so the mode tag and scope stay consistent)
/// and the sweep keeps going.
fn warn_or_fatal(
    role: TargetRole<'_>,
    pid: i32,
    capture: crate::cli::CaptureOptions,
    error: &impl Display,
    rich: impl FnOnce() -> CliDiagnostic,
) -> LiveDumpOutcome {
    match role {
        TargetRole::Primary => fatal_with(rich()),
        TargetRole::Subprocess(_) => {
            log_subprocess_warning(pid, capture, error.to_string());
            LiveDumpOutcome::Failed
        }
    }
}

/// Diagnostic for a target whose stack never stabilized across the whole
/// attempt budget. Shared between live and core dumps.
fn unstable_trace_diagnostic() -> CliDiagnostic {
    CliDiagnostic::error("Chronon could not obtain a usable stack trace.")
    .fix("Retry with `--blocking` for more stable snapshots, or target a less transient moment in the process.")
}

/// Note a dump that produced frames but never a fully stable trace. Role-scoped
/// so a descendant's instability is tagged to its PID via the per-subprocess UI
/// channel rather than emitted as a bare root-level warning.
fn warn_if_unstable(
    role: TargetRole<'_>,
    pid: i32,
    capture: crate::cli::CaptureOptions,
    attempts: u32,
    found_complete: bool,
) {
    if found_complete {
        return;
    }
    match role {
        TargetRole::Primary => warn_with(
            CliDiagnostic::warning(format!(
                "Chronon did not complete every stack after {attempts} attempts."
            ))
            .fix("The dump is shown below; threads without native frames explain why they were omitted."),
        ),
        TargetRole::Subprocess(_) => log_subprocess_warning(
            pid,
            capture,
            format!("did not complete every stack after {attempts} attempts"),
        ),
    }
}

fn waiting_for_thread_stops(pid: i32, timeout: std::time::Duration) {
    write_status_line(format_args!(
        "{} PID {}: retrying pending thread stops for up to {} ms",
        symbols::BULLET.cyan(),
        pid.to_string().yellow().bold(),
        timeout.as_millis()
    ));
}

/// Write Linux runtime-search diagnostics for a failed primary Python dump.
///
/// Callers use this after Python detection, attach, or initialization fails.
/// The diagnostic function writes only when debug tracing is enabled. This is a
/// no-op on non-Linux platforms.
fn dump_python_runtime_diagnostics_for_failure(pid: i32) {
    #[cfg(target_os = "linux")]
    chronon_python_engine::runtime::dump_runtime_search_diagnostics(pid, "PyRuntime", "python");
    #[cfg(target_os = "macos")]
    {
        let _ = pid;
    }
}

fn non_python_dump_diagnostic(pid: i32) -> CliDiagnostic {
    format_non_python_dump_diagnostic(pid, detected_unsupported_python_runtime(pid))
}

pub(super) fn format_non_python_dump_diagnostic(
    pid: i32,
    unsupported: Option<UnsupportedPythonRuntimeMessage>,
) -> CliDiagnostic {
    if let Some(message) = unsupported {
        return message.into();
    }

    CliDiagnostic::error(non_python_summary(pid))
        .detail("Chronon's default dump mode reads Python frames. This target only exposes native stacks.")
        .fix("Retry with `--native` to include native frames, or `--native-only` to skip Python probing entirely.")
}

/// Dump a single live process. The [`TargetRole::Primary`] target is strict
/// (almost every miss exits via `fatal_with`) and descendants under
/// `--subprocesses` are best-effort (misses are skipped via [`skip_or_fatal`]
/// or warned about via [`warn_or_fatal`] and reported back as a
/// [`LiveDumpOutcome`]).
///
/// The one exception to the strict-primary rule: when `--subprocesses` is set
/// and the primary turns out not to be a Python process, we warn and continue
/// the sweep instead of aborting. The user explicitly asked to walk a tree, so
/// a non-Python root is acceptable as long as Python descendants exist (or we
/// can report that none do). Genuine attach failures on the primary still
/// fatal, since they usually mean we can't read the tree at all.
pub(super) fn dump_live_pid(
    out: &mut impl Write,
    pid: i32,
    opts: &DumpOptions,
    config: &chronon::UnwinderConfig,
    role: TargetRole<'_>,
) -> io::Result<LiveDumpOutcome> {
    let mut header = None;
    let mut native_collector = CollectNativeDump { opts };
    let result = dump_live_process(
        pid,
        opts.capture.stack_mode(),
        *config,
        opts.display.syscalls,
        &mut native_collector,
        &mut |event| match event {
            crate::profiler::dump::DumpLifecycleEvent::ReadyToCollect => {
                header = Some(DumpHeader::for_live_pid(pid, role.lineage()));
            }
            crate::profiler::dump::DumpLifecycleEvent::PythonVersion(version) => {
                trace_unwinder_initialized(
                    header.get_or_insert_with(|| DumpHeader::for_live_pid(pid, role.lineage())),
                    version,
                );
            }
            crate::profiler::dump::DumpLifecycleEvent::WaitingForThreadStops(timeout) => {
                waiting_for_thread_stops(pid, timeout);
            }
        },
        &mut warn_dump_issue,
    );
    match result {
        Ok(LiveDump { report, unwinder }) => {
            let header =
                header.get_or_insert_with(|| DumpHeader::for_live_pid(pid, role.lineage()));
            let outcome = finish_dump_report(out, pid, report, header, opts, role);
            drop(unwinder);
            outcome
        }
        Err(LiveDumpError::ProcessGone) => Ok(skip_or_fatal(
            role,
            pid,
            "exited before Chronon could attach",
            || process_missing_diagnostic(pid),
        )),
        Err(LiveDumpError::Inspect(error)) => {
            Ok(warn_or_fatal(role, pid, opts.capture, &error, || {
                target_pid_diagnostic(
                    format!("Chronon couldn't inspect process {pid} before dumping."),
                    &error,
                    pid,
                )
            }))
        }
        Err(LiveDumpError::NotPython) => {
            if matches!(role, TargetRole::Primary) && opts.subprocesses {
                warn_with(
                    CliDiagnostic::warning(non_python_summary(pid))
                        .detail("`--subprocesses` will sweep its descendants for Python processes.")
                        .fix("Add `--native` or `--native-only` to also dump non-Python processes in the tree."),
                );
                return Ok(LiveDumpOutcome::Skipped);
            }
            if matches!(role, TargetRole::Primary) {
                dump_python_runtime_diagnostics_for_failure(pid);
            }
            Ok(skip_or_fatal(role, pid, "not a Python process", || {
                non_python_dump_diagnostic(pid)
            }))
        }
        Err(LiveDumpError::Probe(error)) => {
            if matches!(role, TargetRole::Primary) {
                dump_python_runtime_diagnostics_for_failure(pid);
            }
            Ok(warn_or_fatal(role, pid, opts.capture, &error, || {
                target_pid_diagnostic(
                    format!("Chronon couldn't determine whether process {pid} is running Python."),
                    &error,
                    pid,
                )
            }))
        }
        Err(LiveDumpError::NativeAttach(error)) => {
            Ok(warn_or_fatal(role, pid, opts.capture, &error, || {
                target_error_diagnostic(
                    format!("Chronon couldn't attach to process {pid} for native-only dumping."),
                    &error,
                )
            }))
        }
        Err(LiveDumpError::NativeInitialize(error)) => {
            Ok(warn_or_fatal(role, pid, opts.capture, &error, || {
                target_error_diagnostic(
                    format!("Chronon attached to process {pid}, but native-only dumping could not be initialized."),
                    &error,
                )
            }))
        }
        Err(LiveDumpError::PythonAttach(error)) => {
            if matches!(role, TargetRole::Primary) {
                dump_python_runtime_diagnostics_for_failure(pid);
            }
            Ok(warn_or_fatal(role, pid, opts.capture, &error, || {
                target_pid_diagnostic(
                    format!("Chronon couldn't attach to process {pid} for dumping."),
                    &error,
                    pid,
                )
            }))
        }
        Err(LiveDumpError::PythonInitialize(error)) => {
            if matches!(role, TargetRole::Primary) {
                dump_python_runtime_diagnostics_for_failure(pid);
            }
            Ok(warn_or_fatal(role, pid, opts.capture, &error, || {
                target_pid_diagnostic(
                    format!(
                        "Chronon attached to process {pid}, but dumping could not be initialized."
                    ),
                    &error,
                    pid,
                )
            }))
        }
        Err(LiveDumpError::Collect(error)) => {
            Ok(handle_dump_collection_error(role, pid, opts, error))
        }
    }
}

/// Dump every transitive descendant of `root`, one stack dump per process.
///
/// Discovery is a single snapshot of the current process tree (a dump is
/// instantaneous, so there is nothing to poll for). Which descendants are
/// eligible follows the same rule as `run --subprocesses`: with `--native-only`
/// or `--native` every process is dumpable, otherwise only Python children are,
/// and the rest are skipped quietly.
pub(super) fn dump_descendants(
    out: &mut impl Write,
    root: i32,
    opts: &DumpOptions,
    config: &chronon::UnwinderConfig,
) -> io::Result<()> {
    let descendants = match discover_descendant_dumps(root) {
        Ok(descendants) => descendants,
        Err(DescendantDiscoveryError::ProcessTree(error)) => fatal_with(target_pid_diagnostic(
            format!("Chronon couldn't inspect subprocesses under process {root}."),
            &error,
            root,
        )),
        Err(DescendantDiscoveryError::ProfilerPid(error)) => fatal_with(
            CliDiagnostic::error(
                "Chronon couldn't identify its own process while scanning subprocesses.",
            )
            .cause(error_chain_summary(&error)),
        ),
    };

    // Dump bodies go to the (block-buffered, on a non-tty) stdout writer while
    // warnings and the summary go straight to stderr. Flush stdout before any
    // stderr emission below, whether the empty-tree summary or per-child
    // warnings, so a merged stream (`2>&1 | less`) keeps every dump ahead of
    // the line that describes it. When the primary was skipped, e.g. a
    // non-Python root under `--subprocesses`, the buffer is empty and the
    // flush is a no-op.

    out.flush()?;

    if descendants.is_empty() {
        write_summary_line(format_args!(
            "{} No subprocesses found under PID {}",
            symbols::BULLET.magenta(),
            root.to_string().yellow().bold()
        ));
        return Ok(());
    }

    let mut summary = DescendantDumpSummary::default();
    for descendant in descendants {
        let outcome = dump_live_pid(
            out,
            descendant.pid,
            opts,
            config,
            TargetRole::Subprocess(&descendant.lineage),
        )?;
        // Flush this child's frames before the next child's warning (or, on the
        // final iteration, before the summary) can reach the merged stream.

        out.flush()?;
        summary.record(outcome);
    }

    write_summary_line(format_args!(
        "{} Subprocess dump: {} dumped, {} skipped, {} failed",
        symbols::BULLET.green(),
        summary.dumped,
        summary.skipped,
        summary.failed
    ));
    Ok(())
}

pub(super) fn handle_dump_collection_error(
    role: TargetRole<'_>,
    pid: i32,
    opts: &DumpOptions,
    error: DumpCollectionError,
) -> LiveDumpOutcome {
    match error {
        DumpCollectionError::PythonVersion(error) => {
            warn_or_fatal(role, pid, opts.capture, &error, || {
                target_pid_diagnostic(
                    format!("Chronon couldn't determine the Python version for process {pid}."),
                    &error,
                    pid,
                )
            })
        }
        DumpCollectionError::Stack(error) => warn_or_fatal(role, pid, opts.capture, &error, || {
            unstable_trace_diagnostic().cause(error_chain_summary(&error))
        }),
    }
}

pub(super) fn finish_dump_report(
    out: &mut impl Write,
    pid: i32,
    report: DumpReport<NativeThreads>,
    header: &DumpHeader<'_>,
    opts: &DumpOptions,
    role: TargetRole<'_>,
) -> io::Result<LiveDumpOutcome> {
    let DumpReport {
        stacks,
        syscalls,
        attempts,
        complete,
    } = report;
    let native_only = matches!(&stacks, DumpStacks::Native(_));
    let (mut interpreters, version) = match stacks {
        DumpStacks::Python {
            interpreters,
            version,
        } => (interpreters, version),
        DumpStacks::Native(threads) => (
            vec![chronon_unwind::DumpInterpreterResult {
                // Threads without a Python interpreter share group -1.
                interpreter_id: -1,
                threads: threads.0,
            }],
            None,
        ),
    };
    tracing::debug!(
        target: "chronon::dump",
        source = header.source_desc,
        interpreters = interpreters.len(),
        threads = interpreters.iter().map(|i| i.threads.len()).sum::<usize>(),
        frames = interpreters.iter().flat_map(|i| &i.threads).map(|thread| {
            visible_frames(&thread.thread_info.stack, None, display_filters(opts)).count()
        }).sum::<usize>(),
        attempts,
        "stack trace collected"
    );
    match opts.display.format {
        DumpFormat::Json => {
            let meta = super::json::DumpMeta {
                command_line: header.command_line.as_deref(),
                pid: (pid != 0).then_some(pid),
                complete,
            };
            super::json::write_dump(
                out,
                &mut interpreters,
                meta,
                opts,
                version,
                syscalls.as_ref(),
            )?;
        }
        DumpFormat::Text => {
            let source = if native_only || opts.display.no_source {
                SourceSnapshot::default()
            } else {
                SourceProvider::for_process(pid).capture(
                    interpreters
                        .iter()
                        .flat_map(|interpreter| &interpreter.threads)
                        .flat_map(|thread| thread.thread_info.stack.iter()),
                )
            };
            let format = FormatOptions {
                width: output_width(),
                color: colored::control::SHOULD_COLORIZE.should_colorize(),
            };
            let mut rendered =
                render_python_results(&interpreters, opts, version, &source, format, !native_only);
            if let Some(syscalls) = syscalls.as_ref() {
                attach_syscalls(&mut rendered, syscalls);
            }
            print_results(out, &rendered, header, primary_thread_id_for_pid(pid))?;
        }
    }
    // Flush the frames before the instability warning (stderr) so the warning
    // follows the dump it describes on a merged stream, not precedes it.

    out.flush()?;
    warn_if_unstable(role, pid, opts.capture, attempts, complete);
    Ok(LiveDumpOutcome::Dumped)
}

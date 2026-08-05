//! Dump command implementation.

#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;

use colored::Colorize;

use chronon::FrameList;
#[cfg(target_os = "linux")]
use chronon::UnwinderConfig;
#[cfg(target_os = "linux")]
use chronon::{CoreFileUnwinder, PythonUnwinder, RemoteUnwinder};
use chronon::{NativeThreadId, ProfilingMode, ThreadSelection, ThreadStatus};
use chronon_unwind::ActivityRank;

use crate::cli::formatter::{DisplayFilters, FrameFormatter};
#[cfg(target_os = "linux")]
use crate::cli::native_unwinder::CoreNativeOnlyUnwinder;
use crate::cli::output::target_error_diagnostic;
use crate::cli::output::{
    detected_unsupported_python_runtime, error_chain_summary, fatal_with, non_python_summary,
    print_no_frames, print_thread_header, process_missing_diagnostic, symbols,
    target_pid_diagnostic, warn_with, with_buffered_stdout, write_summary_line, CliDiagnostic,
    UnsupportedPythonRuntimeMessage,
};
use crate::cli::source::SourceProvider;
use crate::cli::unwinder::AnyUnwinder;
use crate::cli::unwinder::InitUnwinder;
use crate::cli::CoreLibMethod;
use crate::cli::PythonVersion;
use crate::subprocess_tracker::log_subprocess_warning;
use chronon_process::children::ProcessTree;
use chronon_process::state::{process_liveness, ProcessLiveness};
use chronon_process::Pid;
use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::collections::HashSet;
use std::fmt::{Display, Write as _};
use std::io::{self, Write};

const DUMP_MAX_ITERATIONS: u32 = 1024;
const MAX_LINEAGE_RELATIONSHIPS: usize = 4;

fn dump_native_only_live(
    out: &mut impl Write,
    pid: i32,
    config: chronon::UnwinderConfig,
    opts: &DumpOptions,
    role: TargetRole<'_>,
) -> io::Result<LiveDumpOutcome> {
    let unwinder = match AnyUnwinder::create_native_only(pid, config) {
        Ok(unwinder) => unwinder,
        Err(err) => {
            return Ok(warn_or_fatal(role, pid, opts.capture, &err, || {
                target_error_diagnostic(
                    format!("Chronon couldn't attach to process {pid} for native-only dumping."),
                    &err,
                )
            }))
        }
    };
    let mut unwinder = match unwinder.init(ThreadSelection::AllThreads) {
        Ok(unwinder) => unwinder,
        Err(err) => {
            return Ok(warn_or_fatal(role, pid, opts.capture, &err, || {
                target_error_diagnostic(
                    format!(
                        "Chronon attached to process {pid}, but native-only dumping could not be initialized."
                    ),
                    &err,
                )
            }))
        }
    };
    let header = DumpHeader::for_live_pid(pid, role.lineage());
    run_dump_native_only(out, &mut unwinder, &header, opts, role)
}

#[cfg(target_os = "linux")]
type InitializedCoreFileNativeUnwinder = RemoteUnwinder<
    chronon_process::Process,
    chronon_unwind::CoreFileCapture<chronon_process::Process>,
    chronon_unwind::Initialized,
>;

#[cfg(target_os = "linux")]
fn try_create_python_aware_core_native_unwinder(
    core_path: &Path,
    lib_method: chronon::LibDiscoveryMethod,
    config: UnwinderConfig,
) -> chronon::Result<InitializedCoreFileNativeUnwinder> {
    let unwinder = CoreFileUnwinder::from_core_file_with_config(core_path, lib_method, config)?;
    unwinder.init(ThreadSelection::AllThreads)
}

#[cfg(target_os = "linux")]
fn create_core_native_unwinder(
    core_path: &Path,
    lib_method: chronon::LibDiscoveryMethod,
    native_config: chronon::NativeUnwindConfig,
) -> CoreNativeOnlyUnwinder {
    CoreNativeOnlyUnwinder::from_core_file(core_path, lib_method, native_config, false)
        .unwrap_or_else(|e| {
            fatal_with(
                CliDiagnostic::error(format!(
                    "Chronon couldn't open core file `{}` for native-only analysis.",
                    core_path.display()
                ))
                .cause(error_chain_summary(&e))
                .fix("Check that the core-file path is correct and readable, and that any companion binaries are still available."),
            )
        })
}

#[cfg(target_os = "linux")]
fn run_core_native_only_dump(
    out: &mut impl Write,
    core_path: &Path,
    lib_method: chronon::LibDiscoveryMethod,
    config: UnwinderConfig,
    header: &DumpHeader<'_>,
    opts: &DumpOptions,
) -> io::Result<()> {
    let mut native_config = config;
    native_config.native.enabled = true;

    match try_create_python_aware_core_native_unwinder(core_path, lib_method, native_config) {
        Ok(mut unwinder) => {
            run_dump_native_only(out, &mut unwinder, header, opts, TargetRole::Primary).map(|_| ())
        }
        Err(err) => {
            if !err.is_not_python() {
                warn_with(
                    CliDiagnostic::warning(
                        "Python-aware core unwinding failed, so Chronon will fall back to pure native core unwinding.",
                    )
                    .cause(error_chain_summary(&err)),
                );
            }

            let mut unwinder = create_core_native_unwinder(core_path, lib_method, config.native);
            run_dump_native_only(out, &mut unwinder, header, opts, TargetRole::Primary).map(|_| ())
        }
    }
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
}

pub(crate) struct DumpOptions {
    pub(crate) display: DumpDisplayOptions,
    pub(crate) capture: crate::cli::CaptureOptions,
    /// Also dump every descendant process (one stack dump per process).
    pub(crate) subprocesses: bool,
}

pub(crate) enum DumpTarget {
    Pid(i32),
    Core(PathBuf),
    Missing,
    Conflicting,
}

/// Whether a live-process dump is the user's explicit target or a descendant
/// swept up by `--subprocesses`. The primary target fails loudly; descendants
/// are best-effort.
#[derive(Clone, Copy)]
enum TargetRole<'a> {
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

/// Result of dumping one live process under `--subprocesses`. The primary
/// target yields `Dumped` or, under `--subprocesses` for a non-Python root,
/// `Skipped` (see [`dump_live_pid`] for the exception). Every other primary
/// miss exits via `fatal_with`.
enum LiveDumpOutcome {
    Dumped,
    Skipped,
    Failed,
}

/// Handle an *expected* miss — a descendant that vanished or simply isn't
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

struct RenderedThread {
    thread_id: NativeThreadId,
    status: ThreadStatus,
    syscall: Option<String>,
    frames: Vec<String>,
    incomplete_reason: Option<chronon::IncompleteFrameWalkReason>,
}

struct RenderedInterpreter {
    interpreter_id: Option<i64>,
    threads: Vec<RenderedThread>,
}

struct RenderedDump {
    interpreters: Vec<RenderedInterpreter>,
}

trait CollectedDump {
    fn has_frames(&self) -> bool;
    #[cfg(target_os = "linux")]
    fn thread_states(&self) -> impl Iterator<Item = (NativeThreadId, ThreadStatus)> + '_;
}

impl CollectedDump for Vec<chronon::InterpreterResult> {
    fn has_frames(&self) -> bool {
        self.iter().any(|interpreter| {
            interpreter
                .threads
                .iter()
                .any(|thread| !thread.stack.is_empty())
        })
    }

    #[cfg(target_os = "linux")]
    fn thread_states(&self) -> impl Iterator<Item = (NativeThreadId, ThreadStatus)> + '_ {
        self.iter()
            .flat_map(|interpreter| &interpreter.threads)
            .map(|thread| (thread.thread_id, thread.status))
    }
}

impl CollectedDump for RenderedDump {
    fn has_frames(&self) -> bool {
        self.interpreters
            .iter()
            .flat_map(|interpreter| &interpreter.threads)
            .any(|thread| !thread.frames.is_empty())
    }

    #[cfg(target_os = "linux")]
    fn thread_states(&self) -> impl Iterator<Item = (NativeThreadId, ThreadStatus)> + '_ {
        self.interpreters
            .iter()
            .flat_map(|interpreter| &interpreter.threads)
            .map(|thread| (thread.thread_id, thread.status))
    }
}

impl RenderedDump {
    fn counts(&self) -> (usize, usize) {
        self.interpreters
            .iter()
            .flat_map(|interpreter| &interpreter.threads)
            .fold((0, 0), |(threads, frames), thread| {
                (threads + 1, frames + thread.frames.len())
            })
    }
}

fn display_filters(opts: &DumpOptions) -> DisplayFilters {
    DisplayFilters::new(
        opts.capture.filters_python_runtime(),
        opts.capture.hide_importlib(),
    )
}

fn build_frame_formatter<'a>(
    opts: &DumpOptions,
    source_provider: &'a mut SourceProvider,
    python_version: Option<PythonVersion>,
) -> FrameFormatter<'a> {
    let mut formatter = FrameFormatter::new()
        .with_opcodes(opts.capture.opcodes())
        .with_source_context(opts.display.source_context);
    if let Some(version) = python_version {
        formatter = formatter.with_python_version(version);
    }
    if opts.display.no_source {
        formatter
    } else {
        formatter.with_source(source_provider)
    }
}

/// Retry stack collection until it yields a complete trace or the attempt
/// budget runs out. Pure: it makes no fatal/UI decision, so the caller can
/// react per [`TargetRole`] (the primary target fails, a descendant warns and
/// keeps the sweep going). Returns the most recent trace, the attempt count,
/// and whether a fully stable trace was reached.
///
/// The outcome tracks the *final* attempt, not "any attempt ever": each error
/// clears the retained trace, so `Err` is returned whenever the last attempt
/// failed (a now-stale earlier partial trace is never shown). This preserves
/// the original single-pid behavior, which fataled when the final poll errored.
fn run_with_retries<T, E>(
    mut attempt_dump: impl FnMut() -> std::result::Result<T, E>,
    is_complete: impl Fn(&T) -> bool,
) -> std::result::Result<(T, u32, bool), E>
where
    E: Display,
{
    enum Attempt<T, E> {
        Value(T),
        Error(E),
    }

    let mut last_attempt = attempt_dump().map_or_else(Attempt::Error, Attempt::Value);
    let mut found_complete = false;
    let mut attempts_taken = 1u32;

    for _ in 1..DUMP_MAX_ITERATIONS {
        if let Attempt::Value(value) = &last_attempt {
            found_complete = is_complete(value);
            if found_complete {
                break;
            }
        }
        attempts_taken += 1;
        match attempt_dump() {
            Ok(value) => {
                last_attempt = Attempt::Value(value);
            }
            Err(e) => {
                tracing::trace!(
                    target: "chronon::dump",
                    attempt = attempts_taken,
                    error = %e,
                    "dump attempt incomplete, retrying"
                );
                // Drop any earlier partial trace: the most recent attempt
                // failed, so there is no current snapshot to show.
                last_attempt = Attempt::Error(e);
            }
        }
    }

    match last_attempt {
        Attempt::Value(value) => {
            let complete = found_complete || is_complete(&value);
            Ok((value, attempts_taken, complete))
        }
        Attempt::Error(error) => Err(error),
    }
}

/// Diagnostic for a target whose stack never stabilized across the whole
/// attempt budget. Shared between live and core dumps.
fn unstable_trace_diagnostic() -> CliDiagnostic {
    CliDiagnostic::error(format!(
        "Chronon could not obtain a stable stack trace after {DUMP_MAX_ITERATIONS} attempts."
    ))
    .fix("Retry with `--blocking` for more stable snapshots, or target a less transient moment in the process.")
}

/// Note a dump that produced frames but never a fully stable trace. Role-scoped
/// so a descendant's instability is tagged to its PID via the per-subprocess UI
/// channel rather than emitted as a bare root-level warning.
fn warn_if_unstable(
    role: TargetRole<'_>,
    pid: i32,
    capture: crate::cli::CaptureOptions,
    found_complete: bool,
) {
    if found_complete {
        return;
    }
    match role {
        TargetRole::Primary => warn_with(
            CliDiagnostic::warning(format!(
                "Chronon did not find a fully stable stack trace after {DUMP_MAX_ITERATIONS} attempts."
            ))
            .fix("The dump will still be shown, but `--blocking` may produce more consistent frames."),
        ),
        TargetRole::Subprocess(_) => log_subprocess_warning(
            pid,
            capture,
            format!("did not reach a fully stable stack trace after {DUMP_MAX_ITERATIONS} attempts"),
        ),
    }
}

/// Fire the `chronon::runtime::search` ELF + /proc/PID/maps diagnostics on
/// every dump-path failure. The diagnostic function self-gates on
/// `tracing::enabled!(... DEBUG)`, so this is a no-op unless the user opted
/// into `RUST_LOG=debug`. Once they have, give them everything we know
/// regardless of the failure flavor: even on permission denials and
/// vanished processes, the maps/cmdline/ELF data is independent of attach
/// success and tells the user *which* libpython was loaded and what the
/// target's identity is.
///
/// On non-Linux platforms the diagnostics function is absent, so this is a
/// no-op build there.
fn dump_python_runtime_diagnostics_for_failure(pid: i32) {
    #[cfg(target_os = "linux")]
    chronon_python_engine::runtime::dump_runtime_search_diagnostics(pid, "PyRuntime", "python");
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
    }
}

fn non_python_dump_diagnostic(pid: i32) -> CliDiagnostic {
    format_non_python_dump_diagnostic(pid, detected_unsupported_python_runtime(pid))
}

fn format_non_python_dump_diagnostic(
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

struct DumpHeader<'a> {
    source_desc: String,
    command_line: Option<String>,
    lineage: Option<&'a str>,
}

impl<'a> DumpHeader<'a> {
    #[cfg(target_os = "linux")]
    fn new(source_desc: String, command_line: Option<String>) -> Self {
        Self {
            source_desc,
            command_line,
            lineage: None,
        }
    }

    fn for_live_pid(pid: i32, lineage: Option<&'a str>) -> Self {
        Self {
            source_desc: format!("PID {pid}"),
            command_line: live_cmdline_for_pid(pid),
            lineage,
        }
    }
}

fn print_dump_header(out: &mut impl Write, header: &DumpHeader<'_>) -> io::Result<()> {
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
fn core_file_cmdline(core_path: &Path) -> Option<String> {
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

pub(crate) fn run(
    target: DumpTarget,
    lib_method: &CoreLibMethod,
    opts: &DumpOptions,
) -> io::Result<()> {
    with_buffered_stdout(|out| dispatch_dump(out, target, lib_method, opts))
}

fn dispatch_dump(
    out: &mut impl Write,
    target: DumpTarget,
    lib_method: &CoreLibMethod,
    opts: &DumpOptions,
) -> io::Result<()> {
    #[cfg(not(target_os = "linux"))]
    let _ = lib_method;
    let config = opts.capture.to_unwinder_config(ProfilingMode::All);

    match target {
        DumpTarget::Pid(pid) => {
            dump_live_pid(out, pid, opts, &config, TargetRole::Primary)?;
            if opts.subprocesses {
                dump_descendants(out, pid, opts, &config)?;
            }
            Ok(())
        }
        DumpTarget::Core(core_path) => {
            tracing::debug!(
                target: "chronon::dump",
                core = %core_path.display(),
                native = opts.capture.native(),
                native_only = opts.capture.native_only(),
                "core file dump requested"
            );
            writeln!(
                out,
                "{} Opening core file: {}",
                symbols::BULLET.cyan(),
                core_path.display().to_string().yellow().bold()
            )?;

            #[cfg(target_os = "linux")]
            {
                use chronon::LibDiscoveryMethod;

                let method = match lib_method {
                    CoreLibMethod::Auto => LibDiscoveryMethod::Auto,
                    CoreLibMethod::Rendezvous => LibDiscoveryMethod::Rendezvous,
                    CoreLibMethod::NtFile => LibDiscoveryMethod::NtFile,
                };

                let header = DumpHeader::new(
                    format!("core file {}", core_path.display()),
                    core_file_cmdline(&core_path),
                );

                if opts.capture.native_only() {
                    return run_core_native_only_dump(
                        out, &core_path, method, config, &header, opts,
                    );
                }

                if opts.capture.native() {
                    let mut unwinder =
                        try_create_python_aware_core_native_unwinder(&core_path, method, config)
                            .unwrap_or_else(|e| {
                                fatal_with(
                                    CliDiagnostic::error(format!(
                                        "Chronon couldn't open core file `{}` for hybrid analysis.",
                                        core_path.display()
                                    ))
                                    .cause(error_chain_summary(&e))
                                    .fix("Check that the core file and matching binaries are present and readable."),
                                )
                            });
                    run_dump(out, &mut unwinder, &header, opts, TargetRole::Primary).map(|_| ())
                } else {
                    let unwinder =
                        PythonUnwinder::from_core_file_with_config(&core_path, method, config)
                            .unwrap_or_else(|e| {
                                fatal_with(
                                    CliDiagnostic::error(format!(
                                        "Chronon couldn't open core file `{}`.",
                                        core_path.display()
                                    ))
                                    .cause(error_chain_summary(&e))
                                    .fix("Check that the core-file path is correct and readable."),
                                )
                            });
                    let mut unwinder = unwinder
                        .init(ThreadSelection::AllThreads)
                        .unwrap_or_else(|e| {
                            let diagnostic = CliDiagnostic::error(format!(
                                "Chronon opened core file `{}`, but analysis could not be initialized.",
                                core_path.display()
                            ))
                            .cause(error_chain_summary(&e))
                            .fix("Make sure the core file matches the target binaries and Python runtime.");
                            fatal_with(diagnostic)
                        });
                    run_dump(out, &mut unwinder, &header, opts, TargetRole::Primary).map(|_| ())
                }
            }

            #[cfg(not(target_os = "linux"))]
            {
                fatal_with(
                    CliDiagnostic::error("Core-file analysis is only supported on Linux.")
                        .fix("Use `chronon dump --pid <PID>` on this platform, or analyze the core file on Linux."),
                );
            }
        }
        DumpTarget::Missing => {
            fatal_with(
                CliDiagnostic::error("`chronon dump` needs a target to inspect.")
                    .detail("You did not provide a PID or core file.")
                    .fix("Pass `chronon dump [--pid] <PID>` for a live process, or `--core <PATH>` for a Linux core file."),
            );
        }
        DumpTarget::Conflicting => {
            fatal_with(
                CliDiagnostic::error("`chronon dump` received conflicting targets.")
                    .detail("A live PID and a core file were both provided.")
                    .fix("Pass either a PID or `--core <PATH>`, but not both."),
            );
        }
    }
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
fn dump_live_pid(
    out: &mut impl Write,
    p: i32,
    opts: &DumpOptions,
    config: &chronon::UnwinderConfig,
    role: TargetRole<'_>,
) -> io::Result<LiveDumpOutcome> {
    match process_liveness(Pid::from_raw(p)) {
        Ok(ProcessLiveness::Alive) => {}
        Ok(ProcessLiveness::Gone) => {
            return Ok(skip_or_fatal(
                role,
                p,
                "exited before Chronon could attach",
                || process_missing_diagnostic(p),
            ));
        }
        Err(error) => {
            return Ok(warn_or_fatal(role, p, opts.capture, &error, || {
                target_pid_diagnostic(
                    format!("Chronon couldn't inspect process {p} before dumping."),
                    &error,
                    p,
                )
            }));
        }
    }

    tracing::debug!(
        target: "chronon::dump",
        pid = p,
        native = opts.capture.native(),
        native_only = opts.capture.native_only(),
        "live process dump requested"
    );

    if opts.capture.native_only() {
        return dump_native_only_live(out, p, *config, opts, role);
    }

    tracing::debug!(target: "chronon::dump", pid = p, "probing for Python runtime");
    match chronon::is_python_process_with_options(p, config.attach) {
        Ok(true) => {
            tracing::debug!(
                target: "chronon::dump",
                pid = p,
                "target confirmed as Python process"
            );
        }
        Ok(false) => {
            if opts.capture.native() {
                return dump_native_only_live(out, p, *config, opts, role);
            }
            if matches!(role, TargetRole::Primary) && opts.subprocesses {
                warn_with(
                    CliDiagnostic::warning(non_python_summary(p))
                        .detail("`--subprocesses` will sweep its descendants for Python processes.")
                        .fix("Add `--native` or `--native-only` to also dump non-Python processes in the tree."),
                );
                return Ok(LiveDumpOutcome::Skipped);
            }
            if matches!(role, TargetRole::Primary) {
                dump_python_runtime_diagnostics_for_failure(p);
            }
            return Ok(skip_or_fatal(role, p, "not a Python process", || {
                non_python_dump_diagnostic(p)
            }));
        }
        Err(err) => {
            if matches!(role, TargetRole::Primary) {
                dump_python_runtime_diagnostics_for_failure(p);
            }
            return Ok(warn_or_fatal(role, p, opts.capture, &err, || {
                target_pid_diagnostic(
                    format!("Chronon couldn't determine whether process {p} is running Python."),
                    &err,
                    p,
                )
            }));
        }
    }

    tracing::debug!(
        target: "chronon::dump",
        pid = p,
        native = opts.capture.native(),
        "attaching to process for dump"
    );
    let unwinder = match AnyUnwinder::create(p, *config) {
        Ok(unwinder) => unwinder,
        Err(err) => {
            if matches!(role, TargetRole::Primary) {
                dump_python_runtime_diagnostics_for_failure(p);
            }
            return Ok(warn_or_fatal(role, p, opts.capture, &err, || {
                target_pid_diagnostic(
                    format!("Chronon couldn't attach to process {p} for dumping."),
                    &err,
                    p,
                )
            }));
        }
    };
    tracing::debug!(
        target: "chronon::dump",
        pid = p,
        "process attached, initializing unwinder"
    );
    let mut unwinder = match unwinder.init(ThreadSelection::AllThreads) {
        Ok(unwinder) => unwinder,
        Err(err) => {
            if matches!(role, TargetRole::Primary) {
                dump_python_runtime_diagnostics_for_failure(p);
            }
            return Ok(warn_or_fatal(role, p, opts.capture, &err, || {
                target_pid_diagnostic(
                    format!(
                        "Chronon attached to process {p}, but dumping could not be initialized."
                    ),
                    &err,
                    p,
                )
            }));
        }
    };
    let header = DumpHeader::for_live_pid(p, role.lineage());
    run_dump(out, &mut unwinder, &header, opts, role)
}

#[derive(Debug, Eq, PartialEq)]
struct DescendantDump {
    pid: i32,
    lineage: String,
}

#[derive(Clone, Copy)]
struct SiblingRelation {
    index: usize,
    count: usize,
    parent_pid: i32,
}

fn write_relation(output: &mut String, relation: SiblingRelation) {
    write!(
        output,
        "{}/{} of {}",
        relation.index, relation.count, relation.parent_pid
    )
    .expect("writing to a String cannot fail");
}

fn format_lineage(lineage: &[SiblingRelation]) -> String {
    let mut output = String::from("(child ");
    if lineage.len() > MAX_LINEAGE_RELATIONSHIPS {
        write_relation(&mut output, lineage[lineage.len() - 1]);
        output.push_str("; ");
        write_relation(&mut output, lineage[lineage.len() - 2]);
        output.push_str("; …; ");
        write_relation(&mut output, lineage[0]);
    } else {
        for (index, &relation) in lineage.iter().rev().enumerate() {
            if index > 0 {
                output.push_str("; ");
            }
            write_relation(&mut output, relation);
        }
    }
    output.push(')');
    output
}

fn plan_descendant_dumps(process_tree: &ProcessTree) -> Vec<DescendantDump> {
    plan_descendant_dumps_with(process_tree.root().as_raw(), |parent| {
        process_tree.children(parent)
    })
}

fn plan_descendant_dumps_with<'a>(
    root: i32,
    children_of: impl Fn(Pid) -> &'a [Pid],
) -> Vec<DescendantDump> {
    struct Frame<'a> {
        parent: Pid,
        children: &'a [Pid],
        next_child: usize,
    }

    let mut dumps = Vec::new();
    let mut lineage = Vec::new();
    let root = Pid::from_raw(root);
    let mut pending = vec![Frame {
        parent: root,
        children: children_of(root),
        next_child: 0,
    }];

    while let Some(mut frame) = pending.pop() {
        lineage.truncate(pending.len());
        let Some(&child) = frame.children.get(frame.next_child) else {
            continue;
        };

        lineage.push(SiblingRelation {
            index: frame.next_child + 1,
            count: frame.children.len(),
            parent_pid: frame.parent.as_raw(),
        });
        frame.next_child += 1;
        pending.push(frame);

        dumps.push(DescendantDump {
            pid: child.as_raw(),
            lineage: format_lineage(&lineage),
        });
        pending.push(Frame {
            parent: child,
            children: children_of(child),
            next_child: 0,
        });
    }

    dumps
}

/// Dump every transitive descendant of `root`, one stack dump per process.
///
/// Discovery is a single snapshot of the current process tree (a dump is
/// instantaneous, so there is nothing to poll for). Which descendants are
/// eligible follows the same rule as `run --subprocesses`: with `--native-only`
/// or `--native` every process is dumpable, otherwise only Python children are,
/// and the rest are skipped quietly.
fn dump_descendants(
    out: &mut impl Write,
    root: i32,
    opts: &DumpOptions,
    config: &chronon::UnwinderConfig,
) -> io::Result<()> {
    let process_tree = match chronon_process::children::discover_process_tree(Pid::from_raw(root)) {
        Ok(process_tree) => process_tree,
        Err(error) => fatal_with(target_pid_diagnostic(
            format!("Chronon couldn't inspect subprocesses under process {root}."),
            &error,
            root,
        )),
    };
    let mut descendants = plan_descendant_dumps(&process_tree);
    // Never dump Chronon itself: when the target is an ancestor of this process,
    // discovery includes our own PID and we'd try to attach to ourselves.
    let self_pid =
        chronon_process::process_id_from_u32(std::process::id()).unwrap_or_else(|error| {
            fatal_with(
                CliDiagnostic::error(
                    "Chronon couldn't identify its own process while scanning subprocesses.",
                )
                .cause(error_chain_summary(&error)),
            )
        });
    descendants.retain(|descendant| descendant.pid != self_pid);

    // Dump bodies go to the (block-buffered, on a non-tty) stdout writer while
    // warnings and the summary go straight to stderr. Flush stdout before any
    // stderr emission below — whether the empty-tree summary or per-child
    // warnings — so a merged stream (`2>&1 | less`) keeps every dump ahead of
    // the line that describes it. (When the primary was skipped — e.g. a
    // non-Python root under `--subprocesses` — the buffer is empty and the
    // flush is a no-op.)
    out.flush()?;

    if descendants.is_empty() {
        write_summary_line(format_args!(
            "{} No subprocesses found under PID {}",
            symbols::BULLET.magenta(),
            root.to_string().yellow().bold()
        ));
        return Ok(());
    }

    let mut dumped = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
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
        match outcome {
            LiveDumpOutcome::Dumped => dumped += 1,
            LiveDumpOutcome::Skipped => skipped += 1,
            LiveDumpOutcome::Failed => failed += 1,
        }
    }

    write_summary_line(format_args!(
        "{} Subprocess dump: {} dumped, {} skipped, {} failed",
        symbols::BULLET.green(),
        dumped,
        skipped,
        failed
    ));
    Ok(())
}

fn run_dump<U: InitUnwinder>(
    out: &mut impl Write,
    unwinder: &mut U,
    header: &DumpHeader<'_>,
    opts: &DumpOptions,
    role: TargetRole<'_>,
) -> io::Result<LiveDumpOutcome> {
    let v = match unwinder.python_version() {
        Ok(version) => version,
        Err(error) => {
            let pid = unwinder.pid();
            return Ok(warn_or_fatal(role, pid, opts.capture, &error, || {
                target_pid_diagnostic(
                    format!("Chronon couldn't determine the Python version for process {pid}."),
                    &error,
                    pid,
                )
            }));
        }
    };
    let python_version = if v.major > 0 {
        tracing::debug!(
            target: "chronon::dump",
            source = header.source_desc,
            python_version = %v,
            "unwinder initialized"
        );
        Some(v)
    } else {
        None
    };
    run_dump_driver(
        out,
        unwinder,
        header,
        opts,
        role,
        |unwinder| unwinder.get_stack_trace(),
        |result| render_python_results(result, opts, python_version),
    )
}

fn run_dump_native_only<U: InitUnwinder>(
    out: &mut impl Write,
    unwinder: &mut U,
    header: &DumpHeader<'_>,
    opts: &DumpOptions,
    role: TargetRole<'_>,
) -> io::Result<LiveDumpOutcome> {
    run_dump_driver(
        out,
        unwinder,
        header,
        opts,
        role,
        |unwinder| collect_native_only_threads(unwinder, opts),
        std::convert::identity,
    )
}

fn run_dump_driver<U, T>(
    out: &mut impl Write,
    unwinder: &mut U,
    header: &DumpHeader<'_>,
    opts: &DumpOptions,
    role: TargetRole<'_>,
    mut collect: impl FnMut(&mut U) -> chronon::Result<T>,
    render: impl FnOnce(T) -> RenderedDump,
) -> io::Result<LiveDumpOutcome>
where
    U: InitUnwinder,
    T: CollectedDump,
{
    let (result, attempts, complete) =
        match run_with_retries(|| collect(unwinder), CollectedDump::has_frames) {
            Ok(collected) => collected,
            Err(err) => {
                return Ok(warn_or_fatal(
                    role,
                    unwinder.pid(),
                    opts.capture,
                    &err,
                    || unstable_trace_diagnostic().cause(error_chain_summary(&err)),
                ))
            }
        };
    let syscalls = opts
        .display
        .syscalls
        .then(|| capture_syscalls(unwinder.pid(), &result));
    let mut rendered = render(result);
    if let Some(syscalls) = syscalls.as_ref() {
        attach_syscalls(&mut rendered, syscalls);
    }
    let (thread_count, frame_count) = rendered.counts();
    tracing::debug!(
        target: "chronon::dump",
        source = header.source_desc,
        interpreters = rendered.interpreters.len(),
        threads = thread_count,
        frames = frame_count,
        attempts,
        "stack trace collected"
    );
    let pid = unwinder.pid();
    print_results(out, &rendered, header, primary_thread_id_for_pid(pid))?;
    // Flush the frames before the instability warning (stderr) so the warning
    // follows the dump it describes on a merged stream, not precedes it.
    out.flush()?;
    warn_if_unstable(role, unwinder.pid(), opts.capture, complete);
    Ok(LiveDumpOutcome::Dumped)
}

#[cfg(target_os = "linux")]
fn capture_syscalls(pid: i32, result: &impl CollectedDump) -> HashMap<NativeThreadId, String> {
    let Some(inspector) = crate::cli::syscall::Inspector::for_snapshot(pid) else {
        return HashMap::new();
    };

    let mut syscalls = HashMap::new();
    let mut seen = HashSet::new();
    for (thread_id, status) in result.thread_states() {
        if seen.insert(thread_id) {
            if let Some(syscall) = inspector.describe_blocked_or_warn(thread_id, status) {
                syscalls.insert(thread_id, syscall);
            }
        }
    }
    syscalls
}

#[cfg(not(target_os = "linux"))]
fn capture_syscalls(_pid: i32, _result: &impl CollectedDump) -> HashMap<NativeThreadId, String> {
    HashMap::new()
}

fn attach_syscalls(rendered: &mut RenderedDump, syscalls: &HashMap<NativeThreadId, String>) {
    for thread in rendered
        .interpreters
        .iter_mut()
        .flat_map(|interpreter| &mut interpreter.threads)
    {
        thread.syscall = syscalls.get(&thread.thread_id).cloned();
    }
}

fn collect_native_only_threads<U: InitUnwinder>(
    unwinder: &mut U,
    opts: &DumpOptions,
) -> chronon::Result<RenderedDump> {
    let mut source_provider = SourceProvider::new();
    let filters = display_filters(opts).for_native_only();
    let mut formatter = build_frame_formatter(opts, &mut source_provider, None);
    let mut threads = Vec::new();

    unwinder.for_each_thread_sample(|sample| {
        threads.push(RenderedThread {
            thread_id: sample.thread_id,
            status: sample.status,
            syscall: None,
            frames: render_native_only_stack(&mut formatter, sample.frames, filters),
            incomplete_reason: sample.incomplete_reason.copied(),
        });
        Ok(())
    })?;

    Ok(RenderedDump {
        interpreters: vec![RenderedInterpreter {
            interpreter_id: None,
            threads,
        }],
    })
}

fn render_native_only_stack(
    formatter: &mut FrameFormatter<'_>,
    stack: &FrameList,
    filters: DisplayFilters,
) -> Vec<String> {
    let mut rendered = Vec::with_capacity(stack.len());
    for frame in stack
        .iter_all()
        .filter(|frame| frame.is_native())
        .filter(|frame| !FrameFormatter::should_skip_frame_ref_with_filter(frame, filters))
    {
        rendered.push(formatter.format_frame_ref(rendered.len(), &frame));
    }
    rendered
}

fn render_python_results(
    result: Vec<chronon::InterpreterResult>,
    opts: &DumpOptions,
    python_version: Option<PythonVersion>,
) -> RenderedDump {
    let filters = display_filters(opts);
    let mut source_provider = SourceProvider::new();
    let mut formatter = build_frame_formatter(opts, &mut source_provider, python_version);
    let interpreters = result
        .into_iter()
        .map(|interpreter| RenderedInterpreter {
            interpreter_id: Some(interpreter.interpreter_id),
            threads: interpreter
                .threads
                .into_iter()
                .map(|thread| {
                    let frames = render_python_stack(
                        &mut formatter,
                        &thread.stack,
                        thread.python_frame_locals.as_deref(),
                        filters,
                        opts.capture.locals_mode().is_some(),
                        opts.capture.locals_mode() == Some(chronon::LocalRenderMode::Verbose),
                    );
                    RenderedThread {
                        thread_id: thread.thread_id,
                        status: thread.status,
                        syscall: None,
                        frames,
                        incomplete_reason: thread.incomplete_reason,
                    }
                })
                .collect(),
        })
        .collect();

    RenderedDump { interpreters }
}

fn render_python_stack(
    formatter: &mut FrameFormatter<'_>,
    stack: &FrameList,
    all_python_locals: Option<&[chronon_unwind::FrameLocals]>,
    filters: DisplayFilters,
    show_locals: bool,
    locals_no_truncate: bool,
) -> Vec<String> {
    let visible_frame_count = stack
        .iter_all()
        .filter(|frame| !FrameFormatter::should_skip_frame_ref_with_filter(frame, filters))
        .count();
    let mut rendered = Vec::with_capacity(visible_frame_count);
    let mut python_locals_index = 0usize;

    // python_locals_index advances for every non-synthetic Python frame even
    // when --hide-importlib is about to skip it, because locals are paired 1:1
    // with non-synthetic Python frames regardless of display filters.
    for frame in stack.iter_all() {
        let mut locals_for_frame = None;
        if let Some(py_frame) = frame.as_python() {
            if !py_frame.is_synthetic() {
                locals_for_frame =
                    all_python_locals.and_then(|locals| locals.get(python_locals_index));
                python_locals_index += 1;
            }
        }

        if FrameFormatter::should_skip_frame_ref_with_filter(&frame, filters) {
            continue;
        }

        let rendered_frame = formatter.format_frame_ref_detailed(rendered.len(), &frame);
        let mut block = rendered_frame.text().to_owned();
        if show_locals {
            if let Some(frame_locals) = locals_for_frame {
                let local_lines = super::dump_locals::format_frame_locals(
                    frame_locals,
                    rendered.len() + 1 == visible_frame_count,
                    locals_no_truncate,
                );
                if !local_lines.is_empty() {
                    block.push('\n');
                    if rendered_frame.has_source() {
                        block.push('\n');
                    }
                    block.push_str(&local_lines.join("\n"));
                }
            }
        }
        rendered.push(block);
    }

    rendered
}

fn print_results(
    out: &mut impl Write,
    result: &RenderedDump,
    header: &DumpHeader<'_>,
    primary_thread_id: Option<NativeThreadId>,
) -> io::Result<()> {
    print_dump_header(out, header)?;

    for interpreter in &result.interpreters {
        if let Some(interpreter_id) = interpreter.interpreter_id {
            writeln!(
                out,
                "\n  {} {}",
                "Interpreter".bright_black(),
                format!("#{interpreter_id}").white().bold()
            )?;
        }

        let mut threads: Vec<_> = interpreter.threads.iter().collect();
        threads.sort_by_key(|t| dump_thread_sort_key(t.status, t.thread_id, primary_thread_id));

        for thread in threads {
            print_thread_header(out, thread.thread_id, thread.status)?;

            if let Some(syscall) = thread.syscall.as_deref() {
                writeln!(
                    out,
                    "      {} {}",
                    "Syscall:".bright_black(),
                    syscall.cyan()
                )?;
            }

            if thread.frames.is_empty() {
                print_no_frames(out)?;
            } else {
                for (index, frame) in thread.frames.iter().enumerate() {
                    if index > 0 {
                        writeln!(out)?;
                    }
                    writeln!(out, "{frame}")?;
                }
            }

            if let Some(ref reason) = thread.incomplete_reason {
                writeln!(
                    out,
                    "      {} {}",
                    symbols::WARNING.yellow(),
                    format!("Warning: incomplete stack trace - {reason}").yellow()
                )?;
            }
        }
    }

    writeln!(out)
}

fn dump_thread_sort_key(
    status: ThreadStatus,
    thread_id: NativeThreadId,
    primary_thread_id: Option<NativeThreadId>,
) -> (std::cmp::Reverse<ActivityRank>, bool) {
    (
        std::cmp::Reverse(status.activity_rank()),
        primary_thread_id != Some(thread_id),
    )
}

#[cfg(target_os = "linux")]
fn primary_thread_id_for_pid(target_pid: i32) -> Option<NativeThreadId> {
    u32::try_from(target_pid)
        .ok()
        .and_then(|pid| NativeThreadId::try_from(pid).ok())
}

#[cfg(not(target_os = "linux"))]
fn primary_thread_id_for_pid(_target_pid: i32) -> Option<NativeThreadId> {
    None
}

#[cfg(test)]
mod tests {
    use super::{
        attach_syscalls, display_filters, dump_thread_sort_key, format_non_python_dump_diagnostic,
        DumpDisplayOptions, DumpOptions, RenderedDump, RenderedInterpreter, RenderedThread,
    };
    use crate::cli::args::{BaseProfileArgs, NativeTuningArgs, PythonAwareArgs};
    use crate::cli::output::unsupported_python_runtime_message;
    use crate::cli::CaptureOptions;
    use chronon::{NativeThreadId, ThreadStatus};
    use chronon_process::Pid;
    use chronon_python_engine::runtime::DetectedPythonVersion;
    use chronon_test_support::strip_ansi;
    use std::collections::HashMap;

    fn native_tid(raw: u64) -> NativeThreadId {
        let Ok(tid) = NativeThreadId::try_from(raw) else {
            panic!("test native thread id must be nonzero");
        };
        tid
    }

    fn dump_opts_from_flags(python: PythonAwareArgs) -> DumpOptions {
        // Route the args through CaptureOptions::for_dump so the
        // mapping from `show_importlib` to `track_imports` and
        // `hide_importlib` is exercised end-to-end, not bypassed by
        // setting fields directly.
        DumpOptions {
            display: DumpDisplayOptions::default(),
            capture: CaptureOptions::for_dump(
                BaseProfileArgs::default(),
                python,
                NativeTuningArgs::default(),
                false,
                None,
                false,
            ),
            subprocesses: false,
        }
    }

    #[test]
    fn runtime_filter_applies_in_native_mode() {
        let mut capture = CaptureOptions::default();
        capture.enable_native();
        let opts = DumpOptions {
            display: DumpDisplayOptions::default(),
            capture,
            subprocesses: false,
        };

        assert!(display_filters(&opts).runtime);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn dump_header_includes_cmdline_when_available() {
        let mut out = Vec::new();
        let pid = std::process::id() as i32;
        let header = super::DumpHeader::for_live_pid(pid, None);

        super::print_dump_header(&mut out, &header).unwrap();

        let rendered = String::from_utf8(out).unwrap();
        assert!(rendered.contains("Stack dump for"));
        assert!(rendered.contains(&header.source_desc));
        assert!(rendered.contains("Command line:"));
    }

    #[test]
    fn descendant_dumps_follow_preorder() {
        let process_tree = HashMap::from([
            (
                Pid::from_raw(10),
                vec![Pid::from_raw(20), Pid::from_raw(30)],
            ),
            (Pid::from_raw(20), vec![Pid::from_raw(40)]),
            (Pid::from_raw(40), vec![Pid::from_raw(50)]),
        ]);

        let dumps = super::plan_descendant_dumps_with(10, |parent| {
            process_tree
                .get(&parent)
                .map(Vec::as_slice)
                .unwrap_or_default()
        });

        assert_eq!(
            dumps,
            [
                super::DescendantDump {
                    pid: 20,
                    lineage: "(child 1/2 of 10)".to_owned(),
                },
                super::DescendantDump {
                    pid: 40,
                    lineage: "(child 1/1 of 20; 1/2 of 10)".to_owned(),
                },
                super::DescendantDump {
                    pid: 50,
                    lineage: "(child 1/1 of 40; 1/1 of 20; 1/2 of 10)".to_owned(),
                },
                super::DescendantDump {
                    pid: 30,
                    lineage: "(child 2/2 of 10)".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn dump_header_includes_lineage() {
        let header = super::DumpHeader {
            source_desc: "PID 50".to_owned(),
            command_line: None,
            lineage: Some("(child 1/1 of 40; 1/1 of 20; 1/2 of 10)"),
        };
        let mut out = Vec::new();
        super::print_dump_header(&mut out, &header).unwrap();
        let rendered = String::from_utf8(out).unwrap();

        assert_eq!(
            strip_ansi(&rendered),
            "\n● Stack dump for PID 50 (child 1/1 of 40; 1/1 of 20; 1/2 of 10)\n"
        );
    }

    #[test]
    fn process_lineage_elides_after_four_relationships() {
        let relation = |parent_pid| super::SiblingRelation {
            index: 1,
            count: 1,
            parent_pid,
        };
        let lineage = [
            relation(10),
            relation(20),
            relation(30),
            relation(40),
            relation(50),
        ];

        assert_eq!(
            super::format_lineage(&lineage[..super::MAX_LINEAGE_RELATIONSHIPS]),
            "(child 1/1 of 40; 1/1 of 30; 1/1 of 20; 1/1 of 10)"
        );
        assert_eq!(
            super::format_lineage(&lineage),
            "(child 1/1 of 50; 1/1 of 40; …; 1/1 of 10)"
        );
    }

    #[test]
    fn descendant_dump_planning_handles_deep_trees() {
        let depth = 4_096;
        let process_tree: HashMap<_, _> = (0..depth)
            .map(|parent| (Pid::from_raw(parent), vec![Pid::from_raw(parent + 1)]))
            .collect();

        let dumps = super::plan_descendant_dumps_with(0, |parent| {
            process_tree
                .get(&parent)
                .map(Vec::as_slice)
                .unwrap_or_default()
        });

        assert_eq!(dumps.len(), depth as usize);
        assert_eq!(
            dumps.last(),
            Some(&super::DescendantDump {
                pid: depth,
                lineage: "(child 1/1 of 4095; 1/1 of 4094; …; 1/1 of 0)".to_owned(),
            })
        );
    }

    #[test]
    fn runtime_filter_does_not_apply_in_native_only_mode() {
        let mut capture = CaptureOptions::default();
        capture.enable_native_only();
        let opts = DumpOptions {
            display: DumpDisplayOptions::default(),
            capture,
            subprocesses: false,
        };

        assert!(!display_filters(&opts).runtime);
    }

    #[test]
    fn runtime_filter_is_disabled_when_runtime_frames_are_requested() {
        let mut capture = CaptureOptions::default();
        capture.enable_native();
        capture.unwinder_mut().native.hide_python_runtime = false;
        let opts = DumpOptions {
            display: DumpDisplayOptions::default(),
            capture,
            subprocesses: false,
        };

        assert!(!display_filters(&opts).runtime);
    }

    #[test]
    fn display_filters_default_hides_importlib() {
        // Default behavior: tracking and hiding both on, so the bootstrap
        // tower is filtered out and `<import foo.bar>` synthetics take its place.
        let default = dump_opts_from_flags(PythonAwareArgs::default());

        assert!(display_filters(&default).importlib);
        assert!(default.capture.hide_importlib());
    }

    #[test]
    fn display_filters_show_importlib_disables_both_tracking_and_hiding() {
        // --show-importlib is a single opt-out that turns off both
        // synthetic frames and the importlib hiding, giving the raw
        // `_find_and_load_unlocked` tower.
        let raw = dump_opts_from_flags(PythonAwareArgs {
            show_importlib: true,
            ..Default::default()
        });

        assert!(!display_filters(&raw).importlib);
        assert!(!raw.capture.hide_importlib());
    }

    #[test]
    fn dump_thread_sort_prefers_primary_thread_with_equal_activity() {
        let mut threads = [
            (native_tid(54235), ThreadStatus::empty()),
            (native_tid(49898), ThreadStatus::empty()),
            (native_tid(34304), ThreadStatus::empty()),
            (native_tid(32468), ThreadStatus::empty()),
        ];

        threads.sort_by_key(|(thread_id, status)| {
            dump_thread_sort_key(*status, *thread_id, Some(native_tid(32468)))
        });

        assert_eq!(threads[0].0, native_tid(32468));
    }

    #[test]
    fn dump_thread_sort_keeps_activity_above_idle_primary_thread() {
        let mut threads = [
            (native_tid(32468), ThreadStatus::empty()),
            (native_tid(34304), ThreadStatus::ON_CPU),
        ];

        threads.sort_by_key(|(thread_id, status)| {
            dump_thread_sort_key(*status, *thread_id, Some(native_tid(32468)))
        });

        assert_eq!(threads[0].0, native_tid(34304));
    }

    #[test]
    fn syscall_is_attached_to_duplicate_native_thread_ids() {
        // GIVEN
        let thread_id = native_tid(32468);
        let thread = || RenderedThread {
            thread_id,
            status: ThreadStatus::empty(),
            syscall: None,
            frames: Vec::new(),
            incomplete_reason: None,
        };
        let mut rendered = RenderedDump {
            interpreters: vec![
                RenderedInterpreter {
                    interpreter_id: Some(1),
                    threads: vec![thread()],
                },
                RenderedInterpreter {
                    interpreter_id: Some(2),
                    threads: vec![thread()],
                },
            ],
        };
        let syscalls = [(thread_id, "read(/tmp/input)".to_string())]
            .into_iter()
            .collect();

        // WHEN
        attach_syscalls(&mut rendered, &syscalls);

        // THEN
        let attached = rendered
            .interpreters
            .iter()
            .map(|interpreter| interpreter.threads[0].syscall.as_deref())
            .collect::<Vec<_>>();
        assert_eq!(
            attached,
            [Some("read(/tmp/input)"), Some("read(/tmp/input)")]
        );
    }

    #[test]
    fn non_python_dump_diagnostic_prefers_unsupported_runtime_message() {
        let unsupported = unsupported_python_runtime_message(&DetectedPythonVersion {
            major: 3,
            minor: 11,
            patch: Some(9),
            release_flags: None,
            build_suffix: None,
        });

        let rendered = format_non_python_dump_diagnostic(1234, Some(unsupported)).render();

        assert!(rendered.contains("Chronon can't profile Python stacks from CPython 3.11.9"));
        assert!(rendered.contains("CPython 3.11 and older"));
        assert!(!rendered.contains("only exposes native stacks"));
    }
}

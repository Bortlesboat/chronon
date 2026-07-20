//! Dump command implementation.

#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;

use colored::Colorize;

#[cfg(feature = "native")]
use chronon::FrameList;
#[cfg(target_os = "linux")]
use chronon::UnwinderConfig;
use chronon::{ActivityRank, NativeThreadId, ProfilingMode, ThreadSelection, ThreadStatus};
#[cfg(target_os = "linux")]
use chronon::{CoreFileUnwinder, InitializedHybridCoreFileUnwinder, RemoteUnwinder};

use crate::cli::formatter::{DisplayFilters, FrameFormatter};
#[cfg(all(feature = "native", target_os = "linux"))]
use crate::cli::native_unwinder::CoreNativeOnlyUnwinder;
#[cfg(not(feature = "native"))]
use crate::cli::output::native_feature_required_diagnostic;
#[cfg(feature = "native")]
use crate::cli::output::target_error_diagnostic;
use crate::cli::output::{
    detected_unsupported_python_runtime, fatal_with, non_python_summary, print_no_frames,
    print_thread_header, process_missing_diagnostic, symbols, target_pid_diagnostic, warn_with,
    with_buffered_stdout, write_summary_line, CliDiagnostic, UnsupportedPythonRuntimeMessage,
};
use crate::cli::source::SourceProvider;
use crate::cli::unwinder::{AnyUnwinder, InitUnwinder, UninitUnwinder};
use crate::cli::CoreLibMethod;
use crate::cli::PythonVersion;
use crate::subprocess_tracker::log_subprocess_warning;
use chronon_process::state::process_exists;
use std::fmt::Display;
use std::io::{self, Write};

const DUMP_MAX_ITERATIONS: u32 = 1024;

#[cfg(feature = "native")]
fn dump_native_only_live(
    out: &mut impl Write,
    pid: i32,
    native_config: chronon::NativeUnwindConfig,
    opts: &DumpOptions,
    role: TargetRole,
) -> io::Result<LiveDumpOutcome> {
    let unwinder =
        match AnyUnwinder::create_native_only(pid, ProfilingMode::All, native_config, false) {
            Ok(unwinder) => unwinder,
            Err(err) => {
                return Ok(warn_or_fatal(
                    role,
                    pid,
                    opts.capture,
                    &err.to_string(),
                    || {
                        target_error_diagnostic(
                            format!(
                                "Chronon couldn't attach to process {pid} for native-only dumping."
                            ),
                            &err,
                        )
                    },
                ))
            }
        };
    let mut unwinder = match unwinder.init(ThreadSelection::AllThreads) {
        Ok(unwinder) => unwinder,
        Err(err) => {
            return Ok(warn_or_fatal(
                role,
                pid,
                opts.capture,
                &err.to_string(),
                || {
                    target_error_diagnostic(
                    format!(
                        "Chronon attached to process {pid}, but native-only dumping could not be initialized."
                    ),
                    &err,
                )
                },
            ))
        }
    };
    let source_desc = format!("PID {pid}");
    let header = DumpHeader::new(source_desc, live_cmdline_for_pid(pid));
    run_dump_native_only(out, &mut unwinder, &header, opts, role)
}

#[cfg(not(feature = "native"))]
fn fatal_native_feature_required() {
    fatal_with(native_feature_required_diagnostic());
}

#[cfg(target_os = "linux")]
fn try_create_python_aware_core_native_unwinder(
    core_path: &Path,
    lib_method: chronon::LibDiscoveryMethod,
    config: UnwinderConfig,
) -> chronon::Result<InitializedHybridCoreFileUnwinder> {
    let mut unwinder = CoreFileUnwinder::from_core_file_with_native(core_path, lib_method)?;
    unwinder.apply_config(config);
    let unwinder = unwinder.into_native()?;
    unwinder.init(ThreadSelection::AllThreads)
}

#[cfg(all(feature = "native", target_os = "linux"))]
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
                .cause(e.to_string())
                .fix("Check that the core-file path is correct and readable, and that any companion binaries are still available."),
            )
        })
}

#[cfg(all(feature = "native", target_os = "linux"))]
fn run_core_native_only_dump(
    out: &mut impl Write,
    core_path: &Path,
    lib_method: chronon::LibDiscoveryMethod,
    config: UnwinderConfig,
    header: &DumpHeader,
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
                    .cause(err.to_string()),
                );
            }

            let mut unwinder = create_core_native_unwinder(core_path, lib_method, config.native);
            run_dump_native_only(out, &mut unwinder, header, opts, TargetRole::Primary).map(|_| ())
        }
    }
}

/// Display settings for dump command.
#[derive(Debug, Clone, Copy, Default)]
pub struct DumpDisplayOptions {
    /// Disable source code display.
    pub no_source: bool,
    /// Number of source lines to show before and after the active line.
    pub source_context: usize,
    /// Show locals for Python frames.
    pub locals: bool,
    /// Show bytecode opcodes for Python frames.
    pub opcodes: bool,
}

pub struct DumpOptions {
    pub display: DumpDisplayOptions,
    pub capture: crate::cli::CaptureOptions,
    /// Also dump every descendant process (one stack dump per process).
    pub subprocesses: bool,
}

/// Whether a live-process dump is the user's explicit target or a descendant
/// swept up by `--subprocesses`. The primary target fails loudly; descendants
/// are best-effort.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetRole {
    Primary,
    Subprocess,
}

/// Result of dumping one live process under `--subprocesses`. The primary
/// target yields `Dumped` or, under `--subprocesses` for a non-Python root,
/// `Skipped` (see [`dump_live_pid`] for the exception). Every other primary
/// miss exits via `fatal_with`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
    role: TargetRole,
    pid: i32,
    reason: &str,
    rich: impl FnOnce() -> CliDiagnostic,
) -> LiveDumpOutcome {
    match role {
        TargetRole::Primary => fatal_with(rich()),
        TargetRole::Subprocess => {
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
    role: TargetRole,
    pid: i32,
    capture: crate::cli::CaptureOptions,
    reason: &str,
    rich: impl FnOnce() -> CliDiagnostic,
) -> LiveDumpOutcome {
    match role {
        TargetRole::Primary => fatal_with(rich()),
        TargetRole::Subprocess => {
            log_subprocess_warning(pid, capture, reason);
            LiveDumpOutcome::Failed
        }
    }
}

#[cfg(feature = "native")]
struct RenderedThread {
    thread_id: NativeThreadId,
    status: ThreadStatus,
    frames: Vec<String>,
}

fn should_filter_runtime(opts: &DumpOptions) -> bool {
    opts.capture.filters_python_runtime()
}

fn display_filters(opts: &DumpOptions) -> DisplayFilters {
    DisplayFilters::new(should_filter_runtime(opts), opts.capture.hide_importlib)
}

fn build_frame_formatter<'a>(
    opts: &DumpOptions,
    source_provider: &'a mut SourceProvider,
    python_version: Option<PythonVersion>,
) -> FrameFormatter<'a> {
    let mut formatter = FrameFormatter::new()
        .with_opcodes(opts.display.opcodes)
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
    let mut result = None;
    let mut last_error = None;
    let mut found_complete = false;
    let mut attempts_taken = 0u32;

    for _ in 0..DUMP_MAX_ITERATIONS {
        attempts_taken += 1;
        match attempt_dump() {
            Ok(value) => {
                found_complete = is_complete(&value);
                result = Some(value);
                if found_complete {
                    break;
                }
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
                result = None;
                last_error = Some(e);
            }
        }
    }

    match result {
        Some(value) => Ok((value, attempts_taken, found_complete)),
        None => Err(last_error
            .expect("retry loop runs at least once, so a missing value implies a recorded error")),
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
    role: TargetRole,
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
        TargetRole::Subprocess => log_subprocess_warning(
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
    chronon_python_engine::runtime::search::dump_runtime_search_diagnostics(
        pid,
        "PyRuntime",
        "python",
    );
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

struct DumpHeader {
    source_desc: String,
    command_line: Option<String>,
}

impl DumpHeader {
    fn new(source_desc: String, command_line: Option<String>) -> Self {
        Self {
            source_desc,
            command_line,
        }
    }
}

fn print_dump_header(out: &mut impl Write, header: &DumpHeader) -> io::Result<()> {
    writeln!(
        out,
        "\n{} Stack dump for {}",
        symbols::BULLET.cyan(),
        header.source_desc.yellow().bold()
    )?;
    if let Some(cmdline) = header.command_line.as_deref() {
        writeln!(out, "  {} {}", "Command line:".bright_black(), cmdline)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn live_cmdline_for_pid(pid: i32) -> Option<String> {
    chronon_process::process::linux::command_line(pid)
}

#[cfg(target_os = "macos")]
fn live_cmdline_for_pid(pid: i32) -> Option<String> {
    chronon_process::process::macos::command_line(pid)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn live_cmdline_for_pid(_pid: i32) -> Option<String> {
    None
}

#[cfg(target_os = "linux")]
fn core_file_cmdline(core_path: &Path) -> Option<String> {
    chronon::CoreFileProcess::command_line_from_path(core_path)
        .ok()
        .flatten()
}

pub fn run(
    pid: Option<i32>,
    core: Option<PathBuf>,
    lib_method: &CoreLibMethod,
    opts: &DumpOptions,
) -> io::Result<()> {
    with_buffered_stdout(|out| dispatch_dump(out, pid, core, lib_method, opts))
}

fn dispatch_dump(
    out: &mut impl Write,
    pid: Option<i32>,
    core: Option<PathBuf>,
    #[allow(unused)] lib_method: &CoreLibMethod,
    opts: &DumpOptions,
) -> io::Result<()> {
    let config = opts.capture.to_unwinder_config(ProfilingMode::All);

    if let (Some(p), None) = (pid, core.as_ref()) {
        dump_live_pid(out, p, opts, &config, TargetRole::Primary)?;
        if opts.subprocesses {
            dump_descendants(out, p, opts, &config)?;
        }
        return Ok(());
    }

    match (pid, core) {
        (None, Some(core_path)) => {
            tracing::debug!(
                target: "chronon::dump",
                core = %core_path.display(),
                native = opts.capture.native,
                native_only = opts.capture.native_only,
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

                if opts.capture.native_only {
                    #[cfg(feature = "native")]
                    {
                        return run_core_native_only_dump(
                            out, &core_path, method, config, &header, opts,
                        );
                    }

                    #[cfg(not(feature = "native"))]
                    {
                        fatal_native_feature_required();
                    }
                }

                if opts.capture.native {
                    let mut unwinder =
                        try_create_python_aware_core_native_unwinder(&core_path, method, config)
                            .unwrap_or_else(|e| {
                                fatal_with(
                                    CliDiagnostic::error(format!(
                                        "Chronon couldn't open core file `{}` for hybrid analysis.",
                                        core_path.display()
                                    ))
                                    .cause(e.to_string())
                                    .fix("Check that the core file and matching binaries are present and readable."),
                                )
                            });
                    run_dump(out, &mut unwinder, &header, opts, TargetRole::Primary).map(|_| ())
                } else {
                    let mut unwinder = RemoteUnwinder::from_core_file(&core_path, method)
                        .unwrap_or_else(|e| {
                            fatal_with(
                                CliDiagnostic::error(format!(
                                    "Chronon couldn't open core file `{}`.",
                                    core_path.display()
                                ))
                                .cause(e.to_string())
                                .fix("Check that the core-file path is correct and readable."),
                            )
                        });
                    unwinder.apply_config(config);
                    let mut unwinder = unwinder
                        .init(ThreadSelection::AllThreads)
                        .unwrap_or_else(|e| {
                            let diagnostic = CliDiagnostic::error(format!(
                                "Chronon opened core file `{}`, but analysis could not be initialized.",
                                core_path.display()
                            ))
                            .cause(e.to_string())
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
        (None, None) => {
            fatal_with(
                CliDiagnostic::error("`chronon dump` needs a target to inspect.")
                    .detail("You did not provide a PID or core file.")
                    .fix("Pass `chronon dump [--pid] <PID>` for a live process, or `--core <PATH>` for a Linux core file."),
            );
        }
        (Some(_), Some(_)) => {
            unreachable!("--pid and --core are mutually exclusive")
        }
        _ => unreachable!(),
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
    role: TargetRole,
) -> io::Result<LiveDumpOutcome> {
    if !process_exists(p) {
        return Ok(skip_or_fatal(
            role,
            p,
            "exited before Chronon could attach",
            || process_missing_diagnostic(p),
        ));
    }

    tracing::debug!(
        target: "chronon::dump",
        pid = p,
        native = opts.capture.native,
        native_only = opts.capture.native_only,
        "live process dump requested"
    );

    if opts.capture.native_only {
        #[cfg(feature = "native")]
        {
            return dump_native_only_live(out, p, config.native, opts, role);
        }

        #[cfg(not(feature = "native"))]
        {
            return Ok(warn_or_fatal(
                role,
                p,
                opts.capture,
                "native unwinding is not built into this Chronon",
                native_feature_required_diagnostic,
            ));
        }
    }

    tracing::debug!(target: "chronon::dump", pid = p, "probing for Python runtime");
    match chronon::try_is_python_process(p) {
        Ok(()) => {
            tracing::debug!(
                target: "chronon::dump",
                pid = p,
                "target confirmed as Python process"
            );
        }
        Err(err) => {
            let not_python = err.is_not_python();
            #[cfg(feature = "native")]
            if not_python && opts.capture.native {
                return dump_native_only_live(out, p, config.native, opts, role);
            }
            // Order matters: warn-and-skip runs *before* the runtime-search
            // diagnostic below, so debug-tracing users don't pay for noise on
            // a root we're about to drop. (Policy lives on `dump_live_pid`.)
            if not_python && matches!(role, TargetRole::Primary) && opts.subprocesses {
                warn_with(
                    CliDiagnostic::warning(non_python_summary(p))
                        .detail("`--subprocesses` will sweep its descendants for Python processes.")
                        .fix("Add `--native` or `--native-only` to also dump non-Python processes in the tree."),
                );
                return Ok(LiveDumpOutcome::Skipped);
            }
            // Primary target only: this verbose runtime-search report helps the
            // one process the user named, but would be noise if repeated for
            // every non-Python descendant when sweeping a tree.
            if matches!(role, TargetRole::Primary) {
                dump_python_runtime_diagnostics_for_failure(p);
            }
            if not_python {
                // `non_python_summary` reads /proc/<pid>/exe; defer it to the
                // primary (fatal) path so a sweep over many non-Python
                // descendants doesn't pay one readlink each just to feed a
                // debug log.
                return Ok(skip_or_fatal(role, p, "not a Python process", || {
                    non_python_dump_diagnostic(p)
                }));
            }
            return Ok(warn_or_fatal(
                role,
                p,
                opts.capture,
                &err.to_string(),
                || {
                    target_pid_diagnostic(
                        format!(
                            "Chronon couldn't determine whether process {p} is running Python."
                        ),
                        &err,
                        p,
                    )
                },
            ));
        }
    }

    tracing::debug!(
        target: "chronon::dump",
        pid = p,
        native = opts.capture.native,
        "attaching to process for dump"
    );
    let unwinder = match AnyUnwinder::create(p, *config) {
        Ok(unwinder) => unwinder,
        Err(err) => {
            if matches!(role, TargetRole::Primary) {
                dump_python_runtime_diagnostics_for_failure(p);
            }
            return Ok(warn_or_fatal(
                role,
                p,
                opts.capture,
                &err.to_string(),
                || {
                    target_pid_diagnostic(
                        format!("Chronon couldn't attach to process {p} for dumping."),
                        &err,
                        p,
                    )
                },
            ));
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
            return Ok(warn_or_fatal(
                role,
                p,
                opts.capture,
                &err.to_string(),
                || {
                    target_pid_diagnostic(
                        format!("Chronon attached to process {p}, but dumping could not be initialized."),
                        &err,
                        p,
                    )
                },
            ));
        }
    };
    let source_desc = format!("PID {p}");
    let header = DumpHeader::new(source_desc, live_cmdline_for_pid(p));
    run_dump(out, &mut unwinder, &header, opts, role)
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
    let mut descendants = chronon_process::children::discover_all_descendants(root);
    // Never dump Chronon itself: when the target is an ancestor of this process,
    // discovery includes our own PID and we'd try to attach to ourselves.
    let self_pid = std::process::id() as i32;
    descendants.retain(|&pid| pid != self_pid);
    // Sort for stable, predictable output regardless of discovery order.
    descendants.sort_unstable();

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
    for child in descendants {
        let outcome = dump_live_pid(out, child, opts, config, TargetRole::Subprocess)?;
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
    header: &DumpHeader,
    opts: &DumpOptions,
    role: TargetRole,
) -> io::Result<LiveDumpOutcome> {
    let v: PythonVersion = unwinder.python_version().into();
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
    let (result, attempts, complete) = match run_with_retries(
        || unwinder.get_stack_trace(),
        |trace| {
            trace
                .iter()
                .any(|interp| interp.threads.iter().any(|thread| !thread.stack.is_empty()))
        },
    ) {
        Ok(collected) => collected,
        Err(err) => {
            return Ok(warn_or_fatal(
                role,
                unwinder.pid(),
                opts.capture,
                &err.to_string(),
                || unstable_trace_diagnostic().cause(err.to_string()),
            ))
        }
    };
    let (thread_count, frame_count) = result
        .iter()
        .flat_map(|i| i.threads.iter())
        .fold((0usize, 0usize), |(t, f), thread| {
            (t + 1, f + thread.stack.len())
        });
    tracing::debug!(
        target: "chronon::dump",
        source = header.source_desc,
        interpreters = result.len(),
        threads = thread_count,
        frames = frame_count,
        attempts,
        "stack trace collected"
    );
    let pid = unwinder.pid();
    print_results(
        out,
        &result,
        header,
        opts,
        python_version,
        primary_thread_id_for_pid(pid),
    )?;
    // Flush the frames before the instability warning (stderr) so the warning
    // follows the dump it describes on a merged stream, not precedes it.
    out.flush()?;
    warn_if_unstable(role, unwinder.pid(), opts.capture, complete);
    Ok(LiveDumpOutcome::Dumped)
}

#[cfg(feature = "native")]
fn run_dump_native_only<U: InitUnwinder>(
    out: &mut impl Write,
    unwinder: &mut U,
    header: &DumpHeader,
    opts: &DumpOptions,
    role: TargetRole,
) -> io::Result<LiveDumpOutcome> {
    let (rendered_threads, attempts, complete) = match run_with_retries(
        || {
            let mut rendered_threads = Vec::new();
            collect_native_only_threads(unwinder, opts, &mut rendered_threads)?;
            Ok::<_, chronon::Error>(rendered_threads)
        },
        |threads| threads.iter().any(|thread| !thread.frames.is_empty()),
    ) {
        Ok(collected) => collected,
        Err(err) => {
            return Ok(warn_or_fatal(
                role,
                unwinder.pid(),
                opts.capture,
                &err.to_string(),
                || unstable_trace_diagnostic().cause(err.to_string()),
            ))
        }
    };
    let frame_count: usize = rendered_threads.iter().map(|t| t.frames.len()).sum();
    tracing::debug!(
        target: "chronon::dump",
        source = header.source_desc,
        threads = rendered_threads.len(),
        frames = frame_count,
        attempts,
        "native stack trace collected"
    );
    let pid = unwinder.pid();
    print_native_only_results(
        out,
        &rendered_threads,
        header,
        primary_thread_id_for_pid(pid),
    )?;
    // Flush the frames before the instability warning (stderr) so the warning
    // follows the dump it describes on a merged stream, not precedes it.
    out.flush()?;
    warn_if_unstable(role, unwinder.pid(), opts.capture, complete);
    Ok(LiveDumpOutcome::Dumped)
}

#[cfg(feature = "native")]
fn collect_native_only_threads<U: InitUnwinder>(
    unwinder: &mut U,
    opts: &DumpOptions,
    rendered_threads: &mut Vec<RenderedThread>,
) -> chronon::Result<()> {
    let mut source_provider = SourceProvider::new();
    let filters = display_filters(opts).for_native_only();
    let mut formatter = build_frame_formatter(opts, &mut source_provider, None);

    unwinder.for_each_thread_stack(|tid, stack, status| {
        rendered_threads.push(RenderedThread {
            thread_id: NativeThreadId::new(tid),
            status,
            frames: render_native_only_stack(&mut formatter, stack, filters),
        });
        Ok(())
    })?;

    Ok(())
}

#[cfg(feature = "native")]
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

fn print_results(
    out: &mut impl Write,
    result: &[chronon::InterpreterResult],
    header: &DumpHeader,
    opts: &DumpOptions,
    python_version: Option<PythonVersion>,
    primary_thread_id: Option<NativeThreadId>,
) -> io::Result<()> {
    print_dump_header(out, header)?;

    let filters = display_filters(opts);
    let locals_no_truncate = opts.capture.locals_mode == Some(chronon::LocalRenderMode::Verbose);
    let mut source_provider = SourceProvider::new();
    let mut formatter = build_frame_formatter(opts, &mut source_provider, python_version);

    for interp in result {
        writeln!(
            out,
            "\n  {} {}",
            "Interpreter".bright_black(),
            format!("#{}", interp.interpreter_id).white().bold()
        )?;

        let mut threads: Vec<&_> = interp.threads.iter().collect();
        threads.sort_by_key(|t| dump_thread_sort_key(t.status, t.thread_id, primary_thread_id));

        for thread in threads {
            print_thread_header(out, thread.thread_id, thread.status)?;

            if thread.stack.is_empty() {
                print_no_frames(out)?;
            } else {
                let visible_frame_count = thread
                    .stack
                    .iter()
                    .filter(|frame| !FrameFormatter::should_skip_frame_with_filter(frame, filters))
                    .count();

                if visible_frame_count == 0 {
                    print_no_frames(out)?;
                } else {
                    let mut rendered_index = 0usize;
                    let mut python_locals_index = 0usize;
                    let all_python_locals = thread.python_frame_locals.as_ref();

                    // python_locals_index advances for every non-synthetic Python
                    // frame even when --hide-importlib is about to skip it, because
                    // collect_thread_frame_locals pairs locals 1:1 with non-synthetic
                    // Python frames regardless of display filters.
                    for frame in thread.stack.iter() {
                        let mut locals_for_frame = None;
                        if let Some(py_frame) = frame.as_python() {
                            if !py_frame.is_synthetic() {
                                locals_for_frame = all_python_locals
                                    .and_then(|locals| locals.get(python_locals_index));
                                python_locals_index += 1;
                            }
                        }

                        if FrameFormatter::should_skip_frame_with_filter(&frame, filters) {
                            continue;
                        }

                        if rendered_index > 0 {
                            writeln!(out)?;
                        }
                        let rendered_frame =
                            formatter.format_stack_frame_detailed(rendered_index, &frame);
                        writeln!(out, "{}", rendered_frame.text())?;
                        if opts.display.locals {
                            if let Some(frame_locals) = locals_for_frame {
                                let is_last_frame = rendered_index + 1 == visible_frame_count;
                                let local_lines = super::dump_locals::format_frame_locals(
                                    frame_locals,
                                    is_last_frame,
                                    locals_no_truncate,
                                );
                                if rendered_frame.has_source() && !local_lines.is_empty() {
                                    writeln!(out)?;
                                }
                                for line in local_lines {
                                    writeln!(out, "{line}")?;
                                }
                            }
                        }

                        rendered_index += 1;
                    }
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

#[cfg(feature = "native")]
fn print_native_only_results(
    out: &mut impl Write,
    threads: &[RenderedThread],
    header: &DumpHeader,
    primary_thread_id: Option<NativeThreadId>,
) -> io::Result<()> {
    print_dump_header(out, header)?;

    let mut threads: Vec<&RenderedThread> = threads.iter().collect();
    threads.sort_by_key(|t| dump_thread_sort_key(t.status, t.thread_id, primary_thread_id));

    for thread in threads {
        print_thread_header(out, thread.thread_id, thread.status)?;

        if thread.frames.is_empty() {
            print_no_frames(out)?;
        } else {
            for (idx, frame) in thread.frames.iter().enumerate() {
                if idx > 0 {
                    writeln!(out)?;
                }
                writeln!(out, "{frame}")?;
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
        .map(|pid| NativeThreadId::new(u64::from(pid)))
}

#[cfg(not(target_os = "linux"))]
fn primary_thread_id_for_pid(_target_pid: i32) -> Option<NativeThreadId> {
    None
}

#[cfg(test)]
mod tests {
    use super::{
        display_filters, dump_thread_sort_key, format_non_python_dump_diagnostic,
        should_filter_runtime, DumpDisplayOptions, DumpOptions,
    };
    use crate::cli::args::{BaseProfileArgs, NativeTuningArgs, PythonAwareArgs};
    use crate::cli::output::unsupported_python_runtime_message;
    use crate::cli::CaptureOptions;
    use chronon::{NativeThreadId, ThreadStatus};
    use chronon_python_engine::runtime::{DetectedPythonVersion, VersionSource};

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
        let opts = DumpOptions {
            display: DumpDisplayOptions::default(),
            capture: CaptureOptions {
                native: true,
                ..Default::default()
            },
            subprocesses: false,
        };

        assert!(should_filter_runtime(&opts));
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn dump_header_includes_cmdline_when_available() {
        let mut out = Vec::new();
        let pid = std::process::id() as i32;
        let header = super::DumpHeader::new(format!("PID {pid}"), super::live_cmdline_for_pid(pid));

        super::print_dump_header(&mut out, &header).unwrap();

        let rendered = String::from_utf8(out).unwrap();
        assert!(rendered.contains("Stack dump for"));
        assert!(rendered.contains(&header.source_desc));
        assert!(rendered.contains("Command line:"));
    }

    #[test]
    fn runtime_filter_does_not_apply_in_native_only_mode() {
        let opts = DumpOptions {
            display: DumpDisplayOptions::default(),
            capture: CaptureOptions {
                native_only: true,
                ..Default::default()
            },
            subprocesses: false,
        };

        assert!(!should_filter_runtime(&opts));
    }

    #[test]
    fn runtime_filter_is_disabled_when_runtime_frames_are_requested() {
        let opts = DumpOptions {
            display: DumpDisplayOptions::default(),
            capture: CaptureOptions {
                native: true,
                show_python_runtime: true,
                ..Default::default()
            },
            subprocesses: false,
        };

        assert!(!should_filter_runtime(&opts));
    }

    #[test]
    fn display_filters_default_hides_importlib() {
        // Default behavior: tracking and hiding both on, so the bootstrap
        // tower is filtered out and `<import foo.bar>` synthetics take its place.
        let default = dump_opts_from_flags(PythonAwareArgs::default());

        assert!(display_filters(&default).importlib);
        assert!(default.capture.track_imports);
        assert!(default.capture.hide_importlib);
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
        assert!(!raw.capture.track_imports);
        assert!(!raw.capture.hide_importlib);
    }

    #[test]
    fn dump_thread_sort_prefers_primary_thread_with_equal_activity() {
        let mut threads = [
            (NativeThreadId::new(54235), ThreadStatus::empty()),
            (NativeThreadId::new(49898), ThreadStatus::empty()),
            (NativeThreadId::new(34304), ThreadStatus::empty()),
            (NativeThreadId::new(32468), ThreadStatus::empty()),
        ];

        threads.sort_by_key(|(thread_id, status)| {
            dump_thread_sort_key(*status, *thread_id, Some(NativeThreadId::new(32468)))
        });

        assert_eq!(threads[0].0, NativeThreadId::new(32468));
    }

    #[test]
    fn dump_thread_sort_keeps_activity_above_idle_primary_thread() {
        let mut threads = [
            (NativeThreadId::new(32468), ThreadStatus::empty()),
            (NativeThreadId::new(34304), ThreadStatus::ON_CPU),
        ];

        threads.sort_by_key(|(thread_id, status)| {
            dump_thread_sort_key(*status, *thread_id, Some(NativeThreadId::new(32468)))
        });

        assert_eq!(threads[0].0, NativeThreadId::new(34304));
    }

    #[test]
    fn non_python_dump_diagnostic_prefers_unsupported_runtime_message() {
        let unsupported = unsupported_python_runtime_message(&DetectedPythonVersion {
            major: 3,
            minor: 11,
            patch: Some(9),
            release_flags: None,
            build_suffix: None,
            source: VersionSource::BinaryString,
        });

        let rendered = format_non_python_dump_diagnostic(1234, Some(unsupported)).render();

        assert!(rendered.contains("Chronon can't profile Python stacks from CPython 3.11.9"));
        assert!(rendered.contains("CPython 3.11 and older"));
        assert!(!rendered.contains("only exposes native stacks"));
    }
}

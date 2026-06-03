//! Dump command implementation.

#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;

use colored::Colorize;

#[cfg(target_os = "linux")]
use chronon::UnwinderConfig;
#[cfg(target_os = "linux")]
use chronon::{CoreFileUnwinder, InitializedHybridCoreFileUnwinder, RemoteUnwinder};
#[cfg(feature = "native")]
use chronon::{FrameList, NativeThreadId, ThreadStatus};
use chronon::{ProfilingMode, ThreadSelection};

use crate::cli::formatter::{DisplayFilters, FrameFormatter};
#[cfg(all(feature = "native", target_os = "linux"))]
use crate::cli::native_unwinder::CoreNativeOnlyUnwinder;
#[cfg(not(feature = "native"))]
use crate::cli::output::native_feature_required_diagnostic;
#[cfg(feature = "native")]
use crate::cli::output::target_error_diagnostic;
use crate::cli::output::{
    ensure_process_exists, fatal_with, non_python_summary, print_no_frames, print_thread_header,
    symbols, target_pid_diagnostic, warn_with, with_buffered_stdout, CliDiagnostic,
};
use crate::cli::source::SourceProvider;
use crate::cli::unwinder::{AnyUnwinder, InitUnwinder, UninitUnwinder};
use crate::cli::CoreLibMethod;
use crate::cli::PythonVersion;
use std::fmt::Display;
use std::io::{self, Write};

const DUMP_MAX_ITERATIONS: u32 = 1024;

#[cfg(feature = "native")]
fn create_native_unwinder(
    pid: i32,
    native_config: chronon::NativeUnwindConfig,
) -> impl InitUnwinder {
    let unwinder = AnyUnwinder::create_native_only(pid, ProfilingMode::All, native_config, false)
        .unwrap_or_else(|err| {
            fatal_with(target_error_diagnostic(
                format!("Chronon couldn't attach to process {pid} for native-only dumping."),
                &err,
            ))
        });
    unwinder
        .init(ThreadSelection::AllThreads)
        .unwrap_or_else(|err| {
            fatal_with(
                target_error_diagnostic(
                    format!(
                        "Chronon attached to process {pid}, but native-only dumping could not be initialized."
                    ),
                    &err,
                ),
            )
        })
}

#[cfg(feature = "native")]
fn run_live_native_only_dump(
    out: &mut impl Write,
    pid: i32,
    native_config: chronon::NativeUnwindConfig,
    opts: &DumpOptions,
) -> io::Result<()> {
    let mut unwinder = create_native_unwinder(pid, native_config);
    let source_desc = format!("PID {pid}");
    run_dump_native_only(out, &mut unwinder, &source_desc, opts)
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
    source_desc: &str,
    opts: &DumpOptions,
) -> io::Result<()> {
    let mut native_config = config;
    native_config.native.enabled = true;

    match try_create_python_aware_core_native_unwinder(core_path, lib_method, native_config) {
        Ok(mut unwinder) => run_dump_native_only(out, &mut unwinder, source_desc, opts),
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
            run_dump_native_only(out, &mut unwinder, source_desc, opts)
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
}

#[cfg(feature = "native")]
struct RenderedThread {
    thread_id: NativeThreadId,
    status: ThreadStatus,
    frames: Vec<String>,
}

fn should_filter_runtime(opts: &DumpOptions) -> bool {
    // Hybrid mode only: in --native-only there are no Python frames, so
    // libpython internals are the user's only view into the interpreter.
    !opts.capture.show_python_runtime && opts.capture.native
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

fn run_with_retries<T, E>(
    mut attempt_dump: impl FnMut() -> std::result::Result<T, E>,
    is_complete: impl Fn(&T) -> bool,
) -> (T, u32)
where
    E: Display,
{
    let mut result = None;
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
                if attempts_taken == DUMP_MAX_ITERATIONS {
                    fatal_with(
                        CliDiagnostic::error(format!(
                            "Chronon could not obtain a stable stack trace after {DUMP_MAX_ITERATIONS} attempts."
                        ))
                        .cause(e.to_string())
                        .fix("Retry with `--blocking` for more stable snapshots, or target a less transient moment in the process."),
                    );
                }
                tracing::trace!(
                    target: "chronon::dump",
                    attempt = attempts_taken,
                    error = %e,
                    "dump attempt incomplete, retrying"
                );
            }
        }
    }

    if !found_complete {
        warn_with(
            CliDiagnostic::warning(format!(
                "Chronon did not find a fully stable stack trace after {DUMP_MAX_ITERATIONS} attempts."
            ))
            .fix("The dump will still be shown, but `--blocking` may produce more consistent frames."),
        );
    }

    (
        result
            .expect("dump retry loop should return a successful result or exit on the last error"),
        attempts_taken,
    )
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

fn print_dump_header(out: &mut impl Write, source_desc: &str) -> io::Result<()> {
    writeln!(
        out,
        "\n{} Stack dump for {}",
        symbols::BULLET.cyan(),
        source_desc.yellow().bold()
    )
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
        ensure_process_exists(p);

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
                return run_live_native_only_dump(out, p, config.native, opts);
            }

            #[cfg(not(feature = "native"))]
            {
                fatal_native_feature_required();
            }
        }

        tracing::debug!(
            target: "chronon::dump",
            pid = p,
            "probing for Python runtime"
        );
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
                    return run_live_native_only_dump(out, p, config.native, opts);
                }
                dump_python_runtime_diagnostics_for_failure(p);
                if not_python {
                    fatal_with(
                        CliDiagnostic::error(non_python_summary(p))
                            .detail("Chronon's default dump mode reads Python frames. This target only exposes native stacks.")
                            .fix("Retry with `--native` to include native frames, or `--native-only` to skip Python probing entirely."),
                    );
                } else {
                    fatal_with(target_pid_diagnostic(
                        format!(
                            "Chronon couldn't determine whether process {p} is running Python."
                        ),
                        &err,
                        p,
                    ))
                }
            }
        }

        tracing::debug!(
            target: "chronon::dump",
            pid = p,
            native = opts.capture.native,
            "attaching to process for dump"
        );
        let unwinder = AnyUnwinder::create(p, config).unwrap_or_else(|err| {
            dump_python_runtime_diagnostics_for_failure(p);
            fatal_with(target_pid_diagnostic(
                format!("Chronon couldn't attach to process {p} for dumping."),
                &err,
                p,
            ))
        });
        tracing::debug!(
            target: "chronon::dump",
            pid = p,
            "process attached, initializing unwinder"
        );
        let mut unwinder = unwinder
            .init(ThreadSelection::AllThreads)
            .unwrap_or_else(|err| {
                dump_python_runtime_diagnostics_for_failure(p);
                fatal_with(target_pid_diagnostic(
                    format!(
                        "Chronon attached to process {p}, but dumping could not be initialized."
                    ),
                    &err,
                    p,
                ))
            });
        let source_desc = format!("PID {p}");
        return run_dump(out, &mut unwinder, &source_desc, opts);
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

                let source_desc = format!("core file {}", core_path.display());

                if opts.capture.native_only {
                    #[cfg(feature = "native")]
                    {
                        return run_core_native_only_dump(
                            out,
                            &core_path,
                            method,
                            config,
                            &source_desc,
                            opts,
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
                    run_dump(out, &mut unwinder, &source_desc, opts)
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
                            fatal_with(
                                CliDiagnostic::error(format!(
                                    "Chronon opened core file `{}`, but analysis could not be initialized.",
                                    core_path.display()
                                ))
                                .cause(e.to_string())
                                .fix("Make sure the core file matches the target binaries and Python runtime."),
                            )
                        });
                    run_dump(out, &mut unwinder, &source_desc, opts)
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
                    .detail("You did not provide `--pid <PID>` or `--core <PATH>`.")
                    .fix("Pass `--pid <PID>` for a live process, or `--core <PATH>` for a Linux core file."),
            );
        }
        (Some(_), Some(_)) => {
            unreachable!("--pid and --core are mutually exclusive")
        }
        _ => unreachable!(),
    }
}

fn run_dump<U: InitUnwinder>(
    out: &mut impl Write,
    unwinder: &mut U,
    source_desc: &str,
    opts: &DumpOptions,
) -> io::Result<()> {
    let v: PythonVersion = unwinder.python_version().into();
    let python_version = if v.major > 0 {
        tracing::debug!(
            target: "chronon::dump",
            source = source_desc,
            python_version = %v,
            "unwinder initialized"
        );
        Some(v)
    } else {
        None
    };
    let (result, attempts) = run_with_retries(
        || unwinder.get_stack_trace(),
        |trace| {
            trace
                .iter()
                .any(|interp| interp.threads.iter().any(|thread| !thread.stack.is_empty()))
        },
    );
    let (thread_count, frame_count) = result
        .iter()
        .flat_map(|i| i.threads.iter())
        .fold((0usize, 0usize), |(t, f), thread| {
            (t + 1, f + thread.stack.len())
        });
    tracing::debug!(
        target: "chronon::dump",
        source = source_desc,
        interpreters = result.len(),
        threads = thread_count,
        frames = frame_count,
        attempts,
        "stack trace collected"
    );
    print_results(out, &result, source_desc, opts, python_version)
}

#[cfg(feature = "native")]
fn run_dump_native_only<U: InitUnwinder>(
    out: &mut impl Write,
    unwinder: &mut U,
    source_desc: &str,
    opts: &DumpOptions,
) -> io::Result<()> {
    let (rendered_threads, attempts) = run_with_retries(
        || {
            let mut rendered_threads = Vec::new();
            collect_native_only_threads(unwinder, opts, &mut rendered_threads)?;
            Ok::<_, chronon::Error>(rendered_threads)
        },
        |threads| threads.iter().any(|thread| !thread.frames.is_empty()),
    );
    let frame_count: usize = rendered_threads.iter().map(|t| t.frames.len()).sum();
    tracing::debug!(
        target: "chronon::dump",
        source = source_desc,
        threads = rendered_threads.len(),
        frames = frame_count,
        attempts,
        "native stack trace collected"
    );
    print_native_only_results(out, &rendered_threads, source_desc)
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
    source_desc: &str,
    opts: &DumpOptions,
    python_version: Option<PythonVersion>,
) -> io::Result<()> {
    print_dump_header(out, source_desc)?;

    let filters = display_filters(opts);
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
        threads.sort_by_key(|t| std::cmp::Reverse(t.status.activity_rank()));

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
    source_desc: &str,
) -> io::Result<()> {
    print_dump_header(out, source_desc)?;

    let mut threads: Vec<&RenderedThread> = threads.iter().collect();
    threads.sort_by_key(|t| std::cmp::Reverse(t.status.activity_rank()));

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

#[cfg(test)]
mod tests {
    use super::{display_filters, should_filter_runtime, DumpDisplayOptions, DumpOptions};
    use crate::cli::args::{BaseProfileArgs, NativeTuningArgs, PythonAwareArgs};
    use crate::cli::CaptureOptions;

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
                false,
                false,
            ),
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
        };

        assert!(should_filter_runtime(&opts));
    }

    #[test]
    fn runtime_filter_does_not_apply_in_native_only_mode() {
        let opts = DumpOptions {
            display: DumpDisplayOptions::default(),
            capture: CaptureOptions {
                native_only: true,
                ..Default::default()
            },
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
}

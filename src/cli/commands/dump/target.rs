//! Dump target and core-file dispatch.

use std::io::{self, Write};

use chronon::ProfilingMode;
use colored::Colorize;

#[cfg(target_os = "linux")]
use crate::cli::output::{error_chain_summary, warn_with};
use crate::cli::output::{fatal_with, symbols, CliDiagnostic};
use crate::cli::CoreLibMethod;

use super::live::{dump_descendants, dump_live_pid, TargetRole};
#[cfg(target_os = "linux")]
use super::live::{finish_dump_report, handle_dump_collection_error};
#[cfg(target_os = "linux")]
use super::model::{core_file_cmdline, trace_unwinder_initialized, DumpHeader};
#[cfg(target_os = "linux")]
use super::render::CollectNativeDump;
use super::{DumpFormat, DumpOptions, DumpTarget};

pub(super) fn dispatch_dump(
    out: &mut impl Write,
    target: Result<DumpTarget, CliDiagnostic>,
    lib_method: &CoreLibMethod,
    opts: &DumpOptions,
) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    let _ = lib_method;
    let config = opts.capture.to_unwinder_config(ProfilingMode::All);
    let target = target.unwrap_or_else(|diagnostic| fatal_with(diagnostic));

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
            if matches!(opts.display.format, DumpFormat::Text) {
                writeln!(
                    out,
                    "{} Opening core file: {}",
                    symbols::BULLET.cyan(),
                    core_path.display().to_string().yellow().bold()
                )?;
            }

            #[cfg(target_os = "linux")]
            {
                use crate::profiler::dump::{dump_core_file, CoreDumpError};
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
                let mut native_collector = CollectNativeDump { opts };
                let result = dump_core_file(
                    &core_path,
                    method,
                    opts.capture.stack_mode(),
                    config,
                    opts.display.syscalls,
                    &mut native_collector,
                    &mut |error| {
                        warn_with(
                            CliDiagnostic::warning(
                                "Python-aware core unwinding failed, so Chronon will fall back to pure native core unwinding.",
                            )
                            .cause(error_chain_summary(&error)),
                        );
                    },
                    &mut |event| match event {
                        crate::profiler::dump::DumpLifecycleEvent::PythonVersion(version) => {
                            trace_unwinder_initialized(&header, version);
                        }
                        crate::profiler::dump::DumpLifecycleEvent::ReadyToCollect => {}
                        crate::profiler::dump::DumpLifecycleEvent::WaitingForThreadStops(_) => {}
                    },
                    &mut crate::cli::syscall::warn_dump_issue,
                );
                match result {
                    Ok(report) => {
                        finish_dump_report(
                            out,
                            0,
                            report,
                            &header,
                            opts,
                            TargetRole::Primary,
                        )
                        .map(|_| ())
                    }
                    Err(CoreDumpError::PythonOpen(error)) => fatal_with(
                        CliDiagnostic::error(format!(
                            "Chronon couldn't open core file `{}`.",
                            core_path.display()
                        ))
                        .cause(error_chain_summary(&error))
                        .fix("Check that the core-file path is correct and readable."),
                    ),
                    Err(CoreDumpError::HybridOpen(error)) => fatal_with(
                        CliDiagnostic::error(format!(
                            "Chronon couldn't open core file `{}` for hybrid analysis.",
                            core_path.display()
                        ))
                        .cause(error_chain_summary(&error))
                        .fix("Check that the core file and matching binaries are present and readable."),
                    ),
                    Err(CoreDumpError::NativeOpen(error)) => fatal_with(
                        CliDiagnostic::error(format!(
                            "Chronon couldn't open core file `{}` for native-only analysis.",
                            core_path.display()
                        ))
                        .cause(error_chain_summary(&error))
                        .fix("Check that the core-file path is correct and readable, and that any companion binaries are still available."),
                    ),
                    Err(CoreDumpError::Initialize(error)) => fatal_with(
                        CliDiagnostic::error(format!(
                            "Chronon opened core file `{}`, but analysis could not be initialized.",
                            core_path.display()
                        ))
                        .cause(error_chain_summary(&error))
                        .fix("Make sure the core file matches the target binaries and Python runtime."),
                    ),
                    Err(CoreDumpError::Collect(error)) => {
                        let _ = handle_dump_collection_error(
                            TargetRole::Primary,
                            0,
                            opts,
                            error,
                        );
                        Ok(())
                    }
                }
            }

            #[cfg(target_os = "macos")]
            {
                fatal_with(
                    CliDiagnostic::error("Core-file analysis is only supported on Linux.")
                        .fix("Use `chronon dump --pid <PID>` on this platform, or analyze the core file on Linux."),
                );
            }
        }
    }
}

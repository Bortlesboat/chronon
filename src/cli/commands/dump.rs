//! Dump command implementation.

use std::path::PathBuf;

use colored::Colorize;

#[cfg(target_os = "linux")]
use chronon::{CoreFileUnwinder, RemoteUnwinder};
use chronon::{ProfilingMode, ThreadSelection, UnwinderConfig};

use crate::cli::commands::dump_locals::format_frame_locals;
use crate::cli::formatter::FrameFormatter;
use crate::cli::output::{
    fatal, fatal_error, print_incomplete_warning, print_interpreter_header, print_no_frames,
    print_thread_header, symbols, warn,
};
use crate::cli::source::SourceProvider;
use crate::cli::unwinder::{AnyUnwinder, InitUnwinder, UninitUnwinder};
use crate::cli::CoreLibMethod;

const DUMP_MAX_ITERATIONS: u32 = 1024;

/// Display settings for dump command.
#[derive(Debug, Clone, Copy, Default)]
pub struct DumpDisplayOptions {
    /// Disable source code display.
    pub no_source: bool,
    /// Show locals for Python frames.
    pub locals: bool,
}

pub struct DumpOptions {
    pub display: DumpDisplayOptions,
    pub profiling: crate::cli::ProfilingFlags,
}
pub fn run(
    pid: Option<i32>,
    core: Option<PathBuf>,
    #[allow(unused)] lib_method: &CoreLibMethod,
    opts: &DumpOptions,
) {
    use chronon::{DebugConfig, NativeUnwindConfig, ProfilingConfig, PythonUnwindConfig};

    let config = UnwinderConfig {
        profiling: ProfilingConfig {
            mode: ProfilingMode::All,
            blocking: opts.profiling.blocking,
            ..Default::default()
        },
        native: NativeUnwindConfig {
            enabled: opts.profiling.native,
            ..Default::default()
        },
        python: PythonUnwindConfig {
            gc: !opts.profiling.no_gc,
            opcodes: true,
            locals: opts.display.locals,
            ..Default::default()
        },
        debug: DebugConfig::default(),
    };

    if let (Some(p), None) = (pid, core.as_ref()) {
        if !chronon::is_python_process(p) {
            fatal(format!(
                "Process {p} does not appear to be a Python process"
            ));
        }

        let unwinder = AnyUnwinder::create(p, opts.profiling.native, config)
            .unwrap_or_else(|e| fatal_error("Failed to create unwinder", e));
        let mut unwinder = unwinder
            .init(ThreadSelection::AllThreads)
            .unwrap_or_else(|e| fatal_error("Failed to initialize unwinder", e));
        let source_desc = format!("PID {p}");
        run_dump(&mut unwinder, &source_desc, opts);
        return;
    }

    match (pid, core) {
        (None, Some(core_path)) => {
            println!(
                "{} Opening core file: {}",
                symbols::BULLET.cyan(),
                core_path.display().to_string().yellow().bold()
            );

            #[cfg(target_os = "linux")]
            {
                use chronon::LibDiscoveryMethod;

                let method = match lib_method {
                    CoreLibMethod::Auto => LibDiscoveryMethod::Auto,
                    CoreLibMethod::Rendezvous => LibDiscoveryMethod::Rendezvous,
                    CoreLibMethod::NtFile => LibDiscoveryMethod::NtFile,
                };

                let source_desc = format!("core file {}", core_path.display());

                if opts.profiling.native {
                    let mut unwinder =
                        CoreFileUnwinder::from_core_file_with_native(&core_path, method)
                            .unwrap_or_else(|e| fatal_error("Failed to open core file", e));
                    // Apply config before initializing the native unwinder so native settings take effect.
                    unwinder.apply_config(config);
                    let unwinder = unwinder
                        .into_native()
                        .unwrap_or_else(|e| fatal_error("Failed to init native unwinder", e));
                    let mut unwinder = unwinder
                        .init(ThreadSelection::AllThreads)
                        .unwrap_or_else(|e| fatal_error("Failed to initialize unwinder", e));
                    run_dump(&mut unwinder, &source_desc, opts);
                } else {
                    let mut unwinder = RemoteUnwinder::from_core_file(&core_path, method)
                        .unwrap_or_else(|e| fatal_error("Failed to open core file", e));
                    unwinder.apply_config(config);
                    let mut unwinder = unwinder
                        .init(ThreadSelection::AllThreads)
                        .unwrap_or_else(|e| fatal_error("Failed to initialize unwinder", e));
                    run_dump(&mut unwinder, &source_desc, opts);
                }
            }

            #[cfg(not(target_os = "linux"))]
            {
                fatal("Core file analysis is only supported on Linux");
            }
        }
        (None, None) => {
            fatal("Either --pid or --core must be specified");
        }
        (Some(_), Some(_)) => {
            unreachable!("--pid and --core are mutually exclusive")
        }
        _ => unreachable!(),
    }
}

fn run_dump<U: InitUnwinder>(unwinder: &mut U, source_desc: &str, opts: &DumpOptions) {
    let mut result = Vec::new();
    let mut found_complete = false;

    for attempt in 0..DUMP_MAX_ITERATIONS {
        match unwinder.get_stack_trace() {
            Ok(r) => {
                let has_frames = r
                    .iter()
                    .any(|interp| interp.threads.iter().any(|t| !t.stack.is_empty()));

                if has_frames {
                    result = r;
                    found_complete = true;
                    break;
                }
                result = r;
            }
            Err(e) => {
                if attempt == DUMP_MAX_ITERATIONS - 1 {
                    fatal_error(
                        &format!("Getting stack trace after {DUMP_MAX_ITERATIONS} attempts"),
                        e,
                    );
                }
            }
        }
    }

    if !found_complete {
        warn(&format!(
            "No complete stack trace found after {DUMP_MAX_ITERATIONS} attempts"
        ));
    }

    print_results(&result, source_desc, opts);
}

fn print_results(result: &[chronon::InterpreterResult], source_desc: &str, opts: &DumpOptions) {
    println!(
        "\n{} Stack dump for {}",
        symbols::BULLET.cyan(),
        source_desc.yellow().bold()
    );

    let filter_runtime = !opts.profiling.show_python_runtime && opts.profiling.native;
    let mut source_provider = SourceProvider::new();
    let mut formatter = if opts.display.no_source {
        FrameFormatter::new().with_filter_python_runtime(filter_runtime)
    } else {
        FrameFormatter::new()
            .with_source(&mut source_provider)
            .with_filter_python_runtime(filter_runtime)
    };

    for interp in result {
        print_interpreter_header(interp.interpreter_id);

        for thread in &interp.threads {
            print_thread_header(thread.thread_id, thread.status);

            if thread.stack.is_empty() {
                print_no_frames();
            } else {
                let visible_indices: Vec<usize> = thread
                    .stack
                    .iter()
                    .enumerate()
                    .filter(|(_, frame)| {
                        !FrameFormatter::should_skip_frame_with_filter(frame, filter_runtime)
                    })
                    .map(|(idx, _)| idx)
                    .collect();

                if visible_indices.is_empty() {
                    print_no_frames();
                } else {
                    let mut rendered_index = 0usize;
                    let mut next_visible_idx = 0usize;
                    let mut python_locals_index = 0usize;
                    let all_python_locals = thread.python_frame_locals.as_ref();

                    for (frame_idx, frame) in thread.stack.iter().enumerate() {
                        let mut locals_for_frame = None;
                        if let Some(py_frame) = frame.as_python() {
                            if !py_frame.is_synthetic() {
                                locals_for_frame = all_python_locals
                                    .and_then(|locals| locals.get(python_locals_index));
                                python_locals_index += 1;
                            }
                        }

                        let is_visible =
                            visible_indices.get(next_visible_idx).copied() == Some(frame_idx);
                        if !is_visible {
                            continue;
                        }

                        let is_last = next_visible_idx + 1 == visible_indices.len();
                        println!(
                            "{}",
                            formatter.format_stack_frame(rendered_index, &frame, is_last)
                        );
                        if opts.display.locals {
                            if let Some(frame_locals) = locals_for_frame {
                                for line in format_frame_locals(frame_locals, is_last) {
                                    println!("{line}");
                                }
                            }
                        }

                        rendered_index += 1;
                        next_visible_idx += 1;
                    }
                }
            }

            if let Some(ref reason) = thread.incomplete_reason {
                print_incomplete_warning(reason);
            }
        }
    }

    println!();
}

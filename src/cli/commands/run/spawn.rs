use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use colored::Colorize;

use chronon::ThreadSelection;

use crate::cli::output::{fatal, fatal_error, symbols};
use crate::cli::unwinder::{AnyUnwinder, InitUnwinder, UninitUnwinder};

use super::{
    config, lifecycle, run_profiling_loop, ProfilingSession, RunConfig,
    NON_PYTHON_INIT_TIMEOUT, PYTHON_INIT_POLL_INTERVAL, PYTHON_INIT_TIMEOUT,
};

pub(super) fn run_spawn(
    command: &[String],
    target_rate: u64,
    running: Arc<AtomicBool>,
    config: &RunConfig,
) {
    let executable = command[0].clone();
    let args = command[1..].to_vec();

    if config.opts.profiling.native_only && config.opts.mode.requires_python() {
        fatal(format!(
            "--native-only cannot be used with --mode {}. \
             GIL and exception modes require a Python process.",
            config.opts.mode.name()
        ));
    }

    let python_hint = if config.opts.profiling.native_only {
        false
    } else {
        config::resolve_executable(&executable)
            .is_some_and(|path| config::binary_has_python_marker(&path))
    };

    let display_cmd = if args.is_empty() {
        executable.clone()
    } else {
        format!("{} {}", executable, args.join(" "))
    };

    println!(
        "{} Running: {}",
        symbols::BULLET.cyan(),
        display_cmd.yellow().bold()
    );

    let mut child = Command::new(&executable)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap_or_else(|err| fatal(format!("Failed to spawn '{executable}': {err}")));
    let pid = child.id() as i32;

    println!(
        "{} Attaching to process {}...",
        symbols::BULLET.cyan(),
        pid.to_string().yellow().bold()
    );

    let mode = config::get_profiling_mode(&config.format, &config.opts);
    let unwinder_config = config::create_unwinder_config(mode, &config.opts);

    let uninit_unwinder = if config.opts.profiling.native_only {
        #[cfg(feature = "native")]
        {
            std::thread::sleep(Duration::from_millis(50));
            lifecycle::check_early_exit(&mut child, "immediately");

            match AnyUnwinder::create_native_only(pid, mode) {
                Ok(unwinder) => unwinder,
                Err(err) => {
                    lifecycle::kill_child(&mut child);
                    fatal_error("Failed to create native unwinder", err);
                }
            }
        }

        #[cfg(not(feature = "native"))]
        {
            lifecycle::kill_child(&mut child);
            fatal(
                "--native-only requires the `native` feature. \
                 Rebuild with the `native` feature enabled."
                    .to_string(),
            );
        }
    } else {
        let probe_timeout = if python_hint {
            PYTHON_INIT_TIMEOUT
        } else {
            NON_PYTHON_INIT_TIMEOUT
        };
        let deadline = Instant::now() + probe_timeout;
        let mut last_python_err = None;
        let mut python_unwinder = None;

        while Instant::now() < deadline {
            lifecycle::check_early_exit(&mut child, "during startup");

            match AnyUnwinder::create(pid, config.opts.profiling.native, unwinder_config) {
                Ok(unwinder) => {
                    python_unwinder = Some(unwinder);
                    break;
                }
                Err(err) => {
                    last_python_err = Some(err);
                    std::thread::sleep(PYTHON_INIT_POLL_INTERVAL);
                }
            }
        }

        if let Some(unwinder) = python_unwinder {
            unwinder
        } else {
            if config.opts.mode.requires_python() {
                lifecycle::kill_child(&mut child);
                let message = if python_hint {
                    format!(
                        "Command '{}' does not appear to start a Python process. \
                         --mode {} requires a Python process.",
                        executable,
                        config.opts.mode.name()
                    )
                } else {
                    format!(
                        "Command '{}' is not a Python process. \
                         --mode {} requires a Python process.",
                        executable,
                        config.opts.mode.name()
                    )
                };
                if let Some(err) = last_python_err {
                    fatal_error(&message, err);
                }
                fatal(message);
            }

            if !config.opts.profiling.native {
                lifecycle::kill_child(&mut child);
                let message = if python_hint {
                    format!(
                        "Command '{executable}' did not expose Python runtime debug offsets. \
                         Use --native to profile native processes, or --native-only to skip Python probing."
                    )
                } else {
                    format!(
                        "Command '{executable}' is not a Python process. \
                         Use --native to profile native processes, or --native-only to skip Python detection entirely."
                    )
                };
                fatal(message);
            }

            #[cfg(feature = "native")]
            {
                let fallback_message = if python_hint {
                    "Python runtime was not discovered in time. Falling back to native-only profiling."
                } else {
                    "Target does not appear to be Python. Falling back to native-only profiling."
                };
                eprintln!("{} {fallback_message}", "Warning:".yellow().bold());

                match AnyUnwinder::create_native_only(pid, mode) {
                    Ok(unwinder) => unwinder,
                    Err(err) => {
                        lifecycle::kill_child(&mut child);
                        fatal_error("Failed to create native unwinder", err);
                    }
                }
            }

            #[cfg(not(feature = "native"))]
            {
                lifecycle::kill_child(&mut child);
                let native_feature_message = if python_hint {
                    format!(
                        "Command '{executable}' did not expose Python runtime debug offsets. \
                         Build with the `native` feature to profile non-Python binaries."
                    )
                } else {
                    format!(
                        "Command '{executable}' is not a Python process. \
                         Build with the `native` feature to profile non-Python binaries."
                    )
                };
                fatal(native_feature_message);
            }
        }
    };

    let mut unwinder = match uninit_unwinder.init(ThreadSelection::AllThreads) {
        Ok(unwinder) => unwinder,
        Err(err) => {
            lifecycle::kill_child(&mut child);
            fatal_error("Failed to initialize unwinder", err);
        }
    };

    if config.opts.mode.requires_exception_detection() && !unwinder.supports_exception_detection() {
        lifecycle::kill_child(&mut child);
        fatal(
            "Exception profiling mode requires Python 3.15 or later.\n\
             The target process does not support exception detection."
                .to_string(),
        );
    }

    println!(
        "{} {}",
        symbols::BULLET.green(),
        "Profiling (Ctrl-C to stop)...".green().bold()
    );

    let tracker_handle = if config.subprocesses {
        lifecycle::start_subprocess_tracker(pid, running.clone(), config)
    } else {
        None
    };

    let session = ProfilingSession {
        pid,
        target_rate,
        running,
        config,
    };

    let result = run_profiling_loop(&mut unwinder, &session);

    drop(unwinder);
    lifecycle::kill_child(&mut child);
    drop(tracker_handle);

    if let Err(err) = result {
        fatal(format!("Profiling failed: {err}"));
    }
}

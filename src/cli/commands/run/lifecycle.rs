use std::process::Child;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};

use colored::Colorize;

use crate::cli::output::{fatal, symbols};
use crate::subprocess_tracker;

use super::RunConfig;

pub(super) struct TrackerGuard {
    handle: Option<std::thread::JoinHandle<Vec<(i32, std::process::Child)>>>,
    shutdown_tx: Option<Sender<()>>,
}

impl TrackerGuard {
    fn new(
        handle: std::thread::JoinHandle<Vec<(i32, std::process::Child)>>,
        shutdown_tx: Sender<()>,
    ) -> Self {
        Self {
            handle: Some(handle),
            shutdown_tx: Some(shutdown_tx),
        }
    }
}

impl Drop for TrackerGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }

        let Some(handle) = self.handle.take() else {
            return;
        };

        match handle.join() {
            Ok(children) => subprocess_tracker::wait_for_children(children),
            Err(_) => {
                eprintln!(
                    "{} Subprocess tracker thread panicked",
                    "Warning:".yellow().bold()
                );
            }
        }
    }
}

pub(super) fn start_subprocess_tracker(
    pid: i32,
    running: Arc<AtomicBool>,
    config: &RunConfig,
) -> Option<TrackerGuard> {
    let sub_config = subprocess_tracker::SubprocessConfig {
        output: config.output.clone(),
        format_name: config.format.cli_name().to_string(),
        rate: config.rate_str.clone(),
        mode_name: config.opts.mode.name().to_string(),
        native: config.opts.profiling.native,
        native_only: config.opts.profiling.native_only,
        show_python_runtime: config.opts.profiling.show_python_runtime,
        binary_compression: config.opts.binary_compression,
        no_gc: config.opts.profiling.no_gc,
        blocking: config.opts.profiling.blocking,
        opcodes: config.opts.opcodes,
        gecko_skip_idle: config.opts.gecko_skip_idle,
        show_stats: config.show_stats,
        poll_interval_ms: config.poll_interval_ms,
    };

    println!(
        "{} Subprocess tracking {}",
        symbols::BULLET.magenta(),
        "enabled".magenta().bold()
    );

    let (shutdown_tx, shutdown_rx) = std::sync::mpsc::channel();
    match subprocess_tracker::spawn_tracker(pid, running, shutdown_rx, sub_config) {
        Ok(handle) => Some(TrackerGuard::new(handle, shutdown_tx)),
        Err(err) => {
            eprintln!(
                "{} Failed to start subprocess tracker thread: {}",
                "Warning:".yellow().bold(),
                err
            );
            None
        }
    }
}

pub(super) fn kill_child(child: &mut Child) {
    let _ = child.kill();
    reap_child(child);
}

pub(super) fn check_early_exit(child: &mut Child, context: &str) {
    let pid = child.id() as i32;
    if is_process_gone(pid) {
        let status = child.try_wait().ok().flatten();
        reap_child(child);
        match status {
            Some(status) => fatal(format!("Process exited {context} with status: {status}")),
            None => fatal(format!("Process exited {context}")),
        }
    }
}

pub(super) fn is_process_gone(pid: i32) -> bool {
    #[cfg(target_os = "linux")]
    {
        let mut tasks = match std::fs::read_dir(format!("/proc/{pid}/task")) {
            Ok(tasks) => tasks,
            Err(err) => return matches!(err.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)),
        };

        let mut saw_leader = false;
        for entry in &mut tasks {
            let Ok(entry) = entry else {
                continue;
            };
            let file_name = entry.file_name();
            let Some(file_name) = file_name.to_str() else {
                continue;
            };
            let Ok(tid) = file_name.parse::<i32>() else {
                continue;
            };
            if tid != pid {
                return false;
            }
            saw_leader = true;
        }

        if !saw_leader {
            return true;
        }

        let stat = match std::fs::read(format!("/proc/{pid}/task/{pid}/stat")) {
            Ok(stat) => stat,
            Err(err) => return matches!(err.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)),
        };

        let Some(close_paren) = stat.iter().rposition(|&byte| byte == b')') else {
            return false;
        };
        let Some(&state) = stat.get(close_paren + 2) else {
            return false;
        };

        matches!(state, b'Z' | b'X' | b'x')
    }

    #[cfg(target_os = "macos")]
    {
        !chronon_process::process::macos::process_exists(pid)
    }
}

const PROCESS_GONE_PROBE_INTERVAL: Duration = Duration::from_millis(100);

pub(super) fn should_confirm_process_exit(last_probe: &mut Option<Instant>) -> bool {
    match last_probe {
        Some(last) if last.elapsed() < PROCESS_GONE_PROBE_INTERVAL => false,
        _ => {
            *last_probe = Some(Instant::now());
            true
        }
    }
}

pub(super) fn error_needs_exit_confirmation(error: &chronon_process::Error) -> bool {
    error.is_process_gone() || error.os_error_code() == Some(libc::ENOENT)
}

fn reap_child(child: &mut Child) {
    #[cfg(target_os = "linux")]
    {
        chronon_suspend::reap_process(child.id() as i32, Duration::from_secs(5));
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = child.wait();
    }
}

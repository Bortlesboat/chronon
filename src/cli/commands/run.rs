//! Run command implementation - profile a process.
//!
//! Can either attach to a running process (--pid) or spawn and profile a new one.
//! Detects Python vs native binaries by checking the ELF/Mach-O on disk for the
//! `PyRuntime` section before spawning.

use std::io::{IsTerminal, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use colored::Colorize;

use chronon::stats::{ErrorStatsFormatter, SampleErrorKind};
use chronon::{ThreadSelection, UnwinderConfig};
use chronon_formats::output::format_sample_rate;

use crate::cli::output::{fatal, fatal_error, symbols, warn};
use crate::cli::unwinder::{AnyUnwinder, InitUnwinder, InitializedAnyUnwinder, UninitUnwinder};
use crate::cli::{collector_factory, OutputFormat, ProfileMode};
use chronon_formats::collectors::Collector;

use crate::control::{self, ControlChannel, ControlCommand};
use crate::subprocess_tracker;

struct TrackerGuard {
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

/// Nanoseconds per second for rate calculations.
const NANOS_PER_SECOND: u64 = 1_000_000_000;

/// Microseconds per second for interval calculations.
const MICROS_PER_SECOND: u64 = 1_000_000;

/// Get the profiling mode, using `ProfilingMode::All` for Gecko format to capture thread status.
fn get_profiling_mode(format: &OutputFormat, opts: &RunOptions) -> chronon::ProfilingMode {
    match format {
        OutputFormat::Gecko => chronon::ProfilingMode::All,
        _ => opts.mode.to_profiling_mode(),
    }
}

/// Create unwinder configuration with standard settings.
fn create_unwinder_config(mode: chronon::ProfilingMode, opts: &RunOptions) -> UnwinderConfig {
    use chronon::{DebugConfig, NativeUnwindConfig, ProfilingConfig, PythonUnwindConfig};

    UnwinderConfig {
        profiling: ProfilingConfig {
            mode,
            blocking: opts.profiling.blocking,
            skip_non_matching_threads: !matches!(mode, chronon::ProfilingMode::All),
            ..Default::default()
        },
        native: NativeUnwindConfig {
            enabled: opts.profiling.native,
            include_native_threads: opts.profiling.native_all_threads,
            ..Default::default()
        },
        python: PythonUnwindConfig {
            gc: !opts.profiling.no_gc,
            opcodes: opts.opcodes,
            cache_frames: true,
            ..Default::default()
        },
        debug: DebugConfig {
            collect_stats: true,
            ..Default::default()
        },
    }
}

/// Options for run command.
pub struct RunOptions {
    pub mode: ProfileMode,
    pub binary_compression: bool,
    pub profiling: crate::cli::ProfilingFlags,
    pub opcodes: bool,
    /// Skip idle threads in Gecko output.
    pub gecko_skip_idle: bool,
}

/// Full configuration for a profiling run, combining output settings with runtime options.
pub struct RunConfig {
    pub output: String,
    pub format: OutputFormat,
    pub duration: u64,
    pub rate_str: String,
    /// Control channel spec (e.g. "fifo:/tmp/chronon-ctl").
    pub control: Option<String>,
    /// Show detailed error statistics after profiling.
    pub show_stats: bool,
    /// Track subprocesses recursively.
    pub subprocesses: bool,
    /// Subprocess discovery polling interval in milliseconds.
    pub poll_interval_ms: u64,
    pub opts: RunOptions,
}

/// Threshold above which we warn about overhead (100 kHz)
const HIGH_RATE_THRESHOLD: u64 = 100_000;

/// Warn users about high overhead configurations
fn warn_high_overhead_config(target_rate: u64, opts: &RunOptions) {
    let is_high_rate = target_rate == 0 || target_rate > HIGH_RATE_THRESHOLD;

    if !is_high_rate {
        return;
    }

    let rate_desc = if target_rate == 0 {
        "maximum".to_string()
    } else {
        format_rate(target_rate)
    };

    if opts.profiling.native && opts.profiling.blocking {
        eprintln!(
            "{} Using --native --blocking at {} sample rate may cause ~75% slowdown on target process.",
            "Warning:".yellow().bold(),
            rate_desc
        );
        eprintln!("         Consider using -r 50k or lower to reduce overhead.\n");
    } else if opts.profiling.blocking {
        eprintln!(
            "{} Using --blocking at {} sample rate may cause ~90% slowdown on target process.",
            "Warning:".yellow().bold(),
            rate_desc
        );
        eprintln!("         Consider using -r 100k or lower to reduce overhead.\n");
    } else if opts.profiling.native {
        eprintln!(
            "{} Using --native at {} sample rate may cause ~75% slowdown on target process.",
            "Warning:".yellow().bold(),
            rate_desc
        );
        eprintln!("         Consider using -r 100k or lower to reduce overhead.\n");
    }
}

/// Resolve a command name to its full path using `$PATH`.
///
/// If the name already contains a path separator, it is returned as-is
/// (assuming it's an absolute or relative path). Otherwise, `$PATH` is
/// searched for a matching executable.
fn resolve_executable(name: &str) -> Option<std::path::PathBuf> {
    let path = Path::new(name);
    // Already a path (absolute or relative with directory component)
    if path.components().count() > 1 {
        return if path.exists() {
            Some(path.to_path_buf())
        } else {
            None
        };
    }
    // Search $PATH
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
}

#[cfg(target_os = "linux")]
fn binary_has_python_marker(path: &Path) -> bool {
    chronon_process::startup::linux::file_is_python_binary(path)
}

#[cfg(target_os = "macos")]
fn binary_has_python_marker(path: &Path) -> bool {
    chronon_process::startup::macos::file_is_python_binary(path)
}

/// Maximum time to wait for Python debug offsets to become available after spawn.
const PYTHON_INIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Short probe window for binaries that do not look like Python on disk.
///
/// This still allows wrapper executables (scripts/shims/launchers) to `exec`
/// into Python shortly after spawn, without imposing the full 30s wait.
const NON_PYTHON_INIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Interval between retries when waiting for Python to initialize.
const PYTHON_INIT_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Sample rate parser for CLI input.
///
/// Accepted values:
/// - `0` or `max` for unthrottled sampling
/// - numeric Hz values like `1000`, `500hz`
/// - `k`/`khz` suffixes like `10k`, `10khz`
/// - `m` suffix like `1m`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SampleRate(u64);

impl SampleRate {
    #[inline]
    fn hz(self) -> u64 {
        self.0
    }
}

impl FromStr for SampleRate {
    type Err = String;

    fn from_str(rate_str: &str) -> Result<Self, Self::Err> {
        let rate_str = rate_str.trim().to_lowercase();
        if rate_str == "0" || rate_str == "max" || rate_str.is_empty() {
            return Ok(Self(0));
        }

        let (num_part, multiplier) = if rate_str.ends_with("khz") {
            (&rate_str[..rate_str.len() - 3], 1000u64)
        } else if rate_str.ends_with("hz") {
            (&rate_str[..rate_str.len() - 2], 1u64)
        } else if rate_str.ends_with('k') {
            (&rate_str[..rate_str.len() - 1], 1000u64)
        } else if rate_str.ends_with('m') {
            (&rate_str[..rate_str.len() - 1], 1_000_000u64)
        } else {
            (rate_str.as_str(), 1u64)
        };

        if num_part.is_empty() {
            return Err(format!("Invalid sample rate: '{rate_str}'"));
        }

        let value = num_part
            .parse::<u64>()
            .map_err(|_| format!("Invalid sample rate: '{rate_str}'"))?;
        value
            .checked_mul(multiplier)
            .map(Self)
            .ok_or_else(|| format!("Sample rate too large: '{rate_str}'"))
    }
}

/// Parse rate string like "100", "1k", "10k", "100k", "1m"
fn parse_rate(rate_str: &str) -> Result<u64, String> {
    SampleRate::from_str(rate_str).map(SampleRate::hz)
}

/// Calculate the sample interval from the target rate.
fn calculate_sample_interval(target_rate: u64) -> Option<Duration> {
    if target_rate > 0 {
        Some(Duration::from_nanos(NANOS_PER_SECOND / target_rate))
    } else {
        None
    }
}

pub fn run(pid: Option<i32>, command: &[String], config: &RunConfig) {
    if matches!(config.format, OutputFormat::Gecko)
        && !matches!(config.opts.mode, ProfileMode::Wall)
    {
        fatal(
            "--format gecko is incompatible with --mode. \
             Gecko output currently captures with --mode all; \
             remove --mode or use a different format."
                .to_string(),
        );
    }

    let target_rate = match parse_rate(&config.rate_str) {
        Ok(rate) => rate,
        Err(err) => fatal(err),
    };

    warn_high_overhead_config(target_rate, &config.opts);

    if pid.is_none() && command.is_empty() {
        fatal("Either --pid or a command to run must be specified".to_string());
    }

    if pid.is_some() && !command.is_empty() {
        fatal("Cannot specify both --pid and a command".to_string());
    }

    let running = Arc::new(AtomicBool::new(true));
    if let Err(e) = ctrlc::set_handler({
        let running = running.clone();
        move || running.store(false, Ordering::SeqCst)
    }) {
        eprintln!(
            "{} Failed to set Ctrl-C handler: {}",
            "Warning:".yellow().bold(),
            e
        );
    }

    if let Some(target_pid) = pid {
        run_attach(target_pid, target_rate, running, config);
    } else {
        run_spawn(command, target_rate, running, config);
    }
}
fn run_attach(pid: i32, target_rate: u64, running: Arc<AtomicBool>, config: &RunConfig) {
    let mode = get_profiling_mode(&config.format, &config.opts);

    // --native-only: skip Python detection entirely, go straight to native-only
    if config.opts.profiling.native_only {
        if config.opts.mode.requires_python() {
            fatal(format!(
                "--native-only cannot be used with --mode {}. \
                 GIL and exception modes require a Python process.",
                config.opts.mode.name()
            ));
        }

        #[cfg(feature = "native")]
        {
            println!(
                "{} Attaching to process {} (native-only mode)...",
                symbols::BULLET.cyan(),
                pid.to_string().yellow().bold()
            );

            let unwinder = AnyUnwinder::create_native_only(pid, mode)
                .unwrap_or_else(|e| fatal_error("Failed to create native unwinder", e));
            let mut unwinder = unwinder
                .init(ThreadSelection::AllThreads)
                .unwrap_or_else(|e| fatal_error("Failed to initialize native unwinder", e));

            println!(
                "{} {}",
                symbols::BULLET.green(),
                "Successfully attached (native-only mode)!".green().bold()
            );

            return run_profiling_session(pid, target_rate, running, config, &mut unwinder);
        }

        #[cfg(not(feature = "native"))]
        fatal(
            "--native-only requires the `native` feature. \
             Rebuild with the `native` feature enabled."
                .to_string(),
        );
    }

    let is_python = chronon::is_python_process(pid);

    if !is_python {
        // Reject Python-specific modes for non-Python processes
        if config.opts.mode.requires_python() {
            fatal(format!(
                "Process {pid} is not a Python process. \
                 --mode {} requires a Python process.",
                config.opts.mode.name()
            ));
        }

        if !config.opts.profiling.native {
            fatal(format!(
                "Process {pid} is not a Python process. \
                 Use --native to profile native processes, or --native-only to skip Python detection entirely."
            ));
        }

        #[cfg(feature = "native")]
        {
            eprintln!(
                "{} Process {} is not a Python process. Falling back to native-only profiling.",
                "Warning:".yellow().bold(),
                pid
            );

            println!(
                "{} Attaching to process {} (native mode)...",
                symbols::BULLET.cyan(),
                pid.to_string().yellow().bold()
            );

            let unwinder = AnyUnwinder::create_native_only(pid, mode)
                .unwrap_or_else(|e| fatal_error("Failed to create native unwinder", e));
            let mut unwinder = unwinder
                .init(ThreadSelection::AllThreads)
                .unwrap_or_else(|e| fatal_error("Failed to initialize native unwinder", e));

            println!(
                "{} {}",
                symbols::BULLET.green(),
                "Successfully attached (native-only mode)!".green().bold()
            );

            return run_profiling_session(pid, target_rate, running, config, &mut unwinder);
        }

        #[cfg(not(feature = "native"))]
        fatal(format!(
            "Process {pid} is not a Python process. \
             Build with the `native` feature to enable native-only profiling."
        ));
    }

    println!(
        "{} Attaching to Python process {}...",
        symbols::BULLET.cyan(),
        pid.to_string().yellow().bold()
    );

    let unwinder_config = create_unwinder_config(mode, &config.opts);

    let unwinder = AnyUnwinder::create(pid, config.opts.profiling.native, unwinder_config)
        .unwrap_or_else(|e| fatal_error("Failed to create unwinder", e));
    let mut unwinder = unwinder
        .init(ThreadSelection::AllThreads)
        .unwrap_or_else(|e| fatal_error("Failed to initialize unwinder", e));

    // Validate exception mode is supported (requires Python 3.15+)
    if config.opts.mode.requires_exception_detection() && !unwinder.supports_exception_detection() {
        fatal(
            "Exception profiling mode requires Python 3.15 or later.\n\
             The target process does not support exception detection."
                .to_string(),
        );
    }

    println!(
        "{} {}",
        symbols::BULLET.green(),
        "Successfully attached!".green().bold()
    );

    run_profiling_session(pid, target_rate, running, config, &mut unwinder);
}

/// Build a [`subprocess_tracker::SubprocessConfig`] from the current run configuration
/// and spawn a background tracker thread.
fn start_subprocess_tracker(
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
        Err(e) => {
            eprintln!(
                "{} Failed to start subprocess tracker thread: {}",
                "Warning:".yellow().bold(),
                e
            );
            None
        }
    }
}

/// Print profiling messages and run the sampling loop.
fn run_profiling_session(
    pid: i32,
    target_rate: u64,
    running: Arc<AtomicBool>,
    config: &RunConfig,
    unwinder: &mut InitializedAnyUnwinder,
) {
    let rate_msg = if target_rate > 0 {
        format!(" at {}", format_rate(target_rate))
    } else {
        " at max speed".to_string()
    };

    if config.duration > 0 {
        println!(
            "{} Profiling for {} seconds{} (Ctrl-C to stop early)...",
            symbols::BULLET.blue(),
            config.duration.to_string().yellow().bold(),
            rate_msg.cyan()
        );
    } else {
        println!(
            "{} Profiling{} until Ctrl-C...",
            symbols::BULLET.blue(),
            rate_msg.cyan()
        );
    }

    let tracker_handle = if config.subprocesses {
        start_subprocess_tracker(pid, running.clone(), config)
    } else {
        None
    };

    let session = ProfilingSession {
        pid,
        target_rate,
        running,
        config,
    };

    let result = run_profiling_loop(unwinder, &session);

    drop(tracker_handle);

    if let Err(e) = result {
        fatal(format!("Profiling failed: {e}"));
    }
}

/// Format rate with appropriate unit (Hz, kHz, MHz)
fn format_rate(rate: u64) -> String {
    if rate >= 1_000_000 {
        format!("{:.1}MHz", rate as f64 / 1_000_000.0)
    } else if rate >= 1000 {
        format!("{:.1}kHz", rate as f64 / 1000.0)
    } else {
        format!("{rate}Hz")
    }
}
fn run_spawn(command: &[String], target_rate: u64, running: Arc<AtomicBool>, config: &RunConfig) {
    let executable = command[0].clone();
    let args = command[1..].to_vec();

    // --native-only: reject Python-specific modes early
    if config.opts.profiling.native_only && config.opts.mode.requires_python() {
        fatal(format!(
            "--native-only cannot be used with --mode {}. \
             GIL and exception modes require a Python process.",
            config.opts.mode.name()
        ));
    }

    // Best-effort static hint (used only to choose the first probing strategy).
    // Final decision is made by probing the live process after spawn, which
    // supports wrapper executables (pyenv/asdf shims, scripts, launchers).
    let python_hint = if config.opts.profiling.native_only {
        false
    } else {
        resolve_executable(&executable).is_some_and(|p| binary_has_python_marker(&p))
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
        .unwrap_or_else(|e| fatal(format!("Failed to spawn '{executable}': {e}")));
    let pid = child.id() as i32;

    println!(
        "{} Attaching to process {}...",
        symbols::BULLET.cyan(),
        pid.to_string().yellow().bold()
    );

    let mode = get_profiling_mode(&config.format, &config.opts);
    let unwinder_config = create_unwinder_config(mode, &config.opts);

    let uninit_unwinder = if config.opts.profiling.native_only {
        #[cfg(feature = "native")]
        {
            // Brief wait for the process to finish loading
            std::thread::sleep(Duration::from_millis(50));
            check_early_exit(&mut child, "immediately");

            match AnyUnwinder::create_native_only(pid, mode) {
                Ok(u) => u,
                Err(e) => {
                    kill_child(&mut child);
                    fatal_error("Failed to create native unwinder", e);
                }
            }
        }

        #[cfg(not(feature = "native"))]
        {
            kill_child(&mut child);
            fatal(
                "--native-only requires the `native` feature. \
                 Rebuild with the `native` feature enabled."
                    .to_string(),
            );
        }
    } else {
        // Probe the live process for Python runtime readiness. Use a long
        // timeout for likely-Python binaries and a short timeout for likely
        // native binaries to avoid long delays on obvious non-Python targets.
        let probe_timeout = if python_hint {
            PYTHON_INIT_TIMEOUT
        } else {
            NON_PYTHON_INIT_TIMEOUT
        };
        let deadline = Instant::now() + probe_timeout;
        let mut last_python_err = None;
        let mut python_unwinder = None;

        while Instant::now() < deadline {
            check_early_exit(&mut child, "during startup");

            match AnyUnwinder::create(pid, config.opts.profiling.native, unwinder_config) {
                Ok(u) => {
                    python_unwinder = Some(u);
                    break;
                }
                Err(e) => {
                    last_python_err = Some(e);
                    std::thread::sleep(PYTHON_INIT_POLL_INTERVAL);
                }
            }
        }

        if let Some(u) = python_unwinder {
            u
        } else {
            if config.opts.mode.requires_python() {
                kill_child(&mut child);
                let msg = if python_hint {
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
                if let Some(e) = last_python_err {
                    fatal_error(&msg, e);
                }
                fatal(msg);
            }

            if !config.opts.profiling.native {
                kill_child(&mut child);
                let msg = if python_hint {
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
                fatal(msg);
            }

            #[cfg(feature = "native")]
            {
                let fallback_msg = if python_hint {
                    "Python runtime was not discovered in time. Falling back to native-only profiling."
                } else {
                    "Target does not appear to be Python. Falling back to native-only profiling."
                };
                eprintln!("{} {fallback_msg}", "Warning:".yellow().bold());

                match AnyUnwinder::create_native_only(pid, mode) {
                    Ok(u) => u,
                    Err(e) => {
                        kill_child(&mut child);
                        fatal_error("Failed to create native unwinder", e);
                    }
                }
            }

            #[cfg(not(feature = "native"))]
            {
                kill_child(&mut child);
                let native_feature_msg = if python_hint {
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
                fatal(native_feature_msg);
            }
        }
    };

    let mut unwinder = match uninit_unwinder.init(ThreadSelection::AllThreads) {
        Ok(u) => u,
        Err(e) => {
            kill_child(&mut child);
            fatal_error("Failed to initialize unwinder", e);
        }
    };

    // Validate exception mode is supported (requires Python 3.15+)
    if config.opts.mode.requires_exception_detection() && !unwinder.supports_exception_detection() {
        kill_child(&mut child);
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
        start_subprocess_tracker(pid, running.clone(), config)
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

    // Detach ptrace before reaping. Dropping the unwinder triggers
    // ProcessController::drop → detach_all(), which cleans up ptrace state
    // including exit events from threads that die during detach.
    drop(unwinder);

    kill_child(&mut child);

    drop(tracker_handle);

    if let Err(e) = result {
        fatal(format!("Profiling failed: {e}"));
    }
}

/// Runtime state for an active profiling session.
struct ProfilingSession<'a> {
    pid: i32,
    target_rate: u64,
    running: Arc<AtomicBool>,
    config: &'a RunConfig,
}

/// Timing parameters for the sampling loop.
struct SampleTiming {
    start_time: Instant,
    start_timestamp_us: u64,
    end_duration: Option<Duration>,
    sample_interval: Option<Duration>,
}

/// Progress update interval - update every 100ms for smooth display
const PROGRESS_UPDATE_INTERVAL: Duration = Duration::from_millis(100);
const STATUS_DOT: &str = "●";

fn format_duration_secs(secs: f64) -> String {
    let clamped = if secs.is_finite() { secs.max(0.0) } else { 0.0 };
    let total_tenths = Duration::from_secs_f64(clamped).as_millis() / 100;
    if total_tenths >= 600 {
        let mins = total_tenths / 600;
        let rem_tenths = total_tenths % 600;
        let rem_secs = rem_tenths / 10;
        let rem_dec = rem_tenths % 10;
        format!("{mins:02}:{rem_secs:02}.{rem_dec}")
    } else {
        let secs_whole = total_tenths / 10;
        let dec = total_tenths % 10;
        format!("{secs_whole:02}.{dec}s")
    }
}

fn animated_status_dot(step: usize) -> colored::ColoredString {
    match step % 4 {
        0 => STATUS_DOT.bright_black(),
        1 => STATUS_DOT.cyan(),
        2 => STATUS_DOT.bright_cyan(),
        _ => STATUS_DOT.cyan(),
    }
}

/// Kill the child process and wait for it to be reaped.
fn kill_child(child: &mut Child) {
    let _ = child.kill();
    reap_child(child);
}

/// If the target process has already exited, reap it and abort with a fatal
/// message that includes `context` (e.g. "immediately" or "during startup").
fn check_early_exit(child: &mut Child, context: &str) {
    let pid = child.id() as i32;
    if is_process_gone(pid) {
        // Grab the exit status before reaping (try_wait is non-blocking and
        // may succeed if the zombie is already visible to a plain waitpid).
        let status = child.try_wait().ok().flatten();
        // Use reap_child for platform-aware cleanup (handles ptrace zombies
        // via __WALL on Linux) rather than bare child.wait().
        reap_child(child);
        match status {
            Some(s) => fatal(format!("Process exited {context} with status: {s}")),
            None => fatal(format!("Process exited {context}")),
        }
    }
}

/// Confirm whether the target process has exited.
///
/// This is intentionally kept out of the steady-state hot path. The sampling
/// loop only calls it after suspicious iterations (for example, a sampling
/// error or repeated iterations with no collected stacks).
fn is_process_gone(pid: i32) -> bool {
    #[cfg(target_os = "linux")]
    {
        let mut tasks = match std::fs::read_dir(format!("/proc/{pid}/task")) {
            Ok(tasks) => tasks,
            Err(err) => return matches!(err.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)),
        };

        // If any non-leader thread is still present, the process is still
        // alive even if the thread-group leader has already become a zombie.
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

        // A lone zombie/dead leader means the process has exited but has not
        // yet been reaped by its parent.
        matches!(state, b'Z' | b'X' | b'x')
    }

    #[cfg(target_os = "macos")]
    {
        !chronon_process::process::macos::process_exists(pid)
    }
}

/// Rate-limit confirmation probes so suspicious steady-state runs do not turn
/// into a process-existence syscall on every iteration.
const PROCESS_GONE_PROBE_INTERVAL: Duration = Duration::from_millis(100);

fn should_confirm_process_exit(last_probe: &mut Option<Instant>) -> bool {
    match last_probe {
        Some(last) if last.elapsed() < PROCESS_GONE_PROBE_INTERVAL => false,
        _ => {
            *last_probe = Some(Instant::now());
            true
        }
    }
}

fn error_needs_exit_confirmation(error: &chronon_process::Error) -> bool {
    error.is_process_gone() || error.os_error_code() == Some(libc::ENOENT)
}

/// Counts from the sampling loop.
struct SampleLoopResult {
    error_count: u64,
    total_attempts: u64,
    stop_via_control: bool,
}

impl SampleLoopResult {
    fn error_percentage(&self) -> f64 {
        if self.total_attempts > 0 {
            self.error_count as f64 / self.total_attempts as f64 * 100.0
        } else {
            0.0
        }
    }
}

struct SampleLoopContext<'a> {
    timing: &'a SampleTiming,
    running: &'a AtomicBool,
    show_stats: bool,
    control: Option<&'a mut ControlChannel>,
    output_base: &'a str,
}

fn handle_control_command(
    ctl: &mut ControlChannel,
    cmd: ControlCommand,
    collector: &mut dyn Collector,
    output_base: &str,
    collection_enabled: &mut bool,
    snapshot_seq: &mut u32,
) -> bool {
    match cmd {
        ControlCommand::Snapshot => {
            *snapshot_seq += 1;
            let snap_path = control::snapshot_filename(output_base, *snapshot_seq);
            eprintln!(
                "\n{} Snapshot #{} → {}",
                symbols::BULLET.cyan(),
                snapshot_seq,
                snap_path
            );
            if let Err(e) = collector.snapshot(&snap_path) {
                eprintln!("{} Snapshot failed: {e}", "Warning:".yellow().bold());
                ctl.respond_err(cmd, &e.to_string());
            } else if !std::path::Path::new(&snap_path).exists() {
                eprintln!(
                    "{} Snapshot skipped: no samples collected yet",
                    "Warning:".yellow().bold()
                );
                *snapshot_seq -= 1;
                ctl.respond_err(cmd, "no samples collected yet");
            } else {
                let reply_path = std::fs::canonicalize(&snap_path)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| snap_path.clone());
                ctl.respond_ok(cmd, Some(&reply_path));
            }
            false
        }
        ControlCommand::Enable => {
            if !*collection_enabled {
                *collection_enabled = true;
                eprintln!("\n{} Collection resumed", symbols::BULLET.green());
            }
            ctl.respond_ok(cmd, None);
            false
        }
        ControlCommand::Disable => {
            if *collection_enabled {
                *collection_enabled = false;
                eprintln!("\n{} Collection paused", symbols::BULLET.yellow());
            }
            ctl.respond_ok(cmd, None);
            false
        }
        ControlCommand::Stop => {
            tracing::debug!("sample_loop exit: stop via control channel");
            eprintln!("\n{} Stopped via control channel", symbols::BULLET.cyan());
            true
        }
    }
}

/// Run the sampling loop, collecting samples until the session ends.
fn sample_loop(
    unwinder: &mut InitializedAnyUnwinder,
    collector: &mut dyn Collector,
    mut ctx: SampleLoopContext<'_>,
) -> SampleLoopResult {
    let mut error_count: u64 = 0;
    let mut total_attempts: u64 = 0;
    let mut last_sample = Instant::now();
    let mut last_progress_update = Instant::now();
    let mut last_exit_probe = None;
    let mut progress_tick: usize = 0;
    let mut last_thread_count: u32 = 0;
    let mut snapshot_seq: u32 = 0;
    let mut collection_enabled = true;
    let mut stop_via_control = false;
    let interactive = std::io::stdout().is_terminal();

    loop {
        if let Some(max_dur) = ctx.timing.end_duration {
            if ctx.timing.start_time.elapsed() >= max_dur {
                tracing::debug!("sample_loop exit: duration limit reached");
                break;
            }
        }

        if !ctx.running.load(Ordering::SeqCst) {
            tracing::debug!("sample_loop exit: user interrupted");
            println!("\n{} Interrupted by user", symbols::BULLET.yellow());
            break;
        }

        // Poll control channel for commands.
        if let Some(ref mut ctl) = ctx.control {
            if let Some(cmd) = ctl.try_recv() {
                if handle_control_command(
                    ctl,
                    cmd,
                    collector,
                    ctx.output_base,
                    &mut collection_enabled,
                    &mut snapshot_seq,
                ) {
                    stop_via_control = true;
                    break;
                }
            }
        }

        if let Some(interval) = ctx.timing.sample_interval {
            let elapsed = last_sample.elapsed();
            if let Some(sleep_for) = interval.checked_sub(elapsed) {
                std::thread::sleep(sleep_for);
            }
            last_sample = Instant::now();
        }

        if !collection_enabled {
            continue;
        }

        let elapsed_us =
            u64::try_from(ctx.timing.start_time.elapsed().as_micros()).unwrap_or(u64::MAX);
        let current_timestamp_us = ctx.timing.start_timestamp_us.saturating_add(elapsed_us);

        let _span = tracing::debug_span!("sample", n = collector.sample_count()).entered();

        let mut thread_count: u32 = 0;
        let result = unwinder.for_each_thread_stack(|thread_id, frame_list, status| {
            thread_count += 1;
            if !frame_list.is_empty() {
                collector.collect(thread_id, current_timestamp_us, frame_list, status)?;
            }
            Ok(())
        });
        total_attempts += 1;
        if thread_count > 0 {
            last_thread_count = thread_count;
        }

        if let Err(e) = &result {
            let looks_like_exit = error_needs_exit_confirmation(e);
            if looks_like_exit
                && should_confirm_process_exit(&mut last_exit_probe)
                && is_process_gone(unwinder.pid())
            {
                tracing::debug!(
                    "sample_loop exit: confirmed process gone after sampler error (pid={}): {}",
                    unwinder.pid(),
                    e
                );
                break;
            }

            if looks_like_exit {
                tracing::trace!(
                    "sample_loop: unconfirmed process-exit error (continuing): {}",
                    e
                );
            } else {
                tracing::trace!("sample_loop: sampling error (continuing): {}", e);
            }
            error_count += 1;
        } else if thread_count == 0
            && should_confirm_process_exit(&mut last_exit_probe)
            && is_process_gone(unwinder.pid())
        {
            tracing::debug!(
                "sample_loop exit: confirmed process gone after empty iteration (pid={})",
                unwinder.pid()
            );
            break;
        }

        // Periodic unconditional liveness probe — catches cases where the
        // unwinder error doesn't map to a recognised process-gone signal.
        // On macOS, a zombie's task port yields KERN_INVALID_ARGUMENT which
        // is mapped to EFAULT (a normal profiling error), so the error-path
        // exit check above won't fire.
        if should_confirm_process_exit(&mut last_exit_probe) && is_process_gone(unwinder.pid()) {
            tracing::debug!(
                "sample_loop exit: periodic probe confirmed process gone (pid={})",
                unwinder.pid()
            );
            break;
        }

        // Update progress at a constant rate, independent of success/failure
        if interactive && last_progress_update.elapsed() >= PROGRESS_UPDATE_INTERVAL {
            last_progress_update = Instant::now();
            maybe_print_progress(
                unwinder,
                ctx.timing,
                collector.sample_count(),
                &SampleLoopResult {
                    error_count,
                    total_attempts,
                    stop_via_control: false,
                },
                last_thread_count,
                ctx.show_stats,
                progress_tick,
            );
            progress_tick = progress_tick.wrapping_add(1);
        }
    }

    SampleLoopResult {
        error_count,
        total_attempts,
        stop_via_control,
    }
}

fn maybe_print_progress(
    unwinder: &InitializedAnyUnwinder,
    timing: &SampleTiming,
    sample_count: u64,
    loop_stats: &SampleLoopResult,
    thread_count: u32,
    show_stats: bool,
    progress_tick: usize,
) {
    let elapsed = timing.start_time.elapsed().as_secs_f64();
    let elapsed_safe = elapsed.max(0.001);
    let collected_rate = loop_stats.total_attempts as f64 / elapsed_safe;

    let timing_segment = if let Some(max_dur) = timing.end_duration {
        let total_secs = max_dur.as_secs_f64();
        let remaining = (total_secs - elapsed).max(0.0);
        format!(
            "time {}/{} eta {}",
            format_duration_secs(elapsed).cyan(),
            format_duration_secs(total_secs).cyan(),
            format_duration_secs(remaining).yellow()
        )
    } else {
        format!("time {}", format_duration_secs(elapsed).cyan())
    };

    if show_stats {
        let error_pct = loop_stats.error_percentage();

        let merge_error_suffix = if let Ok(stats) = unwinder.get_stats() {
            let merge_errors = stats
                .error_stats
                .get(SampleErrorKind::MergeTooManyPythonFrames)
                + stats
                    .error_stats
                    .get(SampleErrorKind::MergeTooFewPythonFrames);
            if merge_errors > 0 {
                format!(
                    " | {} {}",
                    "failed merges".bright_black(),
                    merge_errors.to_string().yellow()
                )
            } else {
                String::new()
            }
        } else {
            String::new()
        };

        let thread_segment = if thread_count > 0 {
            format!(
                " | {} {}",
                "threads".bright_black(),
                thread_count.to_string().cyan()
            )
        } else {
            String::new()
        };

        print!(
            "\r\x1b[2K{} {} | {} {} | {} {} @ {}{} | {} {} ({:.1}%){}",
            animated_status_dot(progress_tick),
            timing_segment,
            "samples".bright_black(),
            sample_count.to_string().cyan(),
            "iterations".bright_black(),
            loop_stats.total_attempts.to_string().cyan(),
            format_sample_rate(collected_rate),
            thread_segment,
            "errors".bright_black(),
            loop_stats.error_count.to_string().yellow(),
            error_pct,
            merge_error_suffix
        );
    } else {
        print!(
            "\r\x1b[2K{} {} | {} {} @ {}",
            animated_status_dot(progress_tick),
            timing_segment,
            "samples".bright_black(),
            sample_count.to_string().cyan(),
            format_sample_rate(collected_rate),
        );
    }
    let _ = std::io::stdout().flush();
}

/// Print summary and write the collected profile to disk.
fn finalize_output(
    collector: Box<dyn Collector>,
    loop_result: &SampleLoopResult,
    elapsed_secs: f64,
    output: &str,
    show_stats: bool,
) -> Result<(), String> {
    let sample_count = collector.sample_count();
    println!();
    if show_stats {
        println!(
            "{} Collected {} samples over {} iterations ({} errors, {:.1}%) in {:.1}s",
            symbols::BULLET.green(),
            sample_count.to_string().cyan().bold(),
            loop_result.total_attempts.to_string().cyan(),
            loop_result.error_count.to_string().yellow(),
            loop_result.error_percentage(),
            elapsed_secs
        );
    } else {
        println!(
            "{} Collected {} samples in {:.1}s",
            symbols::BULLET.green(),
            sample_count.to_string().cyan().bold(),
            elapsed_secs
        );
    }

    if sample_count == 0 {
        eprintln!("{} No stack samples collected!", "Warning:".yellow().bold());
        return Ok(());
    }

    println!(
        "{} Writing to {}...",
        symbols::BULLET.blue(),
        output.cyan().bold()
    );

    collector
        .finish(output)
        .map_err(|e| format!("Failed to write output: {e}"))?;

    println!(
        "{} {} written successfully!",
        symbols::BULLET.green(),
        output.cyan().bold()
    );

    Ok(())
}

/// Print detailed failed-sample statistics from the unwinder.
fn print_error_stats(unwinder: &InitializedAnyUnwinder, sample_count: u64) {
    let Ok(stats) = unwinder.get_stats() else {
        return;
    };

    println!("\n{}", "=".repeat(50).cyan());
    println!("{}", "Failed Sample Statistics".cyan().bold());
    println!("{}", "=".repeat(50).cyan());

    // Use sample_count (per-thread) as the denominator, not stats.total_samples
    // (per-iteration). The error_stats entries are recorded per-thread, so the
    // denominator must also be per-thread for consistent percentages.
    let formatter = ErrorStatsFormatter::new(&stats.error_stats, sample_count, sample_count);
    let mut output = String::new();
    if formatter.write_to(&mut output).is_ok() {
        for line in output.lines() {
            if line.contains("Total samples:") || line.contains("Successful:") {
                println!("{}", line.green());
            } else if line.contains("Sample errors:") {
                println!("{}", line.yellow());
            } else if line.contains("●") {
                // Error entries
                println!("{}", line.red());
            } else if line.ends_with(':') && !line.contains("●") {
                // Category headers
                println!("{}", line.cyan().bold());
            } else {
                println!("{line}");
            }
        }
    }
}

/// Unified profiling loop for both attached and spawned processes.
fn run_profiling_loop(
    unwinder: &mut InitializedAnyUnwinder,
    session: &ProfilingSession<'_>,
) -> Result<(), String> {
    let start_time = Instant::now();
    let start_timestamp_us = u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros(),
    )
    .unwrap_or(u64::MAX);
    let sample_interval_us = if session.target_rate > 0 {
        MICROS_PER_SECOND / session.target_rate
    } else {
        0
    };
    let python_version = unwinder.python_version().into();
    let opcode_plan = collector_factory::plan_opcode_labels(
        session.config.format,
        python_version,
        session.config.opts.opcodes,
    );
    if let Some(message) = opcode_plan.warning.as_deref() {
        warn(message);
    }

    let collector_ctx = collector_factory::CollectorContext {
        format: session.config.format,
        pid: session.pid,
        output: &session.config.output,
        python_version,
        start_timestamp_us,
        sample_interval_us,
    };
    let mut collector = collector_factory::build_run_collector(
        &collector_ctx,
        &session.config.opts,
        opcode_plan.labels,
    )
    .unwrap_or_else(|err| fatal(err));

    let end_duration = if session.config.duration > 0 {
        Some(Duration::from_secs(session.config.duration))
    } else {
        None
    };

    let sample_interval = calculate_sample_interval(session.target_rate);

    let timing = SampleTiming {
        start_time,
        start_timestamp_us,
        end_duration,
        sample_interval,
    };
    // Set up control channel if requested.
    let mut control_channel = session.config.control.as_ref().map(|spec| {
        let channel = control::parse_control_spec(spec)
            .unwrap_or_else(|e| fatal(format!("Failed to create control channel: {e}")));
        eprintln!(
            "{} Control channel listening on {}",
            symbols::BULLET.cyan(),
            channel.path().display()
        );
        channel
    });

    let result = sample_loop(
        unwinder,
        collector.as_mut(),
        SampleLoopContext {
            timing: &timing,
            running: &session.running,
            show_stats: session.config.show_stats,
            control: control_channel.as_mut(),
            output_base: &session.config.output,
        },
    );
    let sample_count = collector.sample_count();

    let finalize_result = finalize_output(
        collector,
        &result,
        start_time.elapsed().as_secs_f64(),
        &session.config.output,
        session.config.show_stats,
    );
    if result.stop_via_control {
        if let Some(ctl) = control_channel.as_mut() {
            match &finalize_result {
                Ok(()) => ctl.respond_ok(ControlCommand::Stop, None),
                Err(e) => ctl.respond_err(ControlCommand::Stop, e),
            }
        }
    }
    finalize_result?;

    // Show detailed error statistics if requested
    if session.config.show_stats {
        print_error_stats(unwinder, sample_count);
    }

    Ok(())
}

/// Reap a spawned child process after profiling.
///
/// Uses `chronon_suspend::reap_process` on Linux to handle residual ptrace-exit
/// zombies via `__WALL`. Falls back to `Child::wait()` on other platforms.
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

#[cfg(test)]
mod tests {
    use super::parse_rate;

    #[test]
    fn parse_rate_khz_suffix_works() {
        assert_eq!(parse_rate("10khz"), Ok(10_000));
        assert_eq!(parse_rate("1kHz"), Ok(1_000));
    }

    #[test]
    fn parse_rate_hz_suffix_works() {
        assert_eq!(parse_rate("100hz"), Ok(100));
    }

    #[test]
    fn parse_rate_invalid_input_errors() {
        assert!(parse_rate("1O0").is_err());
        assert!(parse_rate("khz").is_err());
    }
}

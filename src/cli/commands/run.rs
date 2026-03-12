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

use crate::cli::output::{fatal, fatal_error, symbols};
use crate::cli::unwinder::{AnyUnwinder, InitUnwinder, InitializedAnyUnwinder, UninitUnwinder};
use crate::cli::{collector_factory, OutputFormat, ProfileMode};
use chronon_formats::collectors::Collector;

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
    /// Skip idle threads in Gecko output.
    pub gecko_skip_idle: bool,
}

/// Full configuration for a profiling run, combining output settings with runtime options.
pub struct RunConfig {
    pub output: String,
    pub format: OutputFormat,
    pub duration: u64,
    pub rate_str: String,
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

/// Check if an ELF binary on disk contains a `PyRuntime` section, indicating
/// it is (or embeds) a Python interpreter. Also checks dynamic dependencies
/// for `libpython` to handle dynamically-linked Python.
///
/// This is a static check on the file — no running process needed.
#[cfg(target_os = "linux")]
fn binary_has_py_runtime(path: &Path) -> bool {
    use goblin::Object;
    use memmap2::Mmap;

    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };

    // SAFETY: We memory-map a binary we just opened for read-only inspection.
    // We assume the file is not modified or deleted while mapped; this is
    // reasonable for executables on disk during a profiling session.
    let Ok(mmap) = (unsafe { Mmap::map(&file) }) else {
        return false;
    };

    let Ok(object) = Object::parse(&mmap) else {
        return false;
    };

    match object {
        Object::Elf(elf) => {
            // Check for PyRuntime section (statically-linked Python)
            for section in &elf.section_headers {
                if let Some(name) = elf.shdr_strtab.get_at(section.sh_name) {
                    let name = name.strip_prefix('.').unwrap_or(name);
                    if name == "PyRuntime" {
                        return true;
                    }
                }
            }

            // Check dynamic dependencies for libpython (dynamically-linked Python)
            for lib in &elf.libraries {
                if lib.to_lowercase().contains("python") {
                    return true;
                }
            }

            false
        }
        _ => false,
    }
}

/// Check if a Mach-O binary contains a `PyRuntime` section or links against
/// libpython.
#[cfg(target_os = "macos")]
fn check_macho_for_python(macho: &goblin::mach::MachO) -> bool {
    // Check for PyRuntime section
    for segment in &macho.segments {
        if let Ok(sections) = segment.sections() {
            for (section, _) in sections {
                if let Ok(name) = section.name() {
                    if name == "PyRuntime" {
                        return true;
                    }
                }
            }
        }
    }

    // Check dynamic dependencies for libpython
    for lib in &macho.libs {
        if lib.to_lowercase().contains("python") {
            return true;
        }
    }

    false
}

#[cfg(target_os = "macos")]
fn binary_has_py_runtime(path: &Path) -> bool {
    use goblin::Object;
    use memmap2::Mmap;

    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };

    // SAFETY: We memory-map a binary we just opened for read-only inspection.
    // We assume the file is not modified or deleted while mapped; this is
    // reasonable for executables on disk during a profiling session.
    let Ok(mmap) = (unsafe { Mmap::map(&file) }) else {
        return false;
    };

    let Ok(object) = Object::parse(&mmap) else {
        return false;
    };

    match object {
        Object::Mach(goblin::mach::Mach::Binary(macho)) => check_macho_for_python(&macho),
        Object::Mach(goblin::mach::Mach::Fat(fat)) => (0..fat.narches).any(|i| {
            fat.get(i).is_ok_and(|arch| {
                matches!(arch,
                    goblin::mach::SingleArch::MachO(ref macho) if check_macho_for_python(macho)
                )
            })
        }),
        _ => false,
    }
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

    let result = run_profiling_loop(unwinder, None, &session);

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
        resolve_executable(&executable).is_some_and(|p| binary_has_py_runtime(&p))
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
            match child.try_wait() {
                Ok(Some(status)) => {
                    fatal(format!("Process exited immediately with status: {status}"));
                }
                Err(e) => {
                    fatal(format!("Failed to check process status: {e}"));
                }
                Ok(None) => {}
            }

            match AnyUnwinder::create_native_only(pid, mode) {
                Ok(u) => u,
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    fatal_error("Failed to create native unwinder", e);
                }
            }
        }

        #[cfg(not(feature = "native"))]
        {
            let _ = child.kill();
            let _ = child.wait();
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
            match child.try_wait() {
                Ok(Some(status)) => {
                    fatal(format!(
                        "Process exited during startup with status: {status}"
                    ));
                }
                Err(e) => {
                    fatal(format!("Failed to check process status: {e}"));
                }
                Ok(None) => {}
            }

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
                let _ = child.kill();
                let _ = child.wait();
                if let Some(e) = last_python_err {
                    if python_hint {
                        fatal_error(
                            &format!(
                                "Command '{}' does not appear to start a Python process. \
                                 --mode {} requires a Python process.",
                                executable,
                                config.opts.mode.name()
                            ),
                            e,
                        );
                    } else {
                        fatal_error(
                            &format!(
                                "Command '{}' is not a Python process. \
                                 --mode {} requires a Python process.",
                                executable,
                                config.opts.mode.name()
                            ),
                            e,
                        );
                    }
                }
                if python_hint {
                    fatal(format!(
                        "Command '{}' does not appear to start a Python process. \
                         --mode {} requires a Python process.",
                        executable,
                        config.opts.mode.name()
                    ));
                } else {
                    fatal(format!(
                        "Command '{}' is not a Python process. \
                         --mode {} requires a Python process.",
                        executable,
                        config.opts.mode.name()
                    ));
                }
            }

            if !config.opts.profiling.native {
                let _ = child.kill();
                let _ = child.wait();
                if python_hint {
                    fatal(format!(
                        "Command '{executable}' did not expose Python runtime debug offsets. \
                         Use --native to profile native processes, or --native-only to skip Python probing."
                    ));
                } else {
                    fatal(format!(
                        "Command '{executable}' is not a Python process. \
                         Use --native to profile native processes, or --native-only to skip Python detection entirely."
                    ));
                }
            }

            #[cfg(feature = "native")]
            {
                if python_hint {
                    eprintln!(
                        "{} Python runtime was not discovered in time. Falling back to native-only profiling.",
                        "Warning:".yellow().bold()
                    );
                } else {
                    eprintln!(
                        "{} Target does not appear to be Python. Falling back to native-only profiling.",
                        "Warning:".yellow().bold()
                    );
                }

                match AnyUnwinder::create_native_only(pid, mode) {
                    Ok(u) => u,
                    Err(e) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        fatal_error("Failed to create native unwinder", e);
                    }
                }
            }

            #[cfg(not(feature = "native"))]
            {
                let _ = child.kill();
                let _ = child.wait();
                if python_hint {
                    fatal(format!(
                        "Command '{executable}' did not expose Python runtime debug offsets. \
                         Build with the `native` feature to profile non-Python binaries."
                    ));
                } else {
                    fatal(format!(
                        "Command '{executable}' is not a Python process. \
                         Build with the `native` feature to profile non-Python binaries."
                    ));
                }
            }
        }
    };

    let mut unwinder = match uninit_unwinder.init(ThreadSelection::AllThreads) {
        Ok(u) => u,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            fatal_error("Failed to initialize unwinder", e);
        }
    };

    // Validate exception mode is supported (requires Python 3.15+)
    if config.opts.mode.requires_exception_detection() && !unwinder.supports_exception_detection() {
        let _ = child.kill();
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

    let result = run_profiling_loop(&mut unwinder, Some(&mut child), &session);

    // Detach ptrace before reaping. Dropping the unwinder triggers
    // ProcessController::drop → detach_all(), which cleans up ptrace state
    // including exit events from threads that die during detach.
    drop(unwinder);

    let _ = child.kill();
    reap_child(&mut child);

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

/// Check if the target process has exited.
///
/// Uses the same approach as py-spy: check if we can read the executable path.
/// On Linux, read /proc/{pid}/exe. On macOS, use `proc_pidpath`.
/// Only treat errors as "gone" if we were able to read it successfully once.
fn is_process_gone(pid: i32, _child: &mut Option<&mut Child>, proc_seen: &mut bool) -> bool {
    #[cfg(target_os = "linux")]
    {
        match std::fs::read_link(format!("/proc/{pid}/exe")) {
            Ok(_) => {
                *proc_seen = true;
                false
            }
            Err(_) => *proc_seen,
        }
    }

    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn proc_pidpath(pid: libc::c_int, buffer: *mut libc::c_char, buffersize: u32) -> i32;
        }
        let mut buf = [0u8; 4096];
        let ok = unsafe { proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) > 0 };
        if ok {
            *proc_seen = true;
            false
        } else {
            *proc_seen
        }
    }
}

/// Counts from the sampling loop.
struct SampleLoopResult {
    error_count: u64,
    total_attempts: u64,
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

/// Run the sampling loop, collecting samples until the session ends.
fn sample_loop(
    unwinder: &mut InitializedAnyUnwinder,
    #[cfg_attr(target_os = "linux", allow(unused))] child: &mut Option<&mut Child>,
    collector: &mut dyn Collector,
    timing: &SampleTiming,
    running: &AtomicBool,
    show_stats: bool,
) -> SampleLoopResult {
    let mut error_count: u64 = 0;
    let mut total_attempts: u64 = 0;
    let mut last_sample = Instant::now();
    let mut last_progress_update = Instant::now();
    let mut progress_tick: usize = 0;
    let mut proc_seen = false;
    let mut last_thread_count: u32 = 0;
    let interactive = std::io::stdout().is_terminal();

    loop {
        // Check if process has exited
        if is_process_gone(unwinder.pid(), child, &mut proc_seen) {
            tracing::debug!("sample_loop exit: process gone (pid={})", unwinder.pid());
            break;
        }

        if let Some(max_dur) = timing.end_duration {
            if timing.start_time.elapsed() >= max_dur {
                tracing::debug!("sample_loop exit: duration limit reached");
                break;
            }
        }

        if !running.load(Ordering::SeqCst) {
            tracing::debug!("sample_loop exit: user interrupted");
            println!("\n{} Interrupted by user", symbols::BULLET.yellow());
            break;
        }

        if let Some(interval) = timing.sample_interval {
            let elapsed = last_sample.elapsed();
            if let Some(sleep_for) = interval.checked_sub(elapsed) {
                std::thread::sleep(sleep_for);
            }
            last_sample = Instant::now();
        }

        let elapsed_us = u64::try_from(timing.start_time.elapsed().as_micros()).unwrap_or(u64::MAX);
        let current_timestamp_us = timing.start_timestamp_us.saturating_add(elapsed_us);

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
            // ESRCH (No such process) means the process exited
            if e.is_process_gone() {
                tracing::debug!(
                    "sample_loop exit: sampling error indicates process gone: {}",
                    e
                );
                break;
            }
            tracing::trace!("sample_loop: sampling error (continuing): {}", e);
            error_count += 1;
        }

        // Update progress at a constant rate, independent of success/failure
        if interactive && last_progress_update.elapsed() >= PROGRESS_UPDATE_INTERVAL {
            last_progress_update = Instant::now();
            maybe_print_progress(
                unwinder,
                timing,
                collector.sample_count(),
                &SampleLoopResult {
                    error_count,
                    total_attempts,
                },
                last_thread_count,
                show_stats,
                progress_tick,
            );
            progress_tick = progress_tick.wrapping_add(1);
        }
    }

    SampleLoopResult {
        error_count,
        total_attempts,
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
///
/// When `child` is Some, we check if the process has exited each iteration.
/// When `child` is None, we're attached to an existing process.
fn run_profiling_loop(
    unwinder: &mut InitializedAnyUnwinder,
    mut child: Option<&mut Child>,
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

    let mut collector = collector_factory::build_run_collector(
        session.config.format,
        session.pid,
        &session.config.output,
        unwinder.python_version().into(),
        start_timestamp_us,
        sample_interval_us,
        &session.config.opts,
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
    let result = sample_loop(
        unwinder,
        &mut child,
        collector.as_mut(),
        &timing,
        &session.running,
        session.config.show_stats,
    );

    let sample_count = collector.sample_count();
    finalize_output(
        collector,
        &result,
        start_time.elapsed().as_secs_f64(),
        &session.config.output,
        session.config.show_stats,
    )?;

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
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }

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

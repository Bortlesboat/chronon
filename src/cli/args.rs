//! Clap argument structs for each subcommand and the shared `*Args` flatten
//! groups they reuse.

use std::fmt;
use std::num::NonZeroUsize;
use std::time::Duration;

use clap::{ArgGroup, Args, ValueHint};

use super::child_env::{
    decode_pyroscope_headers, ForwardedHeadersError, MERGE_BUNDLE_DIR_ENV,
    PYROSCOPE_BASIC_AUTH_ENV, PYROSCOPE_BEARER_TOKEN_ENV, PYROSCOPE_HEADERS_ENV,
};
use super::commands;
use super::config::CaptureOptions;
use super::duration::{parse_positive_millis_default, parse_seconds_default, DurationParseError};
use super::enums::{
    CoreLibMethod, LocalsDisplayMode, OutputFormat, ProfileMode, ReplayOutputFormat, StatsFormat,
};
use super::output::{fatal_with, internal_subprocess_profiler_active, CliDiagnostic};

use super::{
    parse_dump_source_context, parse_nonzero_usize, parse_positive_i32, parse_positive_usize,
    parse_stack_size, DEFAULT_DUMP_SOURCE_CONTEXT,
};
use super::{LabelFromEnv, ProfileLabel};
use crate::pyroscope::{
    PyroscopeAuth, PyroscopeBasicAuth, PyroscopeBearerToken, PyroscopeHeader, PyroscopeOptions,
};

fn parse_pyroscope_header(value: &str) -> Result<PyroscopeHeader, String> {
    let (name, value) = value.parse::<ProfileLabel>()?.into_parts();
    PyroscopeHeader::new(name, value).map_err(|err| err.to_string())
}

fn parse_basic_auth(value: &str) -> Result<PyroscopeBasicAuth, String> {
    let (username, password) = value
        .split_once(':')
        .ok_or_else(|| "expected USER:PASSWORD".to_string())?;
    if username.is_empty() {
        return Err("username must not be empty".to_string());
    }
    PyroscopeBasicAuth::new(username, password).map_err(|err| err.to_string())
}

fn parse_bearer_token(value: &str) -> Result<PyroscopeBearerToken, String> {
    PyroscopeBearerToken::new(value).map_err(|err| err.to_string())
}

#[derive(Clone, Copy)]
struct PyroscopeDuration(Duration);

impl fmt::Display for PyroscopeDuration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let nanos = self.0.as_nanos();
        if self.0.subsec_nanos() == 0 {
            write!(formatter, "{}s", self.0.as_secs())
        } else if nanos.is_multiple_of(1_000_000) {
            write!(formatter, "{}ms", nanos / 1_000_000)
        } else if nanos.is_multiple_of(1_000) {
            write!(formatter, "{}us", nanos / 1_000)
        } else {
            write!(formatter, "{nanos}ns")
        }
    }
}

fn parse_pyroscope_duration(value: &str) -> Result<PyroscopeDuration, DurationParseError> {
    parse_positive_millis_default(value).map(PyroscopeDuration)
}

fn parse_control_mode(value: &str) -> Result<u32, &'static str> {
    const ERROR: &str = "expected octal permissions between 0000 and 0777 (e.g. 0660)";
    if !value.bytes().all(|byte| matches!(byte, b'0'..=b'7')) {
        return Err(ERROR);
    }
    u32::from_str_radix(value, 8)
        .ok()
        .filter(|mode| *mode <= 0o777)
        .ok_or(ERROR)
}

#[derive(Args, Default)]
/// Stack-capture flags shared by run and dump commands.
pub(crate) struct BaseProfileArgs {
    /// Enable native stack unwinding (hybrid Python + C stacks)
    #[arg(long, group = "native_mode", help_heading = "Stack Unwinding")]
    pub(crate) native: bool,

    /// Suspend target during sampling (more accurate, higher overhead)
    #[arg(long, help_heading = "Stack Unwinding")]
    pub(super) blocking: bool,
}

#[derive(Args, Default)]
/// Python-specific stack and frame filtering flags.
pub(crate) struct PythonAwareArgs {
    /// Profile as native-only (skip Python detection entirely)
    #[arg(
        long,
        conflicts_with = "native",
        group = "native_mode",
        help_heading = "Stack Unwinding"
    )]
    pub(crate) native_only: bool,

    /// Show Python runtime frames (libpython internals) when native stacks are captured
    #[arg(long, requires = "native_mode", help_heading = "Stack Unwinding")]
    pub(super) show_python_runtime: bool,

    /// Exclude GC frames from output
    #[arg(long, conflicts_with = "native_only", help_heading = "Stack Unwinding")]
    pub(super) no_gc: bool,

    /// Disable the Python frame cache
    #[arg(long, conflicts_with = "native_only", help_heading = "Stack Unwinding")]
    pub(super) no_cache: bool,

    /// Show raw importlib bootstrap frames (off by default).
    ///
    /// By default Chronon collapses each importlib region into a single
    /// `<import foo.bar>` synthetic frame naming the module being
    /// loaded, so flamegraphs show which import is responsible for each
    /// region of startup time. Pass this flag to see the raw
    /// `_find_and_load_unlocked` / `_gcd_import` /
    /// `_call_with_frames_removed` tower instead. This is useful for debugging
    /// the import machinery itself.
    #[arg(long, conflicts_with = "native_only", help_heading = "Stack Unwinding")]
    pub(super) show_importlib: bool,
}

#[derive(Args, Default)]
/// Native unwinder and symbolization limits.
pub(super) struct NativeTuningArgs {
    /// Native symbol detail: exported names, all function names, or full debug info
    #[arg(
        long,
        requires = "native_mode",
        default_value = "full",
        help_heading = "Stack Unwinding"
    )]
    pub(super) native_symbols: chronon::NativeSymbolizationMode,

    /// Generate missing GSYM files in the background (implies full native symbols)
    #[cfg(target_os = "linux")]
    #[arg(long, requires = "native_mode", help_heading = "Stack Unwinding")]
    pub(super) with_gsym: bool,

    /// Maximum native stack capture size in bytes (requires --native or --native-only)
    #[arg(
        long,
        requires = "native_mode",
        value_name = "BYTES",
        value_parser = parse_stack_size,
        help_heading = "Stack Unwinding"
    )]
    pub(super) native_stack_size: Option<chronon::NativeStackSize>,

    /// Maximum number of native frames to unwind before truncating (requires --native or --native-only)
    #[arg(
        long,
        requires = "native_mode",
        value_name = "FRAMES",
        value_parser = parse_nonzero_usize,
        help_heading = "Stack Unwinding"
    )]
    pub(super) native_max_frames: Option<NonZeroUsize>,
}

#[derive(Args)]
/// Capture-mode flags accepted by `chronon run`.
pub(crate) struct RunCaptureArgs {
    #[command(flatten)]
    pub(crate) base: BaseProfileArgs,

    #[command(flatten)]
    pub(crate) python: PythonAwareArgs,

    #[command(flatten)]
    pub(super) tuning: NativeTuningArgs,

    /// Include subinterpreters (by default only the main interpreter is sampled)
    #[arg(long, conflicts_with = "native_only", help_heading = "Stack Unwinding")]
    pub(super) subinterpreters: bool,

    /// Sample all OS threads, not just Python ones (requires --native)
    #[arg(long, requires = "native", help_heading = "Stack Unwinding")]
    pub(super) native_all_threads: bool,

    /// Sample with Linux perf: Python, native, and kernel stacks, CPU time
    /// only. Combine with --subprocesses to include the process tree.
    #[cfg(target_os = "linux")]
    #[arg(
        long,
        group = "native_mode",
        conflicts_with_all = [
            "native",
            "native_only",
            "mode",
            "blocking",
            "native_all_threads",
            "native_symbols",
            "no_gc",
            "no_cache",
            "subinterpreters",
            "opcodes",
            "native_max_frames",
            "syscalls",
            "show_importlib",
            "startup_timeout",
            "control",
            "control_mode",
            "merge",
            "merge_downsample",
            "poll_interval"
        ],
        help_heading = "Stack Unwinding"
    )]
    pub perf: bool,

    /// Capture kernel stacks in perf mode [default: true]
    #[cfg(target_os = "linux")]
    #[arg(
        long,
        requires = "perf",
        action = clap::ArgAction::Set,
        help_heading = "Stack Unwinding",
        value_name = "BOOL"
    )]
    pub kernel: Option<bool>,

    /// Insert synthetic per-frame opcode frames into the collected stack output
    #[arg(long, conflicts_with = "native_only", help_heading = "Stack Unwinding")]
    pub opcodes: bool,

    /// Insert the current Linux syscall as a synthetic leaf frame
    #[cfg_attr(
        target_os = "linux",
        arg(long, conflicts_with = "gecko_skip_idle", help_heading = "Sampling")
    )]
    #[cfg_attr(not(target_os = "linux"), arg(skip))]
    pub syscalls: bool,

    /// Label Pyroscope samples with the OpenTelemetry span each Python thread publishes
    #[cfg_attr(
        all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")),
        arg(long, conflicts_with_all = ["perf", "native_only"], help_heading = "Pyroscope")
    )]
    #[cfg_attr(
        not(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )),
        arg(skip)
    )]
    pub otel_context: bool,
}

#[derive(Args)]
/// Pyroscope connection, authentication, and buffering arguments.
struct PyroscopeArgs {
    /// Pyroscope server base URL; the push path is appended (--format pyroscope)
    #[arg(
        long,
        default_value_t = PyroscopeOptions::default().url,
        help_heading = "Pyroscope",
        value_name = "URL"
    )]
    pyroscope_base_url: String,

    /// Pyroscope service_name label (--format pyroscope)
    #[arg(long, help_heading = "Pyroscope", value_name = "NAME")]
    pyroscope_service_name: Option<String>,

    /// Extra Pyroscope label as KEY=VALUE (--format pyroscope)
    #[arg(
        long = "pyroscope-label",
        help_heading = "Pyroscope",
        value_name = "KEY=VALUE"
    )]
    pyroscope_labels: Vec<ProfileLabel>,

    /// Label populated from the target process environment as ENV_VAR or LABEL=ENV_VAR
    #[arg(
        long = "pyroscope-label-from-env",
        help_heading = "Pyroscope",
        value_name = "[LABEL=]ENV_VAR"
    )]
    pyroscope_labels_from_env: Vec<LabelFromEnv>,

    /// X-Scope-OrgID tenant header for multi-tenant Pyroscope
    #[arg(long, help_heading = "Pyroscope", value_name = "TENANT")]
    pyroscope_tenant_id: Option<String>,

    /// Pyroscope basic auth as USER:PASSWORD (prefer CHRONON_PYROSCOPE_BASIC_AUTH to keep secrets out of argv)
    #[arg(long, value_parser = parse_basic_auth, conflicts_with = "pyroscope_bearer_token", help_heading = "Pyroscope", value_name = "USER:PASSWORD")]
    pyroscope_basic_auth: Option<PyroscopeBasicAuth>,

    /// Pyroscope bearer token (prefer CHRONON_PYROSCOPE_BEARER_TOKEN to keep secrets out of argv)
    #[arg(
        long,
        value_parser = parse_bearer_token,
        conflicts_with = "pyroscope_basic_auth",
        help_heading = "Pyroscope",
        value_name = "TOKEN"
    )]
    pyroscope_bearer_token: Option<PyroscopeBearerToken>,

    /// Extra Pyroscope HTTP header as KEY=VALUE
    #[arg(long = "pyroscope-header", value_parser = parse_pyroscope_header, help_heading = "Pyroscope", value_name = "KEY=VALUE")]
    pyroscope_headers: Vec<PyroscopeHeader>,

    /// Pyroscope upload window interval
    #[arg(
        long,
        default_value_t = PyroscopeDuration(PyroscopeOptions::default().upload_interval),
        value_parser = parse_pyroscope_duration,
        help_heading = "Pyroscope",
        value_name = "DURATION"
    )]
    pyroscope_upload_interval: PyroscopeDuration,

    /// Pyroscope HTTP upload timeout
    #[arg(
        long,
        default_value_t = PyroscopeDuration(PyroscopeOptions::default().upload_timeout),
        value_parser = parse_pyroscope_duration,
        help_heading = "Pyroscope",
        value_name = "DURATION"
    )]
    pyroscope_upload_timeout: PyroscopeDuration,

    /// Maximum queued Pyroscope upload windows before dropping oldest
    #[arg(
        long,
        default_value_t = PyroscopeOptions::default().queue_size,
        value_parser = parse_positive_usize,
        help_heading = "Pyroscope",
        value_name = "N"
    )]
    pyroscope_queue_size: usize,

    /// Pyroscope upload retries per window
    #[arg(
        long,
        default_value_t = PyroscopeOptions::default().max_retries,
        help_heading = "Pyroscope",
        value_name = "N"
    )]
    pyroscope_max_retries: u32,
}

impl PyroscopeArgs {
    fn into_options(mut self, pyroscope_enabled: bool) -> PyroscopeOptions {
        if pyroscope_enabled && internal_subprocess_profiler_active() {
            if let Ok(value) = std::env::var(PYROSCOPE_HEADERS_ENV) {
                match decode_pyroscope_headers(&value) {
                    Ok(headers) => self.pyroscope_headers.extend(headers),
                    Err(ForwardedHeadersError::Invalid(err)) => fatal_with(
                        CliDiagnostic::error(
                            "The child profiler received an invalid forwarded Pyroscope header.",
                        )
                        .cause(err.to_string())
                        .fix("Restart the parent Chronon process. If this repeats, report it as an internal forwarding error."),
                    ),
                    Err(ForwardedHeadersError::Decode(err)) => fatal_with(
                        CliDiagnostic::error(
                            "The child profiler couldn't decode its forwarded Pyroscope headers.",
                        )
                        .cause(err.to_string())
                        .fix(
                            "Restart the parent Chronon process. If this repeats, report it as an internal forwarding error.",
                        ),
                    ),
                }
            }
        }
        let explicit_auth = self.pyroscope_basic_auth.is_some()
            || self.pyroscope_bearer_token.is_some()
            || self
                .pyroscope_headers
                .iter()
                .any(|header| header.name().eq_ignore_ascii_case("authorization"));
        let environment_auth = (pyroscope_enabled && !explicit_auth)
            .then(pyroscope_auth_from_env)
            .flatten();
        let auth = self
            .pyroscope_basic_auth
            .map(PyroscopeAuth::Basic)
            .or_else(|| self.pyroscope_bearer_token.map(PyroscopeAuth::Bearer))
            .or(environment_auth);
        PyroscopeOptions {
            url: self.pyroscope_base_url,
            service_name: self.pyroscope_service_name,
            labels: self
                .pyroscope_labels
                .into_iter()
                .map(ProfileLabel::into_parts)
                .collect(),
            labels_from_env: self
                .pyroscope_labels_from_env
                .into_iter()
                .map(LabelFromEnv::into_parts)
                .collect(),
            tenant_id: self.pyroscope_tenant_id,
            auth,
            headers: self.pyroscope_headers,
            upload_interval: self.pyroscope_upload_interval.0,
            upload_timeout: self.pyroscope_upload_timeout.0,
            queue_size: self.pyroscope_queue_size,
            max_retries: self.pyroscope_max_retries,
        }
    }
}

fn pyroscope_auth_from_env() -> Option<PyroscopeAuth> {
    let basic = std::env::var(PYROSCOPE_BASIC_AUTH_ENV).ok();
    let bearer = std::env::var(PYROSCOPE_BEARER_TOKEN_ENV).ok();
    if basic.is_some() && bearer.is_some() {
        fatal_with(
            CliDiagnostic::error("Conflicting Pyroscope authentication environment variables.")
                .detail(format!(
                    "Both {PYROSCOPE_BASIC_AUTH_ENV} and {PYROSCOPE_BEARER_TOKEN_ENV} are set."
                ))
                .fix("Keep exactly one Pyroscope authentication environment variable."),
        );
    }
    if let Some(value) = basic {
        return Some(PyroscopeAuth::Basic(parse_basic_auth(&value).unwrap_or_else(
            |err| {
                fatal_with(
                    CliDiagnostic::error(format!(
                        "The {PYROSCOPE_BASIC_AUTH_ENV} value is not valid Pyroscope basic authentication."
                    ))
                    .cause(err)
                    .fix(format!(
                        "Set {PYROSCOPE_BASIC_AUTH_ENV} to USER:PASSWORD, or remove it and pass --pyroscope-basic-auth."
                    )),
                )
            },
        )));
    }
    bearer.map(|value| {
        PyroscopeAuth::Bearer(PyroscopeBearerToken::new(value).unwrap_or_else(|err| {
            fatal_with(
                CliDiagnostic::error(format!(
                    "The {PYROSCOPE_BEARER_TOKEN_ENV} value is not a valid Pyroscope bearer token."
                ))
                .cause(err.to_string())
                .fix(format!(
                    "Set {PYROSCOPE_BEARER_TOKEN_ENV} to a non-empty HTTP-safe token, or remove it and pass --pyroscope-bearer-token."
                )),
            )
        }))
    })
}

#[derive(Args)]
/// Raw command-line arguments for a profiling run.
pub(crate) struct RunArgs {
    /// PID of running process to attach to
    #[arg(short = 'p', long, value_parser = parse_positive_i32, allow_hyphen_values = true)]
    pub(crate) pid: Option<i32>,

    /// Command to run (any executable, passed through as-is).
    ///
    /// Use `--` to separate Chronon flags from the target's flags, e.g.
    /// `chronon run --native -- python -c "..."`. Without `--`, any token
    /// starting with `-` is parsed as a Chronon flag and unknown flags are
    /// rejected instead of being silently treated as the command.
    #[arg(
        trailing_var_arg = true,
        value_hint = ValueHint::CommandWithArguments
    )]
    pub(crate) command: Vec<String>,

    #[allow(rustdoc::invalid_html_tags)]
    #[doc = "Output file path [default: profile.<ext>]"]
    #[arg(short = 'o', long, help_heading = "Output", value_hint = ValueHint::FilePath)]
    output: Option<String>,

    /// Output format; repeat to combine one local output with Pyroscope
    #[arg(
        short = 'f',
        long,
        value_enum,
        default_value = "flamegraph",
        help_heading = "Output"
    )]
    pub(crate) format: Vec<OutputFormat>,

    /// Compress binary output with zstd (--format binary only)
    #[arg(
        long,
        action = clap::ArgAction::Set,
        help_heading = "Output",
        value_name = "BOOL"
    )]
    binary_compression: Option<bool>,

    #[command(flatten)]
    pyroscope: Box<PyroscopeArgs>,

    /// Profiling duration (e.g. `30`, `30s`, `1.5m`, `250ms`). 0 = until exit or Ctrl-C
    #[arg(
        short = 'd',
        long,
        default_value = "0",
        value_parser = parse_seconds_default,
        help_heading = "Sampling",
        value_name = "DURATION"
    )]
    pub(crate) duration: Duration,

    /// Target sample rate per captured thread in Hz (e.g. `100`, `10k`, `12.3k`, `100khz`). 0 or `max` = max speed
    #[arg(
        short = 'r',
        long,
        default_value = "100",
        value_parser = commands::run::parse_rate_arg,
        help_heading = "Sampling",
        value_name = "RATE"
    )]
    pub(crate) rate: commands::run::SampleRate,

    /// Profiling mode
    #[arg(long, value_enum, default_value_t = ProfileMode::Wall, help_heading = "Sampling")]
    pub(crate) mode: ProfileMode,

    #[command(flatten)]
    pub(crate) capture: RunCaptureArgs,

    /// Skip idle threads in Gecko output
    #[arg(long, help_heading = "Advanced")]
    gecko_skip_idle: bool,

    /// Show full file paths instead of basenames in output
    #[arg(long, help_heading = "Output")]
    full_filenames: bool,

    /// Attach a KEY=VALUE label to the captured profile; repeat for several
    #[arg(long = "label", help_heading = "Output", value_name = "KEY=VALUE")]
    labels: Vec<ProfileLabel>,

    /// Add a label from ENV_VAR or LABEL=ENV_VAR; repeat for several
    #[arg(
        long = "label-from-env",
        help_heading = "Output",
        value_name = "[LABEL=]ENV_VAR"
    )]
    labels_from_env: Vec<LabelFromEnv>,

    /// Control channel for runtime commands (enable/disable/snapshot/stop).
    ///
    /// Accepts a path or transport spec:
    ///   --control fifo:/tmp/chronon-ctl   (named pipe, default transport)
    ///   --control unix:/tmp/chronon.sock   (Unix domain socket, request/response)
    ///   --control /tmp/chronon-ctl         (defaults to fifo)
    ///
    /// FIFO send:  echo snapshot > /tmp/chronon-ctl
    /// Unix send:  printf 'snapshot\n' | socat - UNIX-CONNECT:/tmp/chronon.sock
    /// Unix reply: ok snapshot /path/to/profile.001.svg
    #[arg(long, help_heading = "Advanced", value_name = "SPEC")]
    control: Option<String>,

    /// Set control channel permissions in octal (e.g. 0660), overriding umask
    #[arg(
        long,
        requires = "control",
        value_parser = parse_control_mode,
        help_heading = "Advanced",
        value_name = "MODE"
    )]
    control_mode: Option<u32>,

    /// Print unwinder and failed-sample statistics after profiling
    #[arg(long, help_heading = "Advanced")]
    show_stats: bool,

    /// Format for `--show-stats` output
    #[arg(
        long,
        value_enum,
        default_value_t = StatsFormat::Text,
        help_heading = "Advanced",
        value_name = "FORMAT"
    )]
    stats_format: StatsFormat,

    /// Suppress progress, status, and summary output; keep only warnings and errors
    #[arg(short = 'q', long, help_heading = "Advanced")]
    quiet: bool,

    /// Track subprocesses recursively (one output per child).
    ///
    /// By default only Python children are tracked; combine with
    /// --native-only to track all subprocesses.
    #[arg(long, help_heading = "Advanced")]
    pub(crate) subprocesses: bool,

    /// Merge subprocess profiles into one final output.
    #[arg(long, requires = "subprocesses", help_heading = "Advanced")]
    merge: bool,

    /// Keep every Nth logical sample per process during merged replay.
    #[arg(
        long,
        requires = "merge",
        value_name = "N",
        value_parser = parse_nonzero_usize,
        help_heading = "Advanced"
    )]
    merge_downsample: Option<NonZeroUsize>,

    /// Subprocess discovery polling interval (e.g. `500ms`, `1s`, `100`)
    #[arg(
        long,
        default_value = "500ms",
        value_parser = parse_positive_millis_default,
        help_heading = "Advanced",
        value_name = "DURATION"
    )]
    poll_interval: Duration,

    /// Startup probe timeout (e.g. `500ms`, `2s`, `500`)
    #[arg(
        long,
        default_value = "500ms",
        value_parser = parse_positive_millis_default,
        help_heading = "Advanced",
        value_name = "DURATION"
    )]
    startup_timeout: Duration,

    #[arg(
        long = "startup-method",
        hide = true,
        value_name = "METHOD",
        value_parser = |_: &str| Ok::<(), String>(())
    )]
    _startup_method: Option<()>,
}

#[derive(Args)]
// A dump target can be given as `--pid`, a bare positional PID, or `--core`.
// The `target` group lets `--subprocesses` (requires = "target") accept either
// PID form, and keeps the positional from being combined with `--pid`/`--core`.
#[command(group = ArgGroup::new("target").args(["pid", "pid_positional", "core"]))]
/// Raw command-line arguments for a live or core-file stack dump.
pub(crate) struct DumpArgs {
    /// Process ID to dump (mutually exclusive with --core)
    #[arg(
        short = 'p',
        long,
        conflicts_with = "core",
        value_parser = parse_positive_i32,
        allow_hyphen_values = true
    )]
    pub(crate) pid: Option<i32>,

    /// Process ID to dump, given positionally (e.g. `chronon dump 1234`).
    ///
    /// Equivalent to `--pid`; provided so a bare PID can be passed without a
    /// flag. The `target` group makes it mutually exclusive with `--pid` and
    /// `--core`.
    #[arg(
        value_name = "PID",
        value_parser = parse_positive_i32,
        allow_hyphen_values = true
    )]
    pid_positional: Option<i32>,

    /// Core file to analyze (mutually exclusive with --pid)
    #[arg(short = 'c', long, conflicts_with = "pid", value_hint = ValueHint::FilePath)]
    pub(crate) core: Option<std::path::PathBuf>,

    /// Method for discovering shared libraries in core files
    #[arg(long, value_enum, default_value_t = CoreLibMethod::Auto)]
    lib_method: CoreLibMethod,

    /// Hide source code lines
    #[arg(long, help_heading = "Display")]
    pub(crate) no_source: bool,

    /// Source lines to show before and after the active line
    #[arg(
        long,
        default_value_t = DEFAULT_DUMP_SOURCE_CONTEXT,
        value_parser = parse_dump_source_context,
        help_heading = "Display",
        value_name = "LINES"
    )]
    pub(crate) source_context: usize,

    /// Show function locals/arguments and top-level module globals
    #[arg(
        long,
        value_enum,
        num_args = 0..=1,
        require_equals = true,
        conflicts_with = "native_only",
        // Clap requires a literal for the default missing value.
        default_missing_value = "normal",
        help_heading = "Display",
        value_name = "MODE"
    )]
    pub(crate) locals: Option<LocalsDisplayMode>,

    /// Show bytecode opcodes for Python frames
    #[arg(long, conflicts_with = "native_only", help_heading = "Display")]
    pub(crate) opcodes: bool,

    /// Write one JSON object per dumped process instead of text
    #[arg(long, help_heading = "Display")]
    pub(crate) json: bool,

    /// Show the Linux syscall each thread is blocked in, resolving resources and paths
    #[cfg_attr(
        target_os = "linux",
        arg(long, conflicts_with = "core", help_heading = "Display")
    )]
    #[cfg_attr(not(target_os = "linux"), arg(skip))]
    pub(crate) syscalls: bool,

    #[command(flatten)]
    pub(crate) base: BaseProfileArgs,

    #[command(flatten)]
    pub(crate) python: PythonAwareArgs,

    #[command(flatten)]
    tuning: NativeTuningArgs,

    /// Sample all OS threads, not just Python ones (requires --native or --native-only)
    #[arg(long, requires = "native_mode", help_heading = "Stack Unwinding")]
    native_all_threads: bool,

    /// Also dump every descendant process (one stack dump per process).
    ///
    /// By default only Python descendants are dumped; combine with
    /// --native or --native-only to include non-Python processes. In the
    /// default mode the --pid target may itself be non-Python: it is
    /// treated as the tree root, warned about, and skipped while its
    /// descendants are swept. With --native or --native-only the root
    /// is dumped natively like any other non-Python process.
    #[arg(
        long,
        requires = "target",
        conflicts_with = "core",
        help_heading = "Advanced"
    )]
    pub(crate) subprocesses: bool,
}

#[derive(Args)]
/// Raw command-line arguments for profile replay.
pub(crate) struct ReplayArgs {
    /// Path(s) to binary profile files or directories to search
    #[arg(required = true, value_hint = ValueHint::AnyPath)]
    pub(crate) inputs: Vec<String>,

    /// Output format (default: flamegraph)
    #[arg(short = 'f', long, value_enum)]
    pub(crate) format: Option<ReplayOutputFormat>,

    /// Output file path (default depends on format)
    #[arg(short = 'o', long)]
    pub(super) output: Option<String>,

    /// Compress binary output with zstd (default: true, --format binary only)
    #[arg(long, action = clap::ArgAction::Set, value_name = "BOOL")]
    pub(super) binary_compression: Option<bool>,

    /// Insert synthetic per-frame opcode frames into the replayed output
    #[arg(long)]
    pub(super) opcodes: bool,

    /// Merge multiple binary spools into one replayed output.
    #[arg(long, requires = "format")]
    pub(super) merge: bool,

    /// Keep every Nth logical sample per process during merged replay.
    #[arg(long, requires = "merge", value_name = "N", value_parser = parse_nonzero_usize)]
    pub(super) merge_downsample: Option<NonZeroUsize>,

    /// Show full file paths instead of basenames in output
    #[arg(long)]
    pub(super) full_filenames: bool,

    /// Drop importlib bootstrap frames from the replayed output.
    ///
    /// Useful when the binary was captured with `--show-importlib` and
    /// you want the bootstrap noise stripped at replay time. Under the
    /// default capture, the bootstrap frames are already gone and this
    /// flag is a no-op.
    #[arg(long)]
    pub(super) hide_importlib: bool,
}

/// Validated run target plus its normalized configuration.
pub(crate) struct ResolvedRunArgs {
    pub(crate) target: Result<commands::run::RunTarget, crate::cli::output::CliDiagnostic>,
    pub(crate) config: commands::run::RunConfig,
}

/// Validated dump target plus its normalized configuration.
pub(crate) struct ResolvedDumpArgs {
    pub(crate) target: Result<commands::dump::DumpTarget, crate::cli::output::CliDiagnostic>,
    pub(crate) lib_method: CoreLibMethod,
    pub(crate) options: commands::dump::DumpOptions,
}

impl RunArgs {
    /// Normalize defaults and keep target-selection errors as CLI diagnostics.
    pub(crate) fn resolve(self) -> ResolvedRunArgs {
        let formats = self.format;
        let primary_format = OutputFormat::primary(&formats);
        let output = self
            .output
            .unwrap_or_else(|| primary_format.default_filename().to_string());
        let stats_format = (self.show_stats && !self.quiet).then_some(self.stats_format);
        let bundle = if self.merge {
            Some(commands::run::BundleConfig::merge_root(
                &output,
                self.merge_downsample,
            ))
        } else if crate::cli::output::internal_subprocess_profiler_active() {
            // Only honor the env var inside an actual child profiler invocation,
            // so a stale CHRONON_MERGE_BUNDLE_DIR leaked from a prior run can't
            // silently route a plain `chronon run` into the bundle pipeline.
            std::env::var_os(MERGE_BUNDLE_DIR_ENV)
                .map(|raw| commands::run::BundleConfig::child_spool(std::path::PathBuf::from(raw)))
        } else {
            None
        };
        let capture = CaptureOptions::for_run(self.mode, self.capture);
        let pyroscope_enabled = formats.contains(&OutputFormat::Pyroscope);
        let pyroscope = (*self.pyroscope).into_options(pyroscope_enabled);
        let config = commands::run::RunConfig {
            output,
            formats,
            duration: (!self.duration.is_zero()).then_some(self.duration),
            rate: self.rate,
            control: self.control,
            control_mode: self.control_mode,
            stats_format,
            quiet: self.quiet,
            subprocesses: self.subprocesses,
            poll_interval: self.poll_interval,
            opts: commands::run::RunOptions {
                capture,
                binary_compression: self.binary_compression,
                gecko_skip_idle: self.gecko_skip_idle,
                full_filenames: self.full_filenames,
                labels: self.labels,
                labels_from_env: self.labels_from_env,
                pyroscope,
            },
            startup_timeout: self.startup_timeout,
            bundle,
        };
        let target = match (self.pid, self.command.is_empty()) {
            (Some(pid), true) => Ok(commands::run::RunTarget::Attach(pid)),
            (None, false) => Ok(commands::run::RunTarget::Spawn(self.command)),
            (None, true) => Err(crate::cli::output::CliDiagnostic::error("`chronon run` needs exactly one target to profile.")
                .detail("You did not provide `--pid <PID>` or a command after `--`.")
                .fix("Pass `--pid <PID>` to attach to a running process, or `chronon run -- <command>` to launch one.")),
            (Some(_), false) => Err(crate::cli::output::CliDiagnostic::error("`chronon run` cannot take both `--pid` and a command.")
                .detail("Attach mode and spawn mode are mutually exclusive.")
                .fix("Choose one target style: either `--pid <PID>` or a command after `--`.")),
        };
        ResolvedRunArgs { target, config }
    }
}

impl DumpArgs {
    pub(crate) fn resolve(self) -> ResolvedDumpArgs {
        let options = commands::dump::DumpOptions {
            display: commands::dump::DumpDisplayOptions {
                no_source: self.no_source,
                source_context: self.source_context,
                syscalls: self.syscalls,
                format: if self.json {
                    commands::dump::DumpFormat::Json
                } else {
                    commands::dump::DumpFormat::Text
                },
            },
            capture: CaptureOptions::for_dump(
                self.base,
                self.python,
                self.tuning,
                self.native_all_threads,
                self.locals.map(LocalsDisplayMode::render_mode),
                self.opcodes,
            ),
            subprocesses: self.subprocesses,
        };
        let pid = self.pid.or(self.pid_positional);
        let target = match (pid, self.core) {
            (Some(pid), None) => Ok(commands::dump::DumpTarget::Pid(pid)),
            (None, Some(core)) => Ok(commands::dump::DumpTarget::Core(core)),
            (None, None) => Err(crate::cli::output::CliDiagnostic::error("`chronon dump` needs a target to inspect.")
                .detail("You did not provide a PID or core file.")
                .fix("Pass `chronon dump [--pid] <PID>` for a live process, or `--core <PATH>` for a Linux core file.")),
            (Some(_), Some(_)) => Err(crate::cli::output::CliDiagnostic::error("`chronon dump` received conflicting targets.")
                .detail("A live PID and a core file were both provided.")
                .fix("Pass either a PID or `--core <PATH>`, but not both.")),
        };
        ResolvedDumpArgs {
            target,
            lib_method: self.lib_method,
            options,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{LabelFromEnv, PyroscopeArgs, PyroscopeOptions};
    use clap::Parser;

    #[derive(Parser)]
    struct PyroscopeDefaultsParser {
        #[command(flatten)]
        pyroscope: PyroscopeArgs,
    }

    #[test]
    fn pyroscope_cli_defaults_follow_collector_defaults() {
        let parsed = PyroscopeDefaultsParser::try_parse_from(["test"])
            .expect("parse default Pyroscope arguments")
            .pyroscope
            .into_options(false);
        let expected = PyroscopeOptions::default();

        assert_eq!(parsed.url, expected.url);
        assert_eq!(parsed.service_name, expected.service_name);
        assert_eq!(parsed.labels, expected.labels);
        assert_eq!(parsed.labels_from_env, expected.labels_from_env);
        assert_eq!(parsed.tenant_id, expected.tenant_id);
        assert!(parsed.auth.is_none() && expected.auth.is_none());
        assert!(parsed.headers.is_empty() && expected.headers.is_empty());
        assert_eq!(parsed.upload_interval, expected.upload_interval);
        assert_eq!(parsed.upload_timeout, expected.upload_timeout);
        assert_eq!(parsed.queue_size, expected.queue_size);
        assert_eq!(parsed.max_retries, expected.max_retries);
    }

    #[test]
    fn parses_pyroscope_target_environment_label_selectors() {
        let direct = "REGION".parse::<LabelFromEnv>().unwrap();
        assert_eq!(direct.to_string(), "REGION");
        assert_eq!(
            direct.into_parts(),
            ("REGION".to_string(), "REGION".to_string())
        );

        let renamed = "deployment.environment=DEPLOYMENT"
            .parse::<LabelFromEnv>()
            .unwrap();
        assert_eq!(renamed.to_string(), "deployment.environment=DEPLOYMENT");
        assert_eq!(
            renamed.into_parts(),
            (
                "deployment.environment".to_string(),
                "DEPLOYMENT".to_string()
            )
        );
        assert_eq!(
            "label=".parse::<LabelFromEnv>().unwrap_err(),
            "environment variable name must not be empty"
        );
        assert_eq!(
            "label=ENV=bad".parse::<LabelFromEnv>().unwrap_err(),
            "environment variable name must not contain `=` or NUL"
        );
    }
}

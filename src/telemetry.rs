//! Best-effort syslog telemetry for chronon invocations.
//!
//! Subprocess profilers (recursive self-invocations under `--subprocesses`) are
//! suppressed so each top-level chronon run produces exactly one invocation +
//! completion pair instead of N copies.

use std::io::IsTerminal;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Instant;

use syslog::{Facility, Formatter3164};

use crate::cli::output::internal_subprocess_profiler_active;
use crate::cli::{Cli, Commands, DumpArgs, OutputFormat, ReplayArgs, RunArgs};

static START: OnceLock<Instant> = OnceLock::new();
static IDENTITY: OnceLock<String> = OnceLock::new();
static RUN_EFFICIENCY: OnceLock<RunEfficiency> = OnceLock::new();

pub(crate) struct RunEfficiency {
    pub(crate) samples: u64,
    pub(crate) iterations: u64,
    pub(crate) errors: u64,
    pub(crate) elapsed_secs: f64,
    /// Configured per-thread sampling rate in Hz, or 0 for max-speed.
    pub(crate) target_rate: u64,
}

pub(crate) fn emit_invocation(cli: &Cli) {
    if internal_subprocess_profiler_active() {
        return;
    }
    let Some(fields) = command_fields(&cli.command) else {
        return;
    };
    let _ = START.set(Instant::now());
    let identity = format!(
        "cmd={} user={} version={} tty={} {}",
        fields.cmd,
        current_user(),
        env!("CARGO_PKG_VERSION"),
        std::io::stderr().is_terminal(),
        fields.body,
    );
    send(&format!("event=invocation {identity}"));
    let _ = IDENTITY.set(identity);
}

pub(crate) fn emit_completion() {
    if internal_subprocess_profiler_active() {
        return;
    }
    let Some(identity) = IDENTITY.get() else {
        return;
    };
    let duration = START.get().map(Instant::elapsed).unwrap_or_default();
    let mut message = format!(
        "event=completion {identity} duration_s={:.3} exit=ok",
        duration.as_secs_f64(),
    );
    if let Some(eff) = RUN_EFFICIENCY.get() {
        let iter_hz = if eff.elapsed_secs > 0.0 {
            eff.iterations as f64 / eff.elapsed_secs
        } else {
            0.0
        };
        message.push_str(&format!(
            " samples={} iterations={} errors={} iter_hz={:.1}",
            eff.samples, eff.iterations, eff.errors, iter_hz,
        ));
        if eff.target_rate > 0 {
            message.push_str(&format!(
                " efficiency={:.2}",
                iter_hz / eff.target_rate as f64,
            ));
        }
    }
    send(&message);
}

pub(crate) fn record_run_efficiency(eff: RunEfficiency) {
    if internal_subprocess_profiler_active() {
        return;
    }
    let _ = RUN_EFFICIENCY.set(eff);
}

struct Fields {
    cmd: &'static str,
    body: String,
}

fn command_fields(command: &Commands) -> Option<Fields> {
    match command {
        Commands::Run(args) => Some(Fields {
            cmd: "run",
            body: run_body(args),
        }),
        Commands::Dump(args) => Some(Fields {
            cmd: "dump",
            body: dump_body(args),
        }),
        Commands::Replay(args) => Some(Fields {
            cmd: "replay",
            body: replay_body(args),
        }),
        Commands::Benchmark(_) => None,
    }
}

fn run_body(args: &RunArgs) -> String {
    let target = match args.pid {
        Some(pid) => format!("pid:{pid}"),
        None => format!(
            "cmd:{}",
            args.command
                .first()
                .map(|s| basename(s))
                .unwrap_or_else(|| "?".to_string()),
        ),
    };
    let native = args.capture.base.native || args.capture.python.native_only;
    let formats = args
        .format
        .iter()
        .map(|format| format.cli_name())
        .collect::<Vec<_>>()
        .join(",");
    let mut body = format!(
        "target={target} duration={:?} rate={} mode={} format={} native={} subprocesses={}",
        args.duration,
        args.rate,
        args.mode.name(),
        formats,
        native,
        args.subprocesses,
    );
    if args.pid.is_none() && !args.command.is_empty() {
        body.push_str(&format!(" argv=\"{}\"", argv_summary(&args.command)));
    }
    body
}

fn dump_body(args: &DumpArgs) -> String {
    let target = if let Some(pid) = args.pid {
        format!("pid:{pid}")
    } else if let Some(core) = args.core.as_ref() {
        format!("core:{}", basename(&core.to_string_lossy()))
    } else {
        "?".to_string()
    };
    let native = args.base.native || args.python.native_only;
    let mut body = format!(
        "target={target} native={native} subprocesses={} locals={} opcodes={} no_source={} source_context={}",
        args.subprocesses,
        args.locals.is_some(),
        args.opcodes,
        args.no_source,
        args.source_context,
    );
    if let Some(mode) = args.locals {
        body.push_str(&format!(" locals_mode={}", mode.cli_name()));
    }
    body
}

fn replay_body(args: &ReplayArgs) -> String {
    let format = args
        .format
        .map(|f| f.as_output_format().cli_name())
        .unwrap_or_else(|| OutputFormat::default().cli_name());
    let inputs = match args.inputs.as_slice() {
        [single] => basename(single),
        many => format!("{} inputs", many.len()),
    };
    format!("input={} format={}", inputs, format)
}

/// Cap on the quoted `argv=` value. Stays well under the typical 1 KiB
/// rsyslog/journald message budget while leaving room for everything else on
/// the line.
const ARGV_CAP: usize = 120;

fn argv_summary(command: &[String]) -> String {
    let joined = command
        .iter()
        .map(|s| sanitize(&basename(s)))
        .collect::<Vec<_>>()
        .join(" ");
    if joined.len() <= ARGV_CAP {
        return joined;
    }
    let mut end = ARGV_CAP;
    while end > 0 && !joined.is_char_boundary(end) {
        end -= 1;
    }
    if let Some(space) = joined[..end].rfind(' ') {
        end = space;
    }
    format!("{}...", &joined[..end])
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '"' => '\'',
            c if c.is_control() => '?',
            c => c,
        })
        .collect()
}

fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(path)
        .to_string()
}

fn current_user() -> String {
    std::env::var("USER").unwrap_or_else(|_| "?".to_string())
}

fn send(message: &str) {
    let formatter = Formatter3164 {
        facility: Facility::LOG_USER,
        hostname: None,
        process: "chronon".into(),
        pid: std::process::id(),
    };
    if let Ok(mut writer) = syslog::unix(formatter) {
        let _ = writer.info(message);
    }
}

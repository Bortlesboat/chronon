//! Output helpers for CLI commands.

use chronon::error_messages::{permission_guidance, summarize_permission_detail};
use chronon::{Error as ChrononError, NativeThreadId, ThreadStatus};
use chronon_process::state::{process_liveness, ProcessLiveness};
use chronon_process::Pid;
use chronon_python_engine::runtime::{detect_live_python_version, DetectedPythonVersion};
use colored::Colorize;
use miette::{Diagnostic, GraphicalReportHandler, GraphicalTheme, Severity};
use std::error::Error;
use std::fmt;
use std::io;
use std::io::IsTerminal;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

pub(crate) mod symbols {
    pub(crate) const BULLET: &str = "●";
    pub(super) const THREAD_ICON: &str = "◎";
    pub(crate) const WARNING: &str = "⚠";
}

pub(crate) const INTERNAL_SUBPROCESS_PROFILER_ENV: &str = "CHRONON_SUBPROCESS_PROFILER";
pub(crate) const MERGE_BUNDLE_DIR_ENV: &str = "CHRONON_MERGE_BUNDLE_DIR";
pub(crate) const PYROSCOPE_BASIC_AUTH_ENV: &str = "CHRONON_PYROSCOPE_BASIC_AUTH";
pub(crate) const PYROSCOPE_BEARER_TOKEN_ENV: &str = "CHRONON_PYROSCOPE_BEARER_TOKEN";
pub(crate) const PYROSCOPE_HEADERS_ENV: &str = "CHRONON_INTERNAL_PYROSCOPE_HEADERS";

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum UiVerbosity {
    Normal,
    Quiet,
}

#[derive(Clone, Copy, PartialEq)]
enum UiEventKind {
    Progress,
    Info,
    Warning,
    Error,
    Summary,
}

/// Contributor rule for user-facing diagnostics:
/// lead with the concrete problem, then include only the most useful cause,
/// note, and fix lines. Avoid stacking vague wrappers like "failed to fail".
#[derive(Debug)]
pub(crate) struct CliDiagnostic {
    severity: Severity,
    summary: String,
    related: Vec<RelatedDiagnostic>,
    help: Option<String>,
}

impl CliDiagnostic {
    fn new(severity: Severity, summary: impl Into<String>) -> Self {
        Self {
            severity,
            summary: summary.into(),
            related: Vec::new(),
            help: None,
        }
    }

    pub(crate) fn error(summary: impl Into<String>) -> Self {
        Self::new(Severity::Error, summary)
    }

    pub(crate) fn warning(summary: impl Into<String>) -> Self {
        Self::new(Severity::Warning, summary)
    }

    fn related(mut self, severity: Severity, message: impl Into<String>) -> Self {
        push_related_if_present(&mut self.related, message.into(), severity);
        self
    }

    pub(crate) fn cause(self, cause: impl Into<String>) -> Self {
        self.related(Severity::Advice, cause)
    }

    pub(crate) fn detail(self, detail: impl Into<String>) -> Self {
        self.related(Severity::Advice, detail)
    }

    pub(crate) fn note(self, note: impl Into<String>) -> Self {
        self.related(Severity::Advice, note)
    }

    pub(crate) fn fix(mut self, fix: impl Into<String>) -> Self {
        set_if_present(&mut self.help, fix.into());
        self
    }

    pub(crate) fn render(&self) -> String {
        let mut rendered = String::new();
        if render_handler().render_report(&mut rendered, self).is_err() {
            return self.summary.clone();
        }
        let trimmed_len = rendered.trim_end().len();
        rendered.truncate(trimmed_len);
        rendered
    }
}

impl fmt::Display for CliDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.summary)
    }
}

impl Error for CliDiagnostic {}

impl Diagnostic for CliDiagnostic {
    fn severity(&self) -> Option<Severity> {
        Some(self.severity)
    }

    fn help<'a>(&'a self) -> Option<Box<dyn fmt::Display + 'a>> {
        self.help
            .as_ref()
            .map(|h| Box::new(h) as Box<dyn fmt::Display>)
    }

    fn related<'a>(&'a self) -> Option<Box<dyn Iterator<Item = &'a dyn Diagnostic> + 'a>> {
        if self.related.is_empty() {
            None
        } else {
            Some(Box::new(
                self.related.iter().map(|item| item as &dyn Diagnostic),
            ))
        }
    }
}

#[derive(Debug)]
struct RelatedDiagnostic {
    severity: Severity,
    message: String,
}

impl fmt::Display for RelatedDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for RelatedDiagnostic {}

impl Diagnostic for RelatedDiagnostic {
    fn severity(&self) -> Option<Severity> {
        Some(self.severity)
    }
}

fn diagnostic_width() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .map(|value| value.clamp(72, 110))
        .unwrap_or(92)
}

fn make_handler(theme: GraphicalTheme) -> GraphicalReportHandler {
    let mut theme = theme;
    theme.characters.advice = "•".to_string();
    GraphicalReportHandler::new_themed(theme)
        .with_width(diagnostic_width())
        .without_cause_chain()
        .with_show_related_as_nested(true)
}

/// Handler for terminal output (colored when stderr is a tty).
fn report_handler() -> &'static GraphicalReportHandler {
    use std::sync::OnceLock;
    static HANDLER: OnceLock<GraphicalReportHandler> = OnceLock::new();
    HANDLER.get_or_init(|| {
        let theme = if std::io::stderr().is_terminal() {
            GraphicalTheme::unicode()
        } else {
            GraphicalTheme::unicode_nocolor()
        };
        make_handler(theme)
    })
}

/// Handler for rendering to a String (never colored, so `.contains()`
/// checks work regardless of terminal state).
fn render_handler() -> &'static GraphicalReportHandler {
    use std::sync::OnceLock;
    static HANDLER: OnceLock<GraphicalReportHandler> = OnceLock::new();
    HANDLER.get_or_init(|| make_handler(GraphicalTheme::unicode_nocolor()))
}

fn push_related_if_present(lines: &mut Vec<RelatedDiagnostic>, value: String, severity: Severity) {
    let trimmed = value.trim();
    if !trimmed.is_empty()
        && !lines
            .iter()
            .any(|line| line.severity == severity && line.message == trimmed)
    {
        lines.push(RelatedDiagnostic {
            severity,
            message: trimmed.to_string(),
        });
    }
}

fn set_if_present(slot: &mut Option<String>, value: String) {
    let trimmed = value.trim();
    if !trimmed.is_empty() {
        *slot = Some(trimmed.to_string());
    }
}

fn write_best_effort<W: Write>(out: &mut W, args: fmt::Arguments<'_>) {
    let _ = out.write_fmt(args);
}

fn write_best_effort_line<W: Write>(out: &mut W, args: fmt::Arguments<'_>) {
    write_best_effort(out, args);
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

static PROGRESS_LINE_ACTIVE: AtomicBool = AtomicBool::new(false);
static UI_VERBOSITY: OnceLock<UiVerbosity> = OnceLock::new();

#[must_use]
fn current_ui_verbosity() -> UiVerbosity {
    *UI_VERBOSITY.get_or_init(|| UiVerbosity::Normal)
}

pub(crate) fn init_ui_verbosity(verbosity: UiVerbosity) {
    let _ = UI_VERBOSITY.set(verbosity);
    debug_assert_eq!(current_ui_verbosity(), verbosity);
}

#[must_use]
pub(crate) fn internal_subprocess_profiler_active() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| std::env::var_os(INTERNAL_SUBPROCESS_PROFILER_ENV).is_some())
}

#[must_use]
fn should_render_ui_event(kind: UiEventKind, verbosity: UiVerbosity) -> bool {
    match verbosity {
        UiVerbosity::Normal => true,
        UiVerbosity::Quiet => matches!(kind, UiEventKind::Warning | UiEventKind::Error),
    }
}

fn stderr_is_terminal() -> bool {
    std::io::stderr().is_terminal()
}

pub(in crate::cli) fn clear_progress_line_if_needed() {
    if !PROGRESS_LINE_ACTIVE.swap(false, Ordering::SeqCst) {
        return;
    }
    if !stderr_is_terminal() {
        return;
    }

    let mut stderr = std::io::stderr().lock();
    let _ = write!(stderr, "\r\x1b[2K");
    let _ = stderr.flush();
}

pub(crate) fn mark_progress_line_active() {
    PROGRESS_LINE_ACTIVE.store(true, Ordering::SeqCst);
}

fn clear_progress_line() {
    if !stderr_is_terminal() {
        return;
    }

    let mut stderr = std::io::stderr().lock();
    let _ = write!(stderr, "\r\x1b[2K");
    let _ = stderr.flush();
}

pub(crate) fn progress_ui_enabled() -> bool {
    should_render_ui_event(UiEventKind::Progress, current_ui_verbosity())
}

fn write_ui_message(kind: UiEventKind, newline: bool, args: fmt::Arguments<'_>) {
    if !should_render_ui_event(kind, current_ui_verbosity()) {
        return;
    }

    if kind != UiEventKind::Progress {
        if internal_subprocess_profiler_active() {
            clear_progress_line();
        } else {
            clear_progress_line_if_needed();
        }
    }

    let mut stderr = std::io::stderr().lock();
    if newline {
        write_best_effort_line(&mut stderr, args);
    } else {
        write_best_effort(&mut stderr, args);
        let _ = stderr.flush();
    }
}

pub(crate) fn emit_diagnostic(message: &CliDiagnostic) {
    let kind = match message.severity {
        Severity::Warning => UiEventKind::Warning,
        _ => UiEventKind::Error,
    };
    if !should_render_ui_event(kind, current_ui_verbosity()) {
        return;
    }

    if internal_subprocess_profiler_active() {
        clear_progress_line();
    } else {
        clear_progress_line_if_needed();
    }
    let _ = std::io::stdout().flush();
    let mut rendered = String::new();
    if report_handler()
        .render_report(&mut rendered, message)
        .is_err()
    {
        rendered = message.to_string();
    }
    let mut stderr = std::io::stderr().lock();
    write_best_effort_line(&mut stderr, format_args!("{}", rendered.trim_end()));
}

pub(crate) fn write_status_line(args: fmt::Arguments<'_>) {
    write_ui_message(UiEventKind::Info, true, args);
}

pub(crate) fn write_status(args: fmt::Arguments<'_>) {
    write_ui_message(UiEventKind::Info, false, args);
}

fn write_ui_line(kind: UiEventKind, args: fmt::Arguments<'_>) {
    write_ui_message(kind, true, args);
}

pub(crate) fn write_summary_line(args: fmt::Arguments<'_>) {
    write_ui_line(UiEventKind::Summary, args);
}

pub(crate) fn write_warning_line(args: fmt::Arguments<'_>) {
    write_ui_line(UiEventKind::Warning, args);
}

/// Emit the canonical "wrote a profile" summary. Suppressed under `--quiet`
/// and in subprocess profilers whose parent will print its own merged result.
pub(crate) fn write_profile_summary(output: &str, format: super::OutputFormat) {
    if internal_subprocess_profiler_active() {
        return;
    }
    write_summary_line(format_args!(
        "{} Wrote profile to {}",
        symbols::BULLET.green(),
        output.cyan().bold()
    ));
    if let Some(url) = format.viewer_url() {
        write_summary_line(format_args!("  Open at: {}", url.cyan()));
    }
}

pub(crate) fn fatal_with(message: CliDiagnostic) -> ! {
    emit_diagnostic(&message);
    process::exit(1);
}

pub(crate) fn warn_with(message: CliDiagnostic) {
    emit_diagnostic(&message);
}

/// Diagnostic for a PID with no live process behind it. Shared so the strict
/// single-target path and the best-effort `--subprocesses` sweep word a missing
/// target identically.
pub(crate) fn process_missing_diagnostic(pid: i32) -> CliDiagnostic {
    CliDiagnostic::error(format!("Process {pid} does not exist."))
        .detail("Chronon could not find a live process with that PID.")
        .fix("Check the PID and retry while the target is still running.")
}

pub(crate) fn ensure_process_exists(pid: i32) {
    match process_liveness(Pid::from_raw(pid)) {
        Ok(ProcessLiveness::Alive) => {}
        Ok(ProcessLiveness::Gone) => fatal_with(process_missing_diagnostic(pid)),
        Err(error) => fatal_with(target_error_diagnostic(
            format!("Chronon couldn't inspect process {pid}."),
            &error,
        )),
    }
}

pub(crate) fn error_chain_summary(error: &(dyn Error + 'static)) -> String {
    let outer = error.to_string();
    let mut root = error;
    while let Some(source) = root.source() {
        root = source;
    }
    let root = root.to_string();

    if outer.trim().is_empty() {
        return root;
    }
    if root.trim().is_empty() || outer.ends_with(&root) {
        return outer;
    }
    format!("{outer}: {root}")
}

pub(crate) fn source_error_diagnostic(
    summary: impl Into<String>,
    context: impl AsRef<str>,
    source: &(dyn Error + 'static),
    permission_denied: bool,
    fallback_fix: impl Into<String>,
) -> CliDiagnostic {
    let context = context.as_ref();
    let chain = error_chain_summary(source);
    let cause = if context.is_empty() {
        chain
    } else {
        format!("{context}: {chain}")
    };

    if permission_denied {
        return permission_error_diagnostic(
            CliDiagnostic::error(summary),
            &ChrononError::permission_denied(cause),
        );
    }

    CliDiagnostic::error(summary).cause(cause).fix(fallback_fix)
}

fn add_permission_guidance(mut message: CliDiagnostic) -> CliDiagnostic {
    let guidance = permission_guidance();
    message = message.detail(guidance.context);
    for detail in guidance.details {
        message = message.note(*detail);
    }
    message.fix(guidance.help)
}

fn path_write_error_diagnostic(
    severity: Severity,
    summary: String,
    path: &str,
    err: &io::Error,
    generic_cause: String,
    generic_fix: &str,
) -> CliDiagnostic {
    if matches!(err.kind(), io::ErrorKind::PermissionDenied) {
        return CliDiagnostic::new(severity, summary)
            .cause(format!(
                "The operating system denied access while creating or updating `{path}` ({err})."
            ))
            .fix("Choose an output path in a writable directory, or update the file/directory permissions and retry.");
    }

    if matches!(err.kind(), io::ErrorKind::NotFound) {
        return CliDiagnostic::new(severity, summary)
            .cause(format!(
                "The parent directory for `{path}` does not exist, or part of the path could not be resolved ({err})."
            ))
            .fix("Create the destination directory first, or retry with `-o` pointing at an existing path.");
    }

    if matches!(err.raw_os_error(), Some(libc::ENOSPC | libc::EDQUOT)) {
        return CliDiagnostic::new(severity, summary)
            .cause(format!(
                "The filesystem ran out of space while Chronon was writing `{path}` ({err})."
            ))
            .fix("Free disk space or quota, then retry the profile export.");
    }

    CliDiagnostic::new(severity, summary)
        .cause(generic_cause)
        .fix(generic_fix)
}

/// Walk the error chain once, collecting both the permission detail string
/// and any `WithContext` breadcrumbs in a single pass.
struct PermissionChainInfo {
    detail: String,
    contexts: Vec<String>,
}

fn walk_permission_chain(err: &ChrononError) -> PermissionChainInfo {
    // Pre-compute the OS error detail if available; the chain walk below
    // still collects contexts regardless.
    let os_detail = err.os_error_code().map(|code| {
        let os_error = std::io::Error::from_raw_os_error(code);
        format!("The kernel rejected Chronon's attempt to read the target process ({os_error}).")
    });

    // Single walk: collect contexts and (when needed) look for PermissionDenied.
    let mut contexts = Vec::new();
    let mut permission_detail: Option<String> = None;
    let mut current: Option<&(dyn Error + 'static)> = Some(err);

    while let Some(source) = current {
        if let Some(chronon_err) = source.downcast_ref::<ChrononError>() {
            match chronon_err {
                ChrononError::WithContext { context, .. } => {
                    let trimmed = context.trim().trim_end_matches('.');
                    if !trimmed.is_empty() {
                        contexts.push(trimmed.to_string());
                    }
                }
                ChrononError::PermissionDenied { detail, .. }
                    if os_detail.is_none() && permission_detail.is_none() =>
                {
                    let detail = summarize_permission_detail(detail);
                    if !detail.is_empty() {
                        permission_detail = Some(format!(
                            "The operating system denied Chronon's request to inspect the target process ({detail})."
                        ));
                    }
                }
                _ => {}
            }
        }
        current = source.source();
    }

    let detail = os_detail.or(permission_detail).unwrap_or_else(|| {
        format!(
            "Underlying error: {}.",
            summarize_permission_detail(&err.to_string()).trim_end_matches('.')
        )
    });

    PermissionChainInfo { detail, contexts }
}

fn format_permission_context_line(context: &str, is_last: bool) -> String {
    let prefix = if is_last {
        "Immediate failure point"
    } else {
        "Operation stage"
    };
    format!("{prefix}: {context}.")
}

#[cfg(target_os = "linux")]
fn yama_ptrace_scope_note() -> Option<String> {
    let scope = std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope")
        .ok()?
        .trim()
        .parse::<u8>()
        .ok()?;

    match scope {
        1 => Some(
            "This machine has `/proc/sys/kernel/yama/ptrace_scope = 1`, so same-user attaches are limited to child processes unless Chronon runs with elevated privileges."
                .to_string(),
        ),
        2 => Some(
            "This machine has `/proc/sys/kernel/yama/ptrace_scope = 2`, so only privileged processes may trace other processes."
                .to_string(),
        ),
        3 => Some(
            "This machine has `/proc/sys/kernel/yama/ptrace_scope = 3`, which disables ptrace attaches until the setting is lowered."
                .to_string(),
        ),
        _ => None,
    }
}

pub(crate) fn permission_error_diagnostic(
    message: CliDiagnostic,
    err: &ChrononError,
) -> CliDiagnostic {
    let mut diagnostic = add_permission_guidance(message);

    let chain_info = walk_permission_chain(err);
    for (index, context) in chain_info.contexts.iter().enumerate() {
        diagnostic = diagnostic.note(format_permission_context_line(
            context,
            index + 1 == chain_info.contexts.len(),
        ));
    }

    diagnostic = diagnostic.cause(chain_info.detail);

    #[cfg(target_os = "linux")]
    if matches!(err.os_error_code(), Some(libc::EPERM | libc::EACCES)) {
        if let Some(note) = yama_ptrace_scope_note() {
            diagnostic = diagnostic.note(note);
        }
    }

    diagnostic
}

pub(crate) fn target_error_diagnostic(
    summary: impl Into<String>,
    err: &ChrononError,
) -> CliDiagnostic {
    if err.is_permission_denied() {
        permission_error_diagnostic(CliDiagnostic::error(summary), err)
    } else {
        CliDiagnostic::error(summary).cause(error_chain_summary(err))
    }
}

pub(crate) fn output_write_error_diagnostic(path: &str, err: &io::Error) -> CliDiagnostic {
    path_write_error_diagnostic(
        Severity::Error,
        format!("Chronon collected samples, but couldn't write `{path}`."),
        path,
        err,
        format!("Chronon finished profiling, but finalizing `{path}` failed: {err}"),
        "Check the output path and retry. If this keeps happening, try a simpler output format such as `--format binary` or `--format stackcollapse`.",
    )
}

pub(crate) fn pyroscope_upload_error_diagnostic(err: &io::Error) -> CliDiagnostic {
    CliDiagnostic::error(
        "Chronon collected samples, but couldn't upload any profile windows to Pyroscope.",
    )
    .cause(err.to_string())
    .detail(
        "HTTP 400 usually indicates an invalid profile, label, or header; 401/403 indicates an authentication or tenant mismatch; 429/5xx indicates server-side throttling or failure.",
    )
    .fix(
        "Verify --pyroscope-base-url is reachable, then check the --pyroscope-service-name, authentication, tenant, label, and header options.",
    )
}

pub(crate) fn output_path_check_error_diagnostic(path: &str, err: &io::Error) -> CliDiagnostic {
    path_write_error_diagnostic(
        Severity::Error,
        format!("Chronon cannot write to `{path}` — aborting before profiling starts."),
        path,
        err,
        format!("Chronon could not open `{path}` for writing: {err}"),
        "Choose a writable output path with `-o`, or fix the directory permissions before retrying.",
    )
}

fn probe_output_path_writable(path: &str) -> io::Result<()> {
    let path = Path::new(path);
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => open_output_probe(path),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "output path is not a regular file",
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => probe_new_output_path(path),
        Err(err) => Err(err),
    }
}

pub(crate) fn ensure_output_path_writable(path: &str) {
    if let Err(err) = probe_output_path_writable(path) {
        fatal_with(output_path_check_error_diagnostic(path, &err));
    }
}

fn open_output_probe(path: &Path) -> io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .truncate(false)
        .open(path)
        .map(drop)
}

fn probe_new_output_path(path: &Path) -> io::Result<()> {
    let parent = output_parent(path);
    for attempt in 0..100 {
        let probe = parent.join(format!(
            ".chronon-write-check-{}-{attempt}.tmp",
            process::id()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
        {
            Ok(file) => {
                drop(file);
                std::fs::remove_file(&probe)?;
                return Ok(());
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create a temporary output probe",
    ))
}

fn output_parent(path: &Path) -> PathBuf {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

pub(crate) fn nfs_output_warning_diagnostic(path: &str) -> CliDiagnostic {
    CliDiagnostic::warning(format!("Output path `{path}` is on an NFS filesystem."))
        .detail(
            "Chronon streams profile data to disk as it samples, so writing to NFS adds \
             network latency to every sample and can noticeably slow the run.",
        )
        .fix("Point `-o` at local storage (e.g. /tmp) and copy the result afterward.")
}

pub(crate) fn snapshot_write_error_diagnostic(path: &str, err: &io::Error) -> CliDiagnostic {
    path_write_error_diagnostic(
        Severity::Warning,
        format!("Chronon couldn't write snapshot `{path}`."),
        path,
        err,
        format!("Chronon couldn't finalize snapshot `{path}`: {err}"),
        "Check the snapshot output path and ensure Chronon can write there, then request another snapshot.",
    )
}

/// Build a summary line for a non-Python process, including the program name when known.
pub(crate) fn non_python_summary(pid: i32) -> String {
    match chronon::process_name(pid) {
        Some(program) => format!("Process {pid} is running `{program}`, not Python."),
        None => format!("Process {pid} is not running Python."),
    }
}

/// Structured wording for a detected-but-unsupported Python runtime.
pub(crate) struct UnsupportedPythonRuntimeMessage {
    pub(crate) summary: String,
    pub(crate) cause: String,
    pub(crate) fix: &'static str,
}

/// Build user-facing copy for a detected Python runtime Chronon cannot profile.
#[must_use]
pub(crate) fn unsupported_python_runtime_message(
    version: &DetectedPythonVersion,
) -> UnsupportedPythonRuntimeMessage {
    if version.is_upstream_312() {
        return UnsupportedPythonRuntimeMessage {
            summary: format!("Chronon can't profile Python stacks from upstream CPython {version}."),
            cause: format!(
                "Detected upstream CPython {version}. Upstream CPython 3.12 does not publish the debug-offset table Chronon uses to walk Python frames. Chronon supports upstream CPython 3.13+ and Chronon's patched 3.12 runtime."
            ),
            fix: "Retry with Python 3.13+ or a Chronon-patched 3.12 build. If you only need native frames, use `--native-only`.",
        };
    }

    if version.is_supported_upstream_runtime() {
        return UnsupportedPythonRuntimeMessage {
            summary: format!(
                "Chronon found CPython {version}, but this build does not expose a supported runtime layout."
            ),
            cause: format!(
                "Detected CPython {version}, but this process does not expose the upstream runtime layout Chronon expects. This usually means the interpreter is a custom build or its debug-offset data differs from upstream CPython."
            ),
            fix: "Retry with an upstream CPython build that exposes debug offsets, or use `--native-only` if you only need native frames.",
        };
    }

    UnsupportedPythonRuntimeMessage {
        summary: format!("Chronon can't profile Python stacks from CPython {version}."),
        cause: format!(
            "Detected CPython {version}. Chronon supports upstream CPython 3.13+ and Chronon's patched 3.12 runtime for Python stack collection. CPython 3.11 and older do not publish the debug-offset data this unwinder relies on."
        ),
        fix: "Retry with Python 3.13+ or use `--native-only` if you only need native frames.",
    }
}

impl From<UnsupportedPythonRuntimeMessage> for CliDiagnostic {
    fn from(message: UnsupportedPythonRuntimeMessage) -> Self {
        Self::error(message.summary)
            .cause(message.cause)
            .fix(message.fix)
    }
}

pub(crate) fn version_is_definitively_unsupported(version: &DetectedPythonVersion) -> bool {
    !version.is_supported_upstream_runtime() && !version.is_upstream_312()
}

pub(crate) fn detected_unsupported_python_runtime(
    pid: i32,
) -> Option<UnsupportedPythonRuntimeMessage> {
    let version = detect_live_python_version(pid)?;
    if !version_is_definitively_unsupported(&version) {
        return None;
    }
    Some(unsupported_python_runtime_message(&version))
}

pub(crate) fn target_pid_diagnostic(
    summary: impl Into<String>,
    err: &ChrononError,
    pid: i32,
) -> CliDiagnostic {
    if err.is_not_python() {
        if let Some(message) = detected_unsupported_python_runtime(pid) {
            return message.into();
        }

        if let Some(program) = chronon::process_name(pid) {
            return CliDiagnostic::error(format!("Process {pid} is running `{program}`, not Python."))
                .cause("Chronon's default mode can only collect Python frames once a Python interpreter is running.")
                .fix("Retry with `--native` to capture native stacks, or use `--native-only` to skip Python stack collection entirely.");
        }
    }

    target_error_diagnostic(summary, err)
}

fn format_thread_status(status: ThreadStatus) -> String {
    let mut badges = Vec::new();

    if status.contains(ThreadStatus::HAS_GIL) {
        badges.push("GIL".black().on_green().bold().to_string());
    }
    if status.contains(ThreadStatus::ON_CPU) {
        badges.push("CPU".black().on_cyan().bold().to_string());
    }
    if status.contains(ThreadStatus::GIL_REQUESTED) {
        badges.push("WAIT".black().on_yellow().bold().to_string());
    }
    if status.contains(ThreadStatus::HAS_EXCEPTION) {
        badges.push("ERR".white().on_red().bold().to_string());
    }
    if status.contains(ThreadStatus::UNKNOWN) {
        badges.push("???".black().on_white().to_string());
    }

    if badges.is_empty() {
        "IDLE".black().on_bright_black().to_string()
    } else {
        badges.join(" ")
    }
}

pub(crate) fn print_thread_header(
    out: &mut impl Write,
    thread_id: NativeThreadId,
    status: ThreadStatus,
) -> io::Result<()> {
    let status_badges = format_thread_status(status);
    writeln!(
        out,
        "\n    {} {} {} {}",
        symbols::THREAD_ICON.blue(),
        "Thread".blue(),
        format!("{thread_id}").cyan().bold(),
        status_badges
    )
}

pub(crate) fn print_no_frames(out: &mut impl Write) -> io::Result<()> {
    writeln!(out, "      {}", "(no frames)".bright_black().italic())
}

/// Buffered stdout writer that adapts to its destination: line-buffered when
/// stdout is a terminal (so each line shows up immediately during slow work),
/// block-buffered when piped to another program (better throughput). Mirrors
/// ripgrep's `grep::cli::stdout` strategy.
pub(crate) struct BufferedStdout<'a>(BufferedStdoutKind<'a>);

enum BufferedStdoutKind<'a> {
    Line(io::LineWriter<io::StdoutLock<'a>>),
    Block(io::BufWriter<io::StdoutLock<'a>>),
}

// 64KiB block buffer comfortably holds a many-thread `chronon dump` (50 threads
// × ~30 colored frames) in one syscall. Default 8KiB would flush ~8 times.
const BLOCK_BUFFER_CAPACITY: usize = 64 * 1024;

impl BufferedStdout<'_> {
    fn inner(&mut self) -> &mut dyn Write {
        match &mut self.0 {
            BufferedStdoutKind::Line(w) => w,
            BufferedStdoutKind::Block(w) => w,
        }
    }
}

/// Run `f` with a fresh [`BufferedStdout`], then flush. Convenience wrapper
/// for command entry points so each command's `run()` doesn't repeat the
/// lock / build / flush dance.
pub(crate) fn with_buffered_stdout<F, R>(f: F) -> io::Result<R>
where
    F: FnOnce(&mut BufferedStdout<'_>) -> io::Result<R>,
{
    let stdout = io::stdout();
    let kind = if stdout.is_terminal() {
        BufferedStdoutKind::Line(io::LineWriter::new(stdout.lock()))
    } else {
        BufferedStdoutKind::Block(io::BufWriter::with_capacity(
            BLOCK_BUFFER_CAPACITY,
            stdout.lock(),
        ))
    };
    let mut out = BufferedStdout(kind);
    let value = f(&mut out)?;
    out.flush()?;
    Ok(value)
}

impl Write for BufferedStdout<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner().write(buf)
    }

    // Forward write_all / write_vectored so we keep the inner LineWriter /
    // BufWriter's optimized paths instead of falling back to the default
    // `write`-in-a-loop shim.
    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        self.inner().write_all(buf)
    }

    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        self.inner().write_vectored(bufs)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner().flush()
    }
}

#[cfg(test)]
mod tests {
    use super::CliDiagnostic;
    use chronon::Error as ChrononError;

    #[test]
    fn output_probe_does_not_create_missing_final_path() {
        let temp = tempfile::TempDir::new().unwrap();
        let output = temp.path().join("profile.svg");

        super::probe_output_path_writable(output.to_str().unwrap()).unwrap();

        assert!(!output.exists());
    }

    #[test]
    fn output_probe_rejects_non_regular_path() {
        let temp = tempfile::TempDir::new().unwrap();
        let output = temp.path().join("output-dir");
        std::fs::create_dir(&output).unwrap();

        let err = super::probe_output_path_writable(output.to_str().unwrap()).unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[cfg(unix)]
    #[test]
    fn output_probe_rejects_fifo_path() {
        use nix::sys::stat::Mode;
        use nix::unistd::mkfifo;

        let temp = tempfile::TempDir::new().unwrap();
        let output = temp.path().join("profile.fifo");
        mkfifo(&output, Mode::from_bits_truncate(0o600)).unwrap();

        let err = super::probe_output_path_writable(output.to_str().unwrap()).unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn skips_empty_sections() {
        let rendered = CliDiagnostic::warning("Switching to native-only profiling.")
            .detail("  ")
            .cause("")
            .note("\n")
            .render();

        assert!(rendered.contains("Switching to native-only profiling."));
    }

    #[test]
    fn permission_diagnostic_adds_guidance() {
        let err = ChrononError::permission_denied("ptrace seize failed: Operation not permitted");
        let rendered =
            super::target_error_diagnostic("Chronon couldn't attach to process 1234.", &err)
                .render();

        assert!(rendered.contains("Chronon couldn't attach to process 1234."));
        assert!(rendered.contains(
            "The operating system denied Chronon's request to inspect the target process"
        ));
        assert!(rendered.contains("ptrace seize failed: Operation not permitted"));
        assert!(!rendered.contains("Underlying error:"));
    }

    #[test]
    fn non_permission_diagnostic_has_no_guidance() {
        let err = ChrononError::ProcessNotFound { pid: 1234 };
        let rendered =
            super::target_error_diagnostic("Chronon couldn't attach to process 1234.", &err)
                .render();

        assert!(rendered.contains("Chronon couldn't attach to process 1234."));
        assert!(rendered.contains("process 1234 not found"));
        assert!(!rendered.contains("sudo"));
    }

    #[test]
    fn permission_error_diagnostic_uses_underlying_os_reason() {
        let err =
            ChrononError::memory_read(0x1234, 16, std::io::Error::from_raw_os_error(libc::EPERM));
        let rendered =
            super::target_error_diagnostic("Chronon couldn't attach to process 1234.", &err)
                .render();

        assert!(rendered.contains("Chronon couldn't attach to process 1234."));
        assert!(
            rendered.contains("The kernel rejected Chronon's attempt to read the target process")
        );
        assert!(rendered.contains("os error 1"));
        assert!(!rendered.contains("Underlying error: failed to read 16 bytes at address 0x1234."));
    }

    #[test]
    fn formats_old_python_runtime_message() {
        use chronon_python_engine::runtime::DetectedPythonVersion;
        let message = super::unsupported_python_runtime_message(&DetectedPythonVersion {
            major: 3,
            minor: 11,
            patch: Some(9),
            release_flags: None,
            build_suffix: None,
        });

        assert!(message.summary.contains("CPython 3.11.9"));
        assert!(message.cause.contains("CPython 3.11.9"));
        assert!(message.cause.contains("3.13+"));
    }

    #[test]
    fn permission_error_diagnostic_shows_context_chain_without_memory_read_wrapper() {
        let err =
            ChrononError::memory_read(0x1234, 16, std::io::Error::from_raw_os_error(libc::EPERM))
                .with_context(
                    "while reading the Python debug-offset header from PyRuntime at 0x1234",
                )
                .with_context("while discovering Python runtime layout information");
        let rendered =
            super::target_error_diagnostic("Chronon couldn't attach to process 1234.", &err)
                .render();

        assert!(rendered
            .contains("Operation stage: while discovering Python runtime layout information."));
        assert!(rendered
            .contains("Immediate failure point: while reading the Python debug-offset header"));
        assert!(rendered.contains("PyRuntime"));
        assert!(rendered.contains("0x1234"));
        assert!(!rendered.contains("failed to read 16 bytes at address 0x1234"));
    }

    #[test]
    fn output_write_diagnostic_mentions_writable_path_for_permission_denied() {
        let err = std::io::Error::from_raw_os_error(libc::EACCES);
        let rendered = super::output_write_error_diagnostic("profile.svg", &err).render();

        assert!(rendered.contains("couldn't write `profile.svg`"));
        assert!(rendered.contains("denied access while creating or updating `profile.svg`"));
        assert!(rendered.contains("writable directory"));
    }

    #[test]
    fn output_write_diagnostic_mentions_missing_parent_directory() {
        let err = std::io::Error::from_raw_os_error(libc::ENOENT);
        let rendered = super::output_write_error_diagnostic("tmp/out/profile.svg", &err).render();

        assert!(rendered.contains("couldn't write `tmp/out/profile.svg`"));
        assert!(rendered.contains("parent directory"));
        assert!(rendered.contains("Create the destination directory first"));
    }

    #[test]
    fn pyroscope_upload_diagnostic_explains_status_classes() {
        let err = std::io::Error::other(
            "Pyroscope upload failed with HTTP 401 Unauthorized: invalid token",
        );
        let rendered = super::pyroscope_upload_error_diagnostic(&err).render();

        assert!(rendered.contains("couldn't upload any profile windows"));
        assert!(rendered.contains("401 Unauthorized"));
        assert!(rendered.contains("authentication or tenant mismatch"));
        assert!(rendered.contains("--pyroscope-base-url"));
    }
}

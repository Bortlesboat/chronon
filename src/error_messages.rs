//! Shared user-facing error wording.
//!
//! Every message should answer three questions for the user:
//!   1. What went wrong? (the problem)
//!   2. Why did it happen? (the cause / constraint)
//!   3. What should they try next? (the fix)

use std::path::Path;

/// Platform-specific guidance for permission-denied failures.
#[derive(Debug, Clone, Copy)]
pub struct PermissionGuidance {
    /// Short platform-specific explanation line.
    pub context: &'static str,
    /// Additional notes that help the user unblock themselves.
    pub details: &'static [&'static str],
    /// Action-oriented remediation text.
    pub help: &'static str,
    /// Compact help for one-line surfaces.
    pub inline_help: &'static str,
}

#[cfg(target_os = "linux")]
const PERMISSION_GUIDANCE: PermissionGuidance = PermissionGuidance {
    context: "Linux blocked Chronon from inspecting the target process.",
    details: &[
        "Chronon reads the target process through ptrace. The kernel only allows that when Chronon runs as the same user as the target, or with elevated privileges.",
        "Inside Docker, the container usually needs `--cap-add=SYS_PTRACE` (or `--privileged`) before profiling can work.",
    ],
    help: "Retry with `sudo -E chronon ...`. If sudo is not an option, grant CAP_SYS_PTRACE to the chronon binary or temporarily set `/proc/sys/kernel/yama/ptrace_scope` to `0`.",
    inline_help: "Retry with elevated privileges (`sudo -E`), or grant CAP_SYS_PTRACE to the binary.",
};

#[cfg(target_os = "macos")]
const PERMISSION_GUIDANCE: PermissionGuidance = PermissionGuidance {
    context: "macOS blocked Chronon from inspecting the target process.",
    details: &[
        "Profiling another process requires elevated privileges on macOS because the kernel restricts `task_for_pid()` to root or specifically entitled binaries.",
        "System Integrity Protection (SIP) prevents profiling Apple's system Python (`/usr/bin/python3`) even when running with sudo.",
    ],
    help: "Retry with `sudo -E chronon ...`. If the target is Apple's system Python, install Python from python.org, Homebrew, or pyenv instead.",
    inline_help: "Retry with elevated privileges (`sudo -E`). Apple's system Python cannot be profiled.",
};

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const PERMISSION_GUIDANCE: PermissionGuidance = PermissionGuidance {
    context: "The operating system blocked Chronon from inspecting the target process.",
    details: &["Chronon needs permission to read the target process's memory before it can collect stack traces."],
    help: "Retry with elevated privileges or adjust the OS policy that controls process tracing.",
    inline_help: "Retry with elevated privileges (`sudo -E`), or adjust the OS policy that controls process tracing.",
};

/// Return the shared permission guidance for the current platform.
#[must_use]
pub fn permission_guidance() -> &'static PermissionGuidance {
    &PERMISSION_GUIDANCE
}

/// Condense verbose low-level permission errors for user-facing diagnostics.
///
/// This function intentionally does not try to classify errors by substring.
/// It only trims the detail to the first non-empty line so the diagnostic stays
/// readable without guessing semantics from raw error text.
#[must_use]
pub fn summarize_permission_detail(detail: &str) -> String {
    detail
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_string()
}

/// Format a permission-denied error for compact string-based surfaces.
#[must_use]
pub fn format_permission_denied(error: &crate::Error) -> String {
    if error.is_self_ptrace_denied() {
        return concat!(
            "Chronon blocked ptrace on the process's own PID. ",
            "Linux does not allow a process to ptrace its own threads. ",
            "Use native=True only when profiling a different process."
        )
        .to_string();
    }

    let guidance = permission_guidance();
    let detail = summarize_permission_detail(&error.to_string());
    if detail.is_empty() {
        format!(
            "Chronon does not have permission to access the target process. {}",
            guidance.inline_help
        )
    } else {
        format!(
            "Chronon does not have permission to access the target process ({detail}). {}",
            guidance.inline_help
        )
    }
}

/// Message for non-Python targets (shared by the public API and Python bindings).
#[must_use]
pub fn not_python_message() -> &'static str {
    "The target process is not a Python interpreter. Chronon's default mode reads Python stack frames, so it only works once a Python runtime is present. Enable native profiling to profile non-Python code instead."
}

/// Render a concise program name for user-facing diagnostics.
#[must_use]
pub fn program_display_name(executable: &str) -> String {
    Path::new(executable)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or(executable)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarize_permission_detail_uses_first_non_empty_line() {
        let rendered =
            summarize_permission_detail("\n task_for_pid failed: (os/kern) failure\nmore");
        assert_eq!(rendered, "task_for_pid failed: (os/kern) failure");
    }
}

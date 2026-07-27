//! Capture-environment helpers shared across collectors.
//!
//! Resolves the host and user a profile was captured on. Both fall back to
//! `"unknown"` so callers always get a usable string.

/// Resolve the current host name.
///
/// Uses the OS host name, falling back to `$HOSTNAME`, then `"unknown"`.
#[must_use]
pub fn current_host() -> String {
    hostname::get()
        .ok()
        .and_then(|name| name.into_string().ok())
        .filter(|name| !name.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Resolve the current user name.
///
/// Reads `$USER`, then `$LOGNAME`, then `$USERNAME`, falling back to
/// `"unknown"`.
#[must_use]
pub fn current_user() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "unknown".to_string())
}

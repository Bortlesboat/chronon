//! CLI tests that run the built `chronon` binary.

#[path = "../common/mod.rs"]
mod common;
#[cfg(target_os = "linux")]
#[path = "../common/core_file.rs"]
mod core_file;

mod commands;
#[cfg(unix)]
mod control;
#[cfg(target_os = "linux")]
mod native_exec;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod native_only;
#[cfg(target_os = "linux")]
mod stderr_deadlock;

//! Output helpers for CLI commands.

use chronon::{NativeThreadId, ThreadStatus};
use colored::Colorize;
use std::process;

pub mod symbols {
    pub const ARROW: &str = "→";
    pub const BULLET: &str = "●";
    pub const THREAD_ICON: &str = "◎";
    pub const FRAME_CONNECTOR: &str = "├";
    pub const FRAME_END: &str = "╰";
    pub const WARNING: &str = "⚠";
}

// ANSI color codes for benchmark output
pub const RESET: &str = "\x1b[0m";
pub const BOLD: &str = "\x1b[1m";
pub const RED: &str = "\x1b[31m";
pub const GREEN: &str = "\x1b[32m";
pub const YELLOW: &str = "\x1b[33m";
pub const BLUE: &str = "\x1b[34m";
pub const MAGENTA: &str = "\x1b[35m";
pub const CYAN: &str = "\x1b[36m";
pub const BOLD_GREEN: &str = "\x1b[1;32m";
pub const BOLD_RED: &str = "\x1b[1;31m";
pub const BOLD_CYAN: &str = "\x1b[1;36m";
pub const BOLD_YELLOW: &str = "\x1b[1;33m";
pub const BOLD_MAGENTA: &str = "\x1b[1;35m";

pub fn fatal_error(message: &str, error: impl std::fmt::Display) -> ! {
    eprintln!(
        "{} {}: {}",
        "Error:".red().bold(),
        message,
        error.to_string().yellow()
    );
    process::exit(1);
}

pub fn fatal(message: impl std::fmt::Display) -> ! {
    eprintln!("{} {}", "Error:".red().bold(), message.to_string().yellow());
    process::exit(1);
}

pub fn warn(message: &str) {
    eprintln!("{} {}", "Warning:".yellow().bold(), message);
}

pub fn format_thread_status(status: ThreadStatus) -> String {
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

pub fn print_interpreter_header(interp_id: i64) {
    println!(
        "\n  {} {}",
        "Interpreter".bright_black(),
        format!("#{interp_id}").white().bold()
    );
}

pub fn print_thread_header(thread_id: NativeThreadId, status: ThreadStatus) {
    let status_badges = format_thread_status(status);
    println!(
        "\n    {} {} {} {}",
        symbols::THREAD_ICON.blue(),
        "Thread".blue(),
        format!("{thread_id}").cyan().bold(),
        status_badges
    );
}

pub fn print_no_frames() {
    println!(
        "      {} {}",
        symbols::FRAME_END.bright_black(),
        "(no frames)".bright_black().italic()
    );
}

pub fn print_incomplete_warning(reason: &str) {
    println!(
        "      {} {}",
        symbols::WARNING.yellow(),
        format!("Warning: incomplete stack trace - {reason}").yellow()
    );
}

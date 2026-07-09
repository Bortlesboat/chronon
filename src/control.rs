//! Runtime control channel for profiling sessions.
//!
//! Inspired by Linux `perf record --control`, this module provides a
//! mechanism for external processes to send commands to a running
//! profiling session over a Unix socket or named pipe (FIFO).
//!
//! Supported commands:
//! - `enable`   : resume sample collection
//! - `disable`  : pause sample collection (profiling keeps running, samples are discarded)
//! - `snapshot` : flush current data to disk and continue with a fresh collector
//! - `stop`     : stop profiling gracefully (equivalent to Ctrl-C)
//!
//! For `unix:` transport, each command receives a one-line response:
//! - `ok <command> [detail]`
//! - `err <command> <message>`

use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use nix::sys::stat::Mode;
use nix::unistd::mkfifo;

const CONTROL_LINE_BUF_CAPACITY: usize = 64;
const CONTROL_RESPONSE_BUF_CAPACITY: usize = 128;
#[cfg(test)]
const RESPONSE_FIXED_OVERHEAD: usize = 32;
const FIFO_MODE_BITS: libc::mode_t = 0o644;

/// A command received over the control channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlCommand {
    /// Resume sample collection.
    Enable,
    /// Pause sample collection (keep profiling, discard samples).
    Disable,
    /// Flush current data to disk with a sequenced filename, continue profiling.
    Snapshot,
    /// Stop profiling gracefully.
    Stop,
}

/// Transport type for the control channel.
#[derive(Debug)]
enum Transport {
    /// Unix domain socket (e.g., `unix:/tmp/chronon-ctl.sock`)
    UnixSocket(PathBuf),
    /// Named pipe / FIFO (e.g., `fifo:/tmp/chronon-ctl`)
    Fifo(PathBuf),
}

/// Parse a control channel specification string.
///
/// Accepted formats:
/// - `unix:<path>` (Unix domain socket)
/// - `fifo:<path>` (Named pipe / FIFO)
/// - `<path>` (defaults to FIFO)
pub fn parse_control_spec(spec: &str) -> Result<ControlChannel, String> {
    let (transport, path) = if let Some(rest) = spec.strip_prefix("unix:") {
        (Transport::UnixSocket(PathBuf::from(rest)), rest)
    } else if let Some(rest) = spec.strip_prefix("fifo:") {
        (Transport::Fifo(PathBuf::from(rest)), rest)
    } else {
        (Transport::Fifo(PathBuf::from(spec)), spec)
    };

    if path.is_empty() {
        return Err("Control channel path cannot be empty".to_string());
    }

    ControlChannel::new(transport)
}

/// A control channel that receives commands from an external process.
pub struct ControlChannel {
    inner: ControlChannelInner,
    /// Path to clean up on drop.
    cleanup_path: PathBuf,
    /// Scratch buffer reused for Unix response lines.
    response_buf: String,
}

enum ControlChannelInner {
    UnixSocket {
        listener: UnixListener,
        /// Current connected client, if any.
        reader: Option<BufReader<std::os::unix::net::UnixStream>>,
        line_buf: String,
    },
    Fifo {
        reader: BufReader<std::fs::File>,
        line_buf: String,
    },
}

impl ControlChannel {
    fn new(transport: Transport) -> Result<Self, String> {
        match transport {
            Transport::UnixSocket(path) => {
                // Remove stale socket if it exists.
                if path.exists() {
                    std::fs::remove_file(&path).map_err(|e| {
                        format!("Failed to remove stale socket {}: {e}", path.display())
                    })?;
                }

                let listener = UnixListener::bind(&path)
                    .map_err(|e| format!("Failed to bind Unix socket {}: {e}", path.display()))?;
                listener
                    .set_nonblocking(true)
                    .map_err(|e| format!("Failed to set socket non-blocking: {e}"))?;

                Ok(Self {
                    inner: ControlChannelInner::UnixSocket {
                        listener,
                        reader: None,
                        line_buf: String::with_capacity(CONTROL_LINE_BUF_CAPACITY),
                    },
                    cleanup_path: path,
                    response_buf: String::with_capacity(CONTROL_RESPONSE_BUF_CAPACITY),
                })
            }
            Transport::Fifo(path) => {
                create_fifo(&path)?;

                // Open the FIFO in read-write mode so the open doesn't block
                // waiting for a writer, and so the reader doesn't get EOF when
                // the last writer disconnects.
                let file = open_fifo_nonblocking(&path)?;
                let reader = BufReader::new(file);

                Ok(Self {
                    inner: ControlChannelInner::Fifo {
                        reader,
                        line_buf: String::with_capacity(CONTROL_LINE_BUF_CAPACITY),
                    },
                    cleanup_path: path,
                    response_buf: String::with_capacity(CONTROL_RESPONSE_BUF_CAPACITY),
                })
            }
        }
    }

    /// Try to read a command without blocking. Returns `None` if no command
    /// is available, or `Some(command)` if one was received.
    pub fn try_recv(&mut self) -> Option<ControlCommand> {
        match &mut self.inner {
            ControlChannelInner::UnixSocket {
                listener,
                reader,
                line_buf,
            } => {
                // Accept new connections if we don't have one.
                if reader.is_none() {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if let Err(e) = stream.set_nonblocking(true) {
                                tracing::warn!(
                                    target: "chronon::control",
                                    error = %e,
                                    "failed to set control socket to non-blocking; dropping connection to avoid blocking the profiling loop"
                                );
                            } else {
                                *reader = Some(BufReader::new(stream));
                            }
                        }
                        Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {}
                        Err(e) => {
                            tracing::debug!(
                                target: "chronon::control",
                                error = %e,
                                "control socket accept failed"
                            );
                        }
                    }
                }

                if let Some(r) = reader {
                    match try_read_line(r, line_buf) {
                        Ok(PollRead::Line(line)) => match line.parse::<ControlCommand>() {
                            Ok(cmd) => Some(cmd),
                            Err(ParseControlCommandError) => {
                                self.response_buf.clear();
                                write_invalid_err_into(line, &mut self.response_buf);
                                if write_response(r.get_mut(), &self.response_buf).is_err() {
                                    *reader = None;
                                }
                                None
                            }
                        },
                        Ok(PollRead::WouldBlock) => None,
                        Ok(PollRead::Eof) | Err(_) => {
                            // Connection closed or errored, so drop it and
                            // accept a new one.
                            *reader = None;
                            None
                        }
                    }
                } else {
                    None
                }
            }
            ControlChannelInner::Fifo { reader, line_buf } => {
                match try_read_line(reader, line_buf) {
                    Ok(PollRead::Line(line)) => match line.parse() {
                        Ok(cmd) => Some(cmd),
                        Err(_) => {
                            tracing::debug!(
                                target: "chronon::control",
                                line = %line,
                                "invalid control command on FIFO; ignoring"
                            );
                            None
                        }
                    },
                    Ok(PollRead::WouldBlock | PollRead::Eof) => None,
                    Err(e) => {
                        tracing::debug!(target: "chronon::control", error = %e, "FIFO read error");
                        None
                    }
                }
            }
        }
    }

    /// Send an `ok` response for the most recently received command (Unix only).
    pub fn respond_ok(&mut self, command: ControlCommand, detail: Option<&str>) {
        self.response_buf.clear();
        format_ok_response_into(command, detail, &mut self.response_buf);
        self.respond_unix();
    }

    /// Send an `err` response for the most recently received command (Unix only).
    pub fn respond_err(&mut self, command: ControlCommand, message: &str) {
        self.response_buf.clear();
        format_err_response_into(command, message, &mut self.response_buf);
        self.respond_unix();
    }

    fn respond_unix(&mut self) {
        if let ControlChannelInner::UnixSocket { reader, .. } = &mut self.inner {
            if let Some(r) = reader {
                if write_response(r.get_mut(), &self.response_buf).is_err() {
                    *reader = None;
                }
            }
        }
    }

    /// Return the path of the control channel endpoint.
    pub fn path(&self) -> &Path {
        &self.cleanup_path
    }
}

impl Drop for ControlChannel {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.cleanup_path);
    }
}

/// Try to read a line from a non-blocking reader.
fn try_read_line<'a, R: Read>(
    reader: &mut BufReader<R>,
    line_buf: &'a mut String,
) -> io::Result<PollRead<'a>> {
    line_buf.clear();
    match reader.read_line(line_buf) {
        Ok(0) => Ok(PollRead::Eof),
        Ok(_) => Ok(PollRead::Line(line_buf.as_str())),
        Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => Ok(PollRead::WouldBlock),
        Err(e) => Err(e),
    }
}

enum PollRead<'a> {
    Line(&'a str),
    WouldBlock,
    Eof,
}

/// Write an error response for an invalid command directly into `out`.
fn write_invalid_err_into(line: &str, out: &mut String) {
    let trimmed = line.trim();
    let command_name = trimmed
        .split_whitespace()
        .next()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "unknown".into());

    out.push_str("err ");
    out.push_str(&command_name);
    out.push(' ');
    if trimmed.is_empty() {
        out.push_str("empty command");
    } else {
        out.push_str("unknown command: ");
        out.push_str(trimmed);
    }
    out.push('\n');
}

#[cfg(test)]
fn format_ok_response(command: ControlCommand, detail: Option<&str>) -> String {
    let mut out = String::with_capacity(RESPONSE_FIXED_OVERHEAD + detail.map_or(0, str::len));
    format_ok_response_into(command, detail, &mut out);
    out
}

#[cfg(test)]
fn format_err_response(command: ControlCommand, message: &str) -> String {
    let mut out = String::with_capacity(RESPONSE_FIXED_OVERHEAD + message.len());
    format_err_response_into(command, message, &mut out);
    out
}

fn format_ok_response_into(command: ControlCommand, detail: Option<&str>, out: &mut String) {
    out.push_str("ok ");
    out.push_str(command.as_str());
    if let Some(extra) = detail.filter(|s| !s.is_empty()) {
        out.push(' ');
        out.push_str(extra);
    }
    out.push('\n');
}

fn format_err_response_into(command: ControlCommand, message: &str, out: &mut String) {
    out.push_str("err ");
    out.push_str(command.as_str());
    out.push(' ');
    let clean_message = if message.is_empty() {
        "command failed"
    } else {
        message
    };
    out.push_str(clean_message);
    out.push('\n');
}

fn write_response(stream: &mut std::os::unix::net::UnixStream, response: &str) -> io::Result<()> {
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

impl ControlCommand {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Enable => "enable",
            Self::Disable => "disable",
            Self::Snapshot => "snapshot",
            Self::Stop => "stop",
        }
    }
}

impl FromStr for ControlCommand {
    type Err = ParseControlCommandError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let token = s.trim();
        if token.eq_ignore_ascii_case("enable") {
            Ok(Self::Enable)
        } else if token.eq_ignore_ascii_case("disable") {
            Ok(Self::Disable)
        } else if token.eq_ignore_ascii_case("snapshot") {
            Ok(Self::Snapshot)
        } else if token.eq_ignore_ascii_case("stop") {
            Ok(Self::Stop)
        } else {
            Err(ParseControlCommandError)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseControlCommandError;

impl fmt::Display for ParseControlCommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid control command")
    }
}

impl std::error::Error for ParseControlCommandError {}

/// Create a FIFO at the given path.
fn create_fifo(path: &Path) -> Result<(), String> {
    // Remove stale FIFO if it exists.
    if path.exists() {
        std::fs::remove_file(path)
            .map_err(|e| format!("Failed to remove stale FIFO {}: {e}", path.display()))?;
    }

    mkfifo(path, Mode::from_bits_truncate(FIFO_MODE_BITS))
        .map_err(|e| format!("Failed to create FIFO {}: {e}", path.display()))
}

/// Open a FIFO for non-blocking reading.
///
/// We open with `O_RDWR | O_NONBLOCK` so that:
/// 1. The open() call itself doesn't block waiting for a writer.
/// 2. Reads return `WouldBlock` instead of EOF when no writer is connected.
///
/// FIFO open semantics are documented in `fifo(7)`:
/// https://man7.org/linux/man-pages/man7/fifo.7.html
fn open_fifo_nonblocking(path: &Path) -> Result<std::fs::File, String> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("Failed to open FIFO {}: {e}", path.display()))
}

pub use chronon_formats::output::snapshot_filename;

/// Per-socket fan-out timeout; a child replies only after its subtree finishes.
const BROADCAST_TIMEOUT: Duration = Duration::from_secs(10);

/// Outcome of broadcasting `snapshot` to a tree of subprocess control sockets.
#[derive(Debug, Default, Clone, Copy)]
pub struct SnapshotBroadcast {
    /// Sockets that acknowledged with `ok`.
    pub acked: usize,
    /// Sockets that were unreachable or replied with `err`.
    pub failed: usize,
}

/// Send `snapshot` to child control sockets, counting stale sockets as failures.
///
/// Requests run concurrently because each child may block on its own subtree.
#[must_use]
pub fn broadcast_snapshot(dir: &Path) -> SnapshotBroadcast {
    let mut summary = SnapshotBroadcast::default();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return summary;
    };
    let pending: Vec<_> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("sock"))
        .map(|path| std::thread::spawn(move || request_command(&path, ControlCommand::Snapshot)))
        .collect();

    for handle in pending {
        match handle.join() {
            Ok(Ok(reply)) if reply.starts_with("ok ") => summary.acked += 1,
            _ => summary.failed += 1,
        }
    }
    summary
}

/// Send one control command and return the one-line Unix reply.
fn request_command(path: &Path, cmd: ControlCommand) -> io::Result<String> {
    let mut stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(BROADCAST_TIMEOUT))?;
    writeln!(stream, "{}", cmd.as_str())?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    Ok(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_command_variants() {
        assert_eq!(
            "enable\n".parse::<ControlCommand>(),
            Ok(ControlCommand::Enable)
        );
        assert_eq!(
            "DISABLE\n".parse::<ControlCommand>(),
            Ok(ControlCommand::Disable)
        );
        assert_eq!(
            "  Snapshot \n".parse::<ControlCommand>(),
            Ok(ControlCommand::Snapshot)
        );
        assert_eq!("stop\n".parse::<ControlCommand>(), Ok(ControlCommand::Stop));
        assert!("unknown\n".parse::<ControlCommand>().is_err());
    }

    #[test]
    fn invalid_command_err_response() {
        let mut buf = String::new();
        write_invalid_err_into("wat\n", &mut buf);
        assert_eq!(buf, "err wat unknown command: wat\n");

        buf.clear();
        write_invalid_err_into("\n", &mut buf);
        assert_eq!(buf, "err unknown empty command\n");
    }

    #[test]
    fn response_formatting() {
        assert_eq!(
            format_ok_response(ControlCommand::Enable, None),
            "ok enable\n"
        );
        assert_eq!(
            format_ok_response(ControlCommand::Snapshot, Some("/tmp/profile.001.svg")),
            "ok snapshot /tmp/profile.001.svg\n"
        );
        assert_eq!(
            format_err_response(ControlCommand::Snapshot, "Failed to write output"),
            "err snapshot Failed to write output\n"
        );
    }
}

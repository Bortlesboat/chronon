//! CLI transport for runtime profiling controls.
//!
//! Inspired by Linux `perf record --control`, this module accepts commands from
//! a Unix socket or named pipe (FIFO).
//!
//! Supported commands:
//! - `enable`   : resume sample collection
//! - `disable`  : pause sample collection (profiling keeps running, samples are discarded)
//! - `snapshot` : write the current collector state and continue collection
//! - `stop`     : stop profiling gracefully (equivalent to Ctrl-C)
//!
//! For `unix:` transport, each command receives a one-line response:
//! - `ok <command> [detail]`
//! - `err <command> <message>`

use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use nix::fcntl::{fcntl, FcntlArg, FdFlag, AT_FDCWD};
use nix::sys::socket::{
    bind, listen, socket, AddressFamily, Backlog, SockFlag, SockType, UnixAddr,
};
use nix::sys::stat::{fchmodat, FchmodatFlags, Mode};
use nix::unistd::mkfifo;

const CONTROL_LINE_BUF_CAPACITY: usize = 64;
const CONTROL_RESPONSE_BUF_CAPACITY: usize = 128;
#[cfg(test)]
const RESPONSE_FIXED_OVERHEAD: usize = 32;
const FIFO_MODE_BITS: libc::mode_t = 0o644;
/// Owner-only FIFO mode used until an explicit control mode is applied.
const FIFO_PRIVATE_MODE_BITS: libc::mode_t = 0o600;

pub(crate) use crate::profiler::run::control::SessionCommand as ControlCommand;

/// Transport type for the control channel.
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
///
/// `mode` sets exact endpoint permissions, overriding umask. It is applied
/// before other users can connect to the socket or open the FIFO. `None`
/// keeps the OS default permissions.
///
/// # Errors
///
/// Returns an I/O error when the endpoint cannot be created or configured.
pub(crate) fn parse_control_spec(spec: &str, mode: Option<u32>) -> io::Result<ControlChannel> {
    let (transport, path) = if let Some(rest) = spec.strip_prefix("unix:") {
        (Transport::UnixSocket(PathBuf::from(rest)), rest)
    } else if let Some(rest) = spec.strip_prefix("fifo:") {
        (Transport::Fifo(PathBuf::from(rest)), rest)
    } else {
        (Transport::Fifo(PathBuf::from(spec)), spec)
    };

    if path.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "control channel path cannot be empty",
        ));
    }

    ControlChannel::new(transport, mode)
}

/// A control channel that receives commands from an external process.
#[must_use]
pub(crate) struct ControlChannel {
    inner: ControlChannelInner,
    /// Path to clean up on drop.
    cleanup_path: PathBuf,
    /// Scratch buffer reused for Unix response lines.
    response_buf: String,
}

/// Reader state specific to each endpoint type.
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
    fn new(transport: Transport, mode: Option<u32>) -> io::Result<Self> {
        match transport {
            Transport::UnixSocket(path) => {
                // Remove stale socket if it exists.
                if path.exists() {
                    std::fs::remove_file(&path).map_err(|error| {
                        contextual_io_error(
                            error,
                            format!("failed to remove stale socket {}", path.display()),
                        )
                    })?;
                }

                let listener = bind_unix_listener(&path, mode)?;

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
                let reader = BufReader::new(create_fifo(&path, mode)?);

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

    /// Try to read a command without blocking.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when accepting or reading from a client fails.
    pub(crate) fn try_recv(&mut self) -> io::Result<Option<ControlCommand>> {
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
                            stream.set_nonblocking(true).map_err(|error| {
                                contextual_io_error(
                                    error,
                                    "failed to set accepted control connection non-blocking",
                                )
                            })?;
                            *reader =
                                Some(BufReader::with_capacity(CONTROL_LINE_BUF_CAPACITY, stream));
                        }
                        Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {}
                        Err(error) => {
                            return Err(contextual_io_error(error, "control socket accept failed"))
                        }
                    }
                }

                if let Some(r) = reader {
                    match try_read_line(r, line_buf) {
                        Ok(PollRead::Line(line)) => match line.parse::<ControlCommand>() {
                            Ok(cmd) => Ok(Some(cmd)),
                            Err(ParseControlCommandError) => {
                                self.response_buf.clear();
                                write_invalid_err_into(line, &mut self.response_buf);
                                if !write_response_best_effort(
                                    r.get_mut(),
                                    &self.response_buf,
                                    "invalid command",
                                ) {
                                    *reader = None;
                                }
                                Ok(None)
                            }
                        },
                        Ok(PollRead::WouldBlock) => Ok(None),
                        Ok(PollRead::Eof) => {
                            *reader = None;
                            Ok(None)
                        }
                        Err(error) => {
                            *reader = None;
                            Err(contextual_io_error(error, "control socket read failed"))
                        }
                    }
                } else {
                    Ok(None)
                }
            }
            ControlChannelInner::Fifo { reader, line_buf } => {
                match try_read_line(reader, line_buf) {
                    Ok(PollRead::Line(line)) => match line.parse() {
                        Ok(cmd) => Ok(Some(cmd)),
                        Err(_) => {
                            tracing::debug!(
                                target: "chronon::control",
                                line = %line,
                                "invalid control command on FIFO; ignoring"
                            );
                            Ok(None)
                        }
                    },
                    Ok(PollRead::WouldBlock | PollRead::Eof) => Ok(None),
                    Err(error) => Err(contextual_io_error(error, "control FIFO read failed")),
                }
            }
        }
    }

    /// Send an `ok` response for the most recently received command (Unix only).
    pub(crate) fn respond_ok(&mut self, command: ControlCommand, detail: Option<&str>) {
        self.response_buf.clear();
        format_ok_response_into(command, detail, &mut self.response_buf);
        self.respond_unix();
    }

    /// Send an `err` response for the most recently received command (Unix only).
    pub(crate) fn respond_err(&mut self, command: ControlCommand, message: impl fmt::Display) {
        self.response_buf.clear();
        format_err_response_into(command, message, &mut self.response_buf);
        self.respond_unix();
    }

    fn respond_unix(&mut self) {
        if let ControlChannelInner::UnixSocket { reader, .. } = &mut self.inner {
            if let Some(r) = reader {
                if !write_response_best_effort(r.get_mut(), &self.response_buf, "command") {
                    *reader = None;
                }
            }
        }
    }

    /// Return the path of the control channel endpoint.
    pub(crate) fn path(&self) -> &Path {
        &self.cleanup_path
    }
}

fn write_response_best_effort(
    stream: &mut UnixStream,
    response: &str,
    response_kind: &'static str,
) -> bool {
    match write_response(stream, response) {
        Ok(()) => true,
        Err(error) => {
            tracing::debug!(
                target: "chronon::control",
                %error,
                response_kind,
                "control client disconnected before response"
            );
            false
        }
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
        .map(str::to_ascii_lowercase)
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

fn format_err_response_into(command: ControlCommand, message: impl fmt::Display, out: &mut String) {
    use std::fmt::Write as _;

    out.push_str("err ");
    out.push_str(command.as_str());
    out.push(' ');
    let message_start = out.len();
    if write!(out, "{message}").is_err() {
        out.truncate(message_start);
    }
    if out.len() == message_start {
        out.push_str("command failed");
    }
    out.push('\n');
}

fn write_response(stream: &mut std::os::unix::net::UnixStream, response: &str) -> io::Result<()> {
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

pub(crate) use crate::profiler::run::control::ParseSessionCommandError as ParseControlCommandError;

fn bind_unix_listener(path: &Path, mode: Option<u32>) -> io::Result<UnixListener> {
    let socket = socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::empty(),
        None,
    )
    .and_then(|socket| fcntl(&socket, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).map(|_| socket))
    .map_err(|error| contextual_io_error(error.into(), "failed to create Unix control socket"))?;
    let address = UnixAddr::new(path).map_err(|error| {
        contextual_io_error(
            error.into(),
            format!("invalid Unix socket path {}", path.display()),
        )
    })?;
    bind(socket.as_raw_fd(), &address).map_err(|error| {
        contextual_io_error(
            error.into(),
            format!("failed to bind Unix socket {}", path.display()),
        )
    })?;

    let finish = || -> io::Result<UnixListener> {
        if let Some(mode) = mode {
            chmod_nofollow(path, Mode::from_bits_truncate(mode as _))?;
        }
        listen(&socket, Backlog::MAXCONN).map_err(|error| {
            contextual_io_error(error.into(), "failed to listen on Unix control socket")
        })?;
        let listener = UnixListener::from(socket);
        listener.set_nonblocking(true).map_err(|error| {
            contextual_io_error(error, "failed to set control socket non-blocking")
        })?;
        Ok(listener)
    };
    finish().inspect_err(|_| {
        let _ = std::fs::remove_file(path);
    })
}

/// Set the mode of `path` without following a symlink planted there.
fn chmod_nofollow(path: &Path, mode: Mode) -> io::Result<()> {
    fchmodat(AT_FDCWD, path, mode, FchmodatFlags::NoFollowSymlink).map_err(|error| {
        contextual_io_error(
            error.into(),
            format!(
                "failed to set permissions of {} to {:04o}",
                path.display(),
                mode.bits()
            ),
        )
    })
}

/// Create and open a FIFO, removing it if initialization fails.
fn create_fifo(path: &Path, mode: Option<u32>) -> io::Result<std::fs::File> {
    // Remove stale FIFO if it exists.
    if path.exists() {
        std::fs::remove_file(path).map_err(|error| {
            contextual_io_error(
                error,
                format!("failed to remove stale FIFO {}", path.display()),
            )
        })?;
    }

    // Keep the FIFO owner-only until the explicit mode is applied.
    let mode_bits = mode.map_or(FIFO_MODE_BITS, |_| FIFO_PRIVATE_MODE_BITS);
    mkfifo(path, Mode::from_bits_truncate(mode_bits)).map_err(|error| {
        contextual_io_error(
            io::Error::from_raw_os_error(error as i32),
            format!("failed to create FIFO {}", path.display()),
        )
    })?;

    let finish = || -> io::Result<std::fs::File> {
        if mode.is_some() {
            // mkfifo applies umask, which can remove owner access too. Restore
            // it before open; the final mode may deliberately deny owner access.
            chmod_nofollow(path, Mode::from_bits_truncate(FIFO_PRIVATE_MODE_BITS))?;
        }
        let file = open_fifo_nonblocking(path)?;
        if let Some(mode) = mode {
            file.set_permissions(std::fs::Permissions::from_mode(mode))
                .map_err(|error| {
                    contextual_io_error(
                        error,
                        format!(
                            "failed to set control FIFO permissions to {mode:04o} for {}",
                            path.display()
                        ),
                    )
                })?;
        }
        Ok(file)
    };
    finish().inspect_err(|_| {
        let _ = std::fs::remove_file(path);
    })
}

/// Open a FIFO for non-blocking reading.
///
/// We open with `O_RDWR | O_NONBLOCK` so that:
/// 1. The open() call itself doesn't block waiting for a writer.
/// 2. Reads return `WouldBlock` instead of EOF when no writer is connected.
///
/// `O_NOFOLLOW` and the FIFO check refuse anything swapped in for the FIFO
/// after `mkfifo`, so a later `fchmod` cannot change another file.
///
/// FIFO open semantics are documented in `fifo(7)`:
/// <https://man7.org/linux/man-pages/man7/fifo.7.html>
fn open_fifo_nonblocking(path: &Path) -> io::Result<std::fs::File> {
    let context = || format!("failed to open FIFO {}", path.display());
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|error| contextual_io_error(error, context()))?;
    let is_fifo = file
        .metadata()
        .map_err(|error| contextual_io_error(error, context()))?
        .file_type()
        .is_fifo();
    if !is_fifo {
        return Err(contextual_io_error(
            io::Error::new(io::ErrorKind::InvalidInput, "not a FIFO"),
            context(),
        ));
    }
    Ok(file)
}

fn contextual_io_error(error: io::Error, context: impl fmt::Display) -> io::Error {
    let kind = error.kind();
    io::Error::new(
        kind,
        ContextualIoError {
            context: context.to_string(),
            source: error,
        },
    )
}

#[derive(Debug, thiserror::Error)]
#[error("{context}: {source}")]
/// I/O source retained with the control operation that failed.
struct ContextualIoError {
    context: String,
    #[source]
    source: io::Error,
}

pub(crate) use chronon_formats::output::snapshot_filename;

/// Maximum time to wait for one worker's reply after connecting.
const BROADCAST_TIMEOUT: Duration = Duration::from_secs(10);

/// Outcome of contacting the worker control sockets.
#[derive(Default)]
pub(crate) struct CommandBroadcast {
    /// Sockets that acknowledged with `ok`.
    pub(crate) acked: usize,
    /// Sockets that were unreachable or replied with `err`.
    pub(crate) failed: usize,
}

/// Contact workers concurrently so one slow worker does not delay the others.
pub(crate) fn broadcast_command(
    dir: &Path,
    command: ControlCommand,
) -> io::Result<CommandBroadcast> {
    let mut summary = CommandBroadcast::default();
    let paths = std::fs::read_dir(dir)
        .and_then(|entries| {
            entries
                .map(|entry| entry.map(|entry| entry.path()))
                .collect::<io::Result<Vec<_>>>()
        })
        .map_err(|error| {
            contextual_io_error(
                error,
                format!(
                    "failed to enumerate worker control sockets in {}",
                    dir.display()
                ),
            )
        })?;
    let pending: Vec<_> = paths
        .into_iter()
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("sock"))
        .map(|path| std::thread::spawn(move || request_command(&path, command)))
        .collect();

    for handle in pending {
        match handle.join() {
            Ok(Ok(reply)) if reply.starts_with("ok ") => summary.acked += 1,
            _ => summary.failed += 1,
        }
    }
    Ok(summary)
}

/// Persist collection state before broadcasting, including for workers whose
/// sockets are not ready yet. Rename prevents readers observing a partial write.
pub(crate) fn write_collection_state(dir: &Path, command: ControlCommand) -> io::Result<()> {
    if !matches!(command, ControlCommand::Pause | ControlCommand::Resume) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid collection state",
        ));
    }
    let path = dir.join("collection");
    let temporary = path.with_extension("part");
    std::fs::write(&temporary, command.as_str())?;
    std::fs::rename(temporary, path)
}

/// Read after binding the worker socket. The root persists state before
/// enumerating sockets, so a worker missed by a broadcast reads its new state.
pub(crate) fn read_collection_state(dir: &Path) -> io::Result<ControlCommand> {
    let command = std::fs::read_to_string(dir.join("collection"))?
        .parse::<ControlCommand>()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if !matches!(command, ControlCommand::Pause | ControlCommand::Resume) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid collection state",
        ));
    }
    Ok(command)
}

/// Send one control command and return the one-line Unix reply.
fn request_command(path: &Path, cmd: ControlCommand) -> io::Result<String> {
    let mut stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(BROADCAST_TIMEOUT))?;
    writeln!(stream, "{}", cmd.as_str())?;
    stream.flush()?;
    let mut reader = BufReader::with_capacity(CONTROL_RESPONSE_BUF_CAPACITY, stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    Ok(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_mode_sets_exact_permissions() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("control");
        for (prefix, mode) in [("unix:", 0), ("fifo:", 0), ("", 0o777)] {
            let spec = format!("{prefix}{}", path.display());
            let channel = parse_control_spec(&spec, Some(mode)).unwrap();
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                mode,
                "{spec} {mode:04o}"
            );
            drop(channel);
            assert!(!path.exists());
        }
    }

    #[test]
    fn unix_control_reads_long_and_queued_commands() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("control.sock");
        let mut channel = parse_control_spec(&format!("unix:{}", path.display()), None).unwrap();
        let mut stream = UnixStream::connect(path).unwrap();
        writeln!(stream, "{}disable\nsnapshot", " ".repeat(1024)).unwrap();

        assert_eq!(channel.try_recv().unwrap(), Some(ControlCommand::Pause));
        assert_eq!(channel.try_recv().unwrap(), Some(ControlCommand::Snapshot));
    }

    #[test]
    fn worker_reply_can_exceed_response_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let expected = format!("ok snapshot {}\n", "x".repeat(1024));
        let reply = expected.clone();
        let worker = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut command = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut command)
                .unwrap();
            assert_eq!(command, "snapshot\n");
            stream.write_all(reply.as_bytes()).unwrap();
        });

        assert_eq!(
            request_command(&path, ControlCommand::Snapshot).unwrap(),
            expected
        );
        worker.join().unwrap();
    }

    #[test]
    fn broadcast_contacts_all_workers_and_reports_failures() {
        let dir = tempfile::tempdir().unwrap();
        let workers: Vec<_> = ["one.sock", "two.sock"]
            .into_iter()
            .map(|name| {
                let listener = UnixListener::bind(dir.path().join(name)).unwrap();
                std::thread::spawn(move || {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut command = String::new();
                    BufReader::new(stream.try_clone().unwrap())
                        .read_line(&mut command)
                        .unwrap();
                    assert_eq!(command, "disable\n");
                    stream.write_all(b"ok disable\n").unwrap();
                })
            })
            .collect();
        let stale = UnixListener::bind(dir.path().join("stale.sock")).unwrap();
        drop(stale);
        write_collection_state(dir.path(), ControlCommand::Pause).unwrap();

        let result = broadcast_command(dir.path(), ControlCommand::Pause).unwrap();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(result.acked, 2);
        assert_eq!(result.failed, 1);
    }

    #[test]
    fn broadcast_reports_directory_enumeration_errors() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let not_directory = dir.path().join("file");
        std::fs::write(&not_directory, "").unwrap();

        for path in [&missing, &not_directory] {
            let expected = std::fs::read_dir(path).unwrap_err().kind();
            let error = match broadcast_command(path, ControlCommand::Pause) {
                Err(error) => error,
                Ok(_) => panic!("enumeration failure was reported as success"),
            };
            assert_eq!(error.kind(), expected);
            assert!(error
                .to_string()
                .contains("failed to enumerate worker control sockets"));
        }
    }

    #[test]
    fn late_worker_inherits_pause_and_follows_resume() {
        let dir = tempfile::tempdir().unwrap();
        write_collection_state(dir.path(), ControlCommand::Pause).unwrap();
        assert_eq!(
            read_collection_state(dir.path()).unwrap(),
            ControlCommand::Pause
        );

        write_collection_state(dir.path(), ControlCommand::Resume).unwrap();
        assert_eq!(
            read_collection_state(dir.path()).unwrap(),
            ControlCommand::Resume
        );
        assert!(write_collection_state(dir.path(), ControlCommand::Stop).is_err());
        assert_eq!(
            read_collection_state(dir.path()).unwrap(),
            ControlCommand::Resume
        );
    }

    #[test]
    fn failed_error_formatting_discards_partial_message() {
        struct BrokenMessage;
        impl fmt::Display for BrokenMessage {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("partial")?;
                Err(fmt::Error)
            }
        }
        let mut output = String::new();
        format_err_response_into(ControlCommand::Snapshot, BrokenMessage, &mut output);
        assert_eq!(output, "err snapshot command failed\n");
    }

    #[test]
    fn parse_command_variants() {
        assert_eq!(
            "enable\n".parse::<ControlCommand>(),
            Ok(ControlCommand::Resume)
        );
        assert_eq!(
            "DISABLE\n".parse::<ControlCommand>(),
            Ok(ControlCommand::Pause)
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
            format_ok_response(ControlCommand::Resume, None),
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
        assert_eq!(
            format_err_response(ControlCommand::Snapshot, ""),
            "err snapshot command failed\n"
        );
    }
}

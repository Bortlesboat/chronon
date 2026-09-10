use std::cell::RefCell;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::time::{Duration, Instant};

use procfs::ProcError;

use super::arguments::ArgumentResolver;
use super::Inspector;

const MAX_PATH_BYTES: usize = nix::libc::PATH_MAX as usize;
const PATH_READ_CHUNK: usize = 256;
const MEMORY_OPEN_RETRY: Duration = Duration::from_secs(1);

#[derive(Default)]
/// Cached `/proc/PID/mem` state, including retry and permanent-failure states.
pub(super) enum MemoryReader {
    /// No procfs descriptor has been opened yet.
    #[default]
    Unopened,
    /// The cached procfs descriptor is ready for reads.
    Open(File),
    /// Do not retry an open or read before this time.
    RetryAt(Instant),
    /// A permission failure disabled target-memory reads for this inspector.
    Unavailable,
}

/// Failure to read syscall arguments from the target address space.
///
/// Formatting can still return a partial description with this error.
#[derive(Debug, thiserror::Error)]
pub enum ArgumentResolutionError {
    /// `/proc/PID/mem` could not be opened.
    #[error("could not open `/proc/{pid}/mem`: {source}")]
    Open {
        /// Target process ID.
        pid: i32,
        #[source]
        /// Procfs open failure.
        source: ProcError,
    },
    /// A target-memory read failed after the descriptor was opened.
    #[error(
        "could not read {length} bytes at address {address:#x} from `/proc/{pid}/mem`: {source}"
    )]
    Read {
        /// Target process ID.
        pid: i32,
        /// Target virtual address of the failed read.
        address: u64,
        /// Requested byte count.
        length: usize,
        #[source]
        /// Positional read failure.
        source: std::io::Error,
    },
}

impl ArgumentResolutionError {
    pub fn pid(&self) -> i32 {
        match self {
            Self::Open { pid, .. } | Self::Read { pid, .. } => *pid,
        }
    }
}

impl Inspector {
    /// Read through a cached procfs descriptor, reopening it once after failure.
    fn read_memory_at(
        &self,
        buffer: &mut [u8],
        offset: u64,
        argument_error: &RefCell<Option<ArgumentResolutionError>>,
    ) -> Option<usize> {
        // A /proc/PID/mem descriptor refers to the old address space after exec.
        // Drop it on a failed/empty read and reopen once before giving up.
        // Later transient failures wait until the retry delay expires.
        let mut reopened = false;
        let mut interrupted = false;
        loop {
            let mut memory = self.memory.borrow_mut();
            match &mut *memory {
                MemoryReader::Open(file) => match file.read_at(buffer, offset) {
                    Ok(read) if read > 0 => return Some(read),
                    Err(error)
                        if error.kind() == std::io::ErrorKind::Interrupted && !interrupted =>
                    {
                        interrupted = true;
                    }
                    Err(source) if source.kind() == std::io::ErrorKind::PermissionDenied => {
                        let error = ArgumentResolutionError::Read {
                            pid: self.process.pid(),
                            address: offset,
                            length: buffer.len(),
                            source,
                        };
                        *memory = MemoryReader::Unavailable;
                        *argument_error.borrow_mut() = Some(error);
                        return None;
                    }
                    Ok(_) | Err(_) if !reopened => {
                        *memory = MemoryReader::Unopened;
                        reopened = true;
                    }
                    Ok(_) | Err(_) => {
                        *memory = MemoryReader::RetryAt(Instant::now() + MEMORY_OPEN_RETRY);
                        return None;
                    }
                },
                MemoryReader::Unopened => match self.process.mem() {
                    Ok(file) => *memory = MemoryReader::Open(file),
                    Err(source @ ProcError::PermissionDenied(_)) => {
                        let error = ArgumentResolutionError::Open {
                            pid: self.process.pid(),
                            source,
                        };
                        *memory = MemoryReader::Unavailable;
                        *argument_error.borrow_mut() = Some(error);
                        return None;
                    }
                    Err(_) => {
                        *memory = MemoryReader::RetryAt(Instant::now() + MEMORY_OPEN_RETRY);
                        return None;
                    }
                },
                MemoryReader::RetryAt(retry_at) if Instant::now() < *retry_at => return None,
                MemoryReader::RetryAt(_) => *memory = MemoryReader::Unopened,
                MemoryReader::Unavailable => return None,
            }
        }
    }
}

pub(super) struct ThreadResolver<'a> {
    inspector: &'a Inspector,
    task: &'a File,
    argument_error: &'a RefCell<Option<ArgumentResolutionError>>,
}

impl<'a> ThreadResolver<'a> {
    pub(super) fn new(
        inspector: &'a Inspector,
        task: &'a File,
        argument_error: &'a RefCell<Option<ArgumentResolutionError>>,
    ) -> Self {
        Self {
            inspector,
            task,
            argument_error,
        }
    }
}

impl ArgumentResolver for ThreadResolver<'_> {
    fn fd_target(&self, fd: i32) -> Option<String> {
        let path = format!("fd/{fd}");
        let target = rustix::fs::readlinkat(self.task, path, Vec::new()).ok()?;
        Some(escape_bytes(target.as_bytes(), false))
    }

    fn current_directory(&self) -> Option<String> {
        let target = rustix::fs::readlinkat(self.task, "cwd", Vec::new()).ok()?;
        Some(escape_bytes(target.as_bytes(), false))
    }

    fn path_at(&self, address: u64) -> Option<String> {
        if address == 0 {
            return None;
        }

        // Stop at PATH_MAX so a missing NUL cannot cause an unbounded read.
        let mut bytes = Vec::with_capacity(PATH_READ_CHUNK);
        while bytes.len() < MAX_PATH_BYTES {
            let mut chunk = [0u8; PATH_READ_CHUNK];
            let offset = address.checked_add(bytes.len() as u64)?;
            let read = self
                .inspector
                .read_memory_at(&mut chunk, offset, self.argument_error)?;
            if let Some(nul) = chunk[..read].iter().position(|byte| *byte == 0) {
                bytes.extend_from_slice(&chunk[..nul]);
                return Some(quote_bytes(&bytes));
            }
            bytes.extend_from_slice(&chunk[..read]);
        }
        None
    }
}

fn quote_bytes(bytes: &[u8]) -> String {
    format!("\"{}\"", escape_bytes(bytes, true))
}

fn escape_bytes(bytes: &[u8], quoted: bool) -> String {
    let mut escaped = String::with_capacity(bytes.len());
    let mut remaining = bytes;
    while !remaining.is_empty() {
        match std::str::from_utf8(remaining) {
            Ok(value) => {
                escape_text(&mut escaped, value, quoted);
                break;
            }
            Err(error) => {
                let valid = error.valid_up_to();
                if valid > 0 {
                    if let Ok(prefix) = std::str::from_utf8(&remaining[..valid]) {
                        escape_text(&mut escaped, prefix, quoted);
                    }
                }
                let invalid = error.error_len().unwrap_or(remaining.len() - valid);
                for byte in &remaining[valid..valid + invalid] {
                    for character in std::ascii::escape_default(*byte) {
                        escaped.push(char::from(character));
                    }
                }
                remaining = &remaining[valid + invalid..];
            }
        }
    }
    escaped
}

fn escape_text(output: &mut String, value: &str, quoted: bool) {
    for character in value.chars() {
        if character == '\\' || (quoted && character == '"') {
            output.push('\\');
            output.push(character);
        } else if needs_escape(character) {
            output.extend(character.escape_default());
        } else {
            output.push(character);
        }
    }
}

fn needs_escape(character: char) -> bool {
    let mut escaped = character.escape_debug();
    escaped.next();
    escaped.next().is_some()
}

#[cfg(test)]
mod tests {
    use super::{escape_bytes, quote_bytes, ArgumentResolutionError};
    use std::error::Error;

    #[test]
    fn process_memory_errors_preserve_address_and_source() {
        // GIVEN
        let error = ArgumentResolutionError::Read {
            pid: 42,
            address: 0x1234,
            length: 256,
            source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"),
        };

        // WHEN
        let message = error.to_string();
        let source = error.source().unwrap().to_string();

        // THEN
        assert_eq!(
            message,
            "could not read 256 bytes at address 0x1234 from `/proc/42/mem`: denied"
        );
        assert_eq!(source, "denied");
    }

    #[test]
    fn quoted_paths_preserve_unicode_and_escape_terminal_controls() {
        // GIVEN
        let control_text = "café\n\x1b[31m";
        let bidi_text = "a\u{202e}b";

        // WHEN
        let control = quote_bytes(control_text.as_bytes());
        let bidi = quote_bytes(bidi_text.as_bytes());

        // THEN
        assert_eq!(control, "\"café\\n\\u{1b}[31m\"");
        assert_eq!(bidi, "\"a\\u{202e}b\"");
    }

    #[test]
    fn path_escaping_preserves_invalid_utf8_as_bytes() {
        // GIVEN
        let cases: &[(&[u8], &str)] = &[
            (b"bad-\xff-name", "bad-\\xff-name"),
            (b"caf\xc3\xa9-\xff-name", "café-\\xff-name"),
            (b"/tmp/bad-\xff\n-name", "/tmp/bad-\\xff\\n-name"),
            (br"/tmp/literal\n", r"/tmp/literal\\n"),
        ];

        // WHEN
        let escaped = cases
            .iter()
            .map(|(input, expected)| (escape_bytes(input, false), *expected))
            .collect::<Vec<_>>();

        // THEN
        assert!(escaped
            .iter()
            .all(|(actual, expected)| actual.as_str() == *expected));
    }
}

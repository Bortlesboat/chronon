//! Error types for native engine internals.

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    RuntimeError(String),
    InvalidData(String),
    MemoryRead {
        address: usize,
        size: usize,
        source: std::io::Error,
    },
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::RuntimeError(s) | Error::InvalidData(s) => write!(f, "{s}"),
            Error::MemoryRead {
                address,
                size,
                source,
            } => write!(
                f,
                "failed to read memory at 0x{address:x} (size {size}): {source}"
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) | Error::MemoryRead { source: e, .. } => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        Error::Io(err)
    }
}

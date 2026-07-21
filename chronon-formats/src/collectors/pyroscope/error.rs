use std::fmt;
use std::io;

#[derive(Debug)]
#[non_exhaustive]
pub enum PyroscopeError {
    InvalidConfiguration(String),
    HttpClient(reqwest::Error),
    Preflight(String),
    UploaderThread(io::Error),
    Encode(prost::EncodeError),
    Compress(io::Error),
}

impl fmt::Display for PyroscopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfiguration(message) => f.write_str(message),
            Self::HttpClient(error) => write!(f, "failed to create Pyroscope HTTP client: {error}"),
            Self::Preflight(message) => write!(f, "Pyroscope pre-flight check failed: {message}"),
            Self::UploaderThread(error) => write!(f, "failed to start Pyroscope uploader: {error}"),
            Self::Encode(error) => write!(f, "failed to encode pprof profile: {error}"),
            Self::Compress(error) => write!(f, "failed to gzip Pyroscope push request: {error}"),
        }
    }
}

impl std::error::Error for PyroscopeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidConfiguration(_) | Self::Preflight(_) => None,
            Self::HttpClient(error) => Some(error),
            Self::UploaderThread(error) | Self::Compress(error) => Some(error),
            Self::Encode(error) => Some(error),
        }
    }
}

pub type Result<T> = std::result::Result<T, PyroscopeError>;

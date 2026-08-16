use std::fmt;

use chronon_process::NativeThreadId;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Process(#[from] chronon_process::Error),

    #[error("stop token for thread {tid} is stale")]
    StaleThreadStopToken { tid: u64 },

    #[error("{operation} timed out for {target}")]
    OperationTimedOut {
        operation: &'static str,
        target: String,
    },

    #[error("thread {tid} not found")]
    ThreadNotFound { tid: NativeThreadId },

    #[error("native thread id {tid} is invalid on this platform")]
    InvalidNativeThreadId { tid: i128 },

    #[error(fmt = fmt_native_operation_failed)]
    NativeOperationFailed {
        operation: &'static str,
        target: Option<u64>,
        code: i32,
    },

    #[error("integer overflow in {0}")]
    IntegerOverflow(&'static str),

    #[error("Invalid data: {0}")]
    InvalidData(String),
}

fn fmt_native_operation_failed(
    operation: &&'static str,
    target: &Option<u64>,
    code: &i32,
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    write!(f, "native operation {operation} failed")?;
    if let Some(target) = target {
        write!(f, " for target {target}")?;
    }
    // A zero code means the call reported failure without leaving one behind.
    // Printing it would read as KERN_SUCCESS, which is what the other producers
    // here pass on success. Every one of those guards against zero first.
    if *code != 0 {
        write!(f, " with status {code}")?;
    }
    Ok(())
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    #[must_use]
    pub fn os_error_code(&self) -> Option<i32> {
        match self {
            Self::Process(error) => error.os_error_code(),
            _ => None,
        }
    }
}

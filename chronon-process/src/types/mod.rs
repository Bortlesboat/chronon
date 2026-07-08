//! Shared address, register, and error types used by process-access APIs.

pub mod address;
pub mod error;
pub mod registers;

#[cfg(target_os = "macos")]
pub use address::LibprocThreadHandle;
pub use address::{AddressDiff, NativeThreadId, RemoteAddress, StructOffset};
pub use error::*;
pub use registers::*;

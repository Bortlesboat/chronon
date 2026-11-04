//! Local pprof collection and encoding shared with Pyroscope.

mod collector;
pub(crate) mod encode;
pub(crate) mod frames;
pub(crate) mod proto;
mod stacks;
pub(crate) mod units;
#[cfg(any(feature = "pyroscope", test))]
pub(crate) mod weighted;

pub use collector::PprofCollector;

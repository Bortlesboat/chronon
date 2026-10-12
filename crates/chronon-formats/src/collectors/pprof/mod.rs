//! Local pprof collection and encoding shared with Pyroscope.

mod collector;
pub(crate) mod encode;
pub(crate) mod frames;
pub(crate) mod proto;
mod stacks;
pub(crate) mod units;

pub use collector::PprofCollector;

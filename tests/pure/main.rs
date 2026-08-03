//! Pure integration tests that require no spawned or attached processes.

mod chrometrace_trace;
#[path = "../collector_common/mod.rs"]
mod collector_common;
#[path = "../fixtures/mod.rs"]
mod fixtures;

mod binary_format;
mod collector_binary;
mod collector_chrometrace;
mod collector_flamegraph;
mod collector_gecko;
mod collector_speedscope;
mod collector_stackcollapse;
#[path = "../common/mod.rs"]
mod common;
mod parse_linetable;

//! Integration tests for chronon.
//!
//! These tests are ported from `CPython`'s `Lib/test/test_external_inspection.py`
//! and use socket-based synchronization for deterministic sampling.
//!
//! Run with:
//!   `CHRONON_TEST_PYTHON=/path/to/python3.15` cargo test --test integration
//!
//! The `CHRONON_TEST_PYTHON` environment variable is required and must point
//! to a Python 3.15 interpreter with remote debugging support.

/// Assert that a list of function names contains all expected functions
macro_rules! assert_has_funcs {
    ($funcs:expr, $($expected:expr),+ $(,)?) => {
        $(
            assert!(
                $funcs.contains(&$expected),
                "Expected function '{}' not found. Available: {:?}",
                $expected, $funcs
            );
        )+
    };
}

/// Assert that a list of function names does NOT contain any of the given functions
macro_rules! assert_no_funcs {
    ($funcs:expr, $($unexpected:expr),+ $(,)?) => {
        $(
            assert!(
                !$funcs.contains(&$unexpected),
                "Unexpected function '{}' found in {:?}",
                $unexpected, $funcs
            );
        )+
    };
}

#[path = "../common/mod.rs"]
mod common;
mod support;
#[path = "../../src/cli/value_render/mod.rs"]
#[allow(dead_code, unused_imports)]
mod value_render;

mod api;
mod caching;
mod children;
mod exception;
mod frame_info;
mod locals;
mod sampling;
mod stack_unwinding;
mod thread_status;

#[cfg(target_os = "linux")]
mod thread_events;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod native;

mod subinterpreters;

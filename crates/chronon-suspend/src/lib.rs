#![cfg(any(target_os = "linux", target_os = "macos"))]

//! Thread suspension for safe register and stack capture.
//!
//! You need this crate when you want to stop threads in another process so
//! you can read their CPU registers and stack memory without the thread
//! moving underneath you. You can use this crate directly when you need fine-grained
//! control: for example, holding threads stopped across multiple capture
//! operations, building a custom sampling loop, or combining suspension
//! with your own capture backend.
//!
//! # How do I stop threads and capture their state?
//!
//! Create a [`ProcessController`], seize all threads, then iterate them
//! and feed each one to a capture backend from `chronon-native-engine`:
//!
//! ```rust,ignore
//! use chronon_suspend::ProcessController;
//! use chronon_native_engine::{
//!     LinuxLiveCapture, NativeConfig, NativeStackSymbolizer, NativeUnwinderCore,
//! };
//! use chronon_process::{capture::CapturedThreadIdentity, ThreadCapture};
//! use std::num::NonZeroUsize;
//!
//! let pid = 12345;
//! let mut ctl = ProcessController::new(pid);
//!
//! // 1. Seize all threads.
//! //    Linux: ptrace-attaches to each thread in /proc/<pid>/task/.
//! //    macOS: enumerates Mach thread ports (constructor needs a task port).
//! ctl.seize_all_threads()?;
//!
//! // 2. Get the list of thread IDs.
//! let tids = ctl.enumerate_threads()?;
//! println!("{} threads seized", tids.len());
//!
//! // 3. Stop each thread individually before capturing.
//! let capture = LinuxLiveCapture::new(
//!     pid,
//!     NonZeroUsize::new(32 * 1024).unwrap_or(NonZeroUsize::MIN),
//! );
//! let config = NativeConfig::default();
//! let mut unwinder = NativeUnwinderCore::new(config);
//! let mut symbolizer = NativeStackSymbolizer::new(pid, config)?;
//!
//! for &tid_raw in &tids {
//!     let stopped = ctl.stop_thread_scoped(tid_raw)?;
//!     println!("thread {} stopped", tid_raw);
//!
//!     // 4. Capture registers + stack while stopped.
//!     if let Ok(mut captured) =
//!         capture.capture_inner(CapturedThreadIdentity::Native(tid_raw))
//!     {
//!         // 5. Resume before any native unwind or symbolization.
//!         stopped.resume(None)?;
//!         let raw = unwinder.unwind_captured_raw(&mut captured, |_| false)?;
//!         let stack = unwinder.process_stack(&mut symbolizer, raw);
//!         println!("  {} frames", stack.frames.len());
//!     }
//! }
//!
//! // 6. Dropping the controller detaches from all threads.
//! drop(ctl);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # How do I handle new threads in a sampling loop?
//!
//! Threads can be created or destroyed between samples. Call `drain_events()`
//! at the top of each sampling iteration. Linux rate-limits task-directory
//! scans automatically:
//!
//! ```rust,ignore
//! use chronon_suspend::ProcessController;
//!
//! let mut ctl = ProcessController::new(12345);
//! ctl.seize_all_threads()?;
//!
//! loop {
//!     ctl.drain_events()?;
//!
//!     for &tid in &ctl.enumerate_threads()? {
//!         let stopped = ctl.stop_thread_scoped(tid)?;
//!         // ... capture and unwind ...
//!         stopped.resume(None)?;
//!     }
//!
//!     std::thread::sleep(std::time::Duration::from_millis(10));
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Platform differences
//!
//! Both platforms export [`ProcessController`] with similar APIs. On Linux
//! the constructor takes just a PID (`ProcessController::new(pid)`); on
//! macOS it also needs a Mach task port
//! (`ProcessController::new(pid, task)`). Linux uses `NativeThreadId`,
//! while macOS uses a `u32` Mach thread port name. On Linux, ptrace
//! `SEIZE` + `INTERRUPT` keeps threads seized across samples. On macOS, `thread_suspend` +
//! `thread_resume` pauses individual Mach threads (requires the
//! `task-for-pid` entitlement).
//!
//! On Linux, `continue_thread(stopped, None)` transparently re-delivers a
//! pending signal that caused the stop; pass `Some(other_sig)` to override it.
//! Signal suppression is not currently supported by this API.
mod error;
mod process_exit;
mod suspension;

pub use error::{Error, Result};
pub use process_exit::ProcessExit;
pub use suspension::drain_and_confirm_exit;
pub use suspension::{ProcessController, StoppedThread, ThreadId, ThreadStopped};

#[cfg(target_os = "linux")]
pub use suspension::{reap_process, DeferredThreadStop, ReapProcessOutcome};

#[cfg(all(target_os = "linux", feature = "experimental-event-wait"))]
mod experimental_event_wait;
#[cfg(all(target_os = "linux", feature = "experimental-event-wait"))]
pub use experimental_event_wait::{
    configure_experimental_event_wait_child, enable_experimental_event_wait,
    experimental_event_wait_stats, restore_experimental_event_wait_mask_in_child,
    ExperimentalEventWaitStats,
};

#[cfg(all(target_os = "linux", feature = "bench-stop-wait"))]
pub use experimental_event_wait::{
    benchmark_drain_notification, benchmark_notification_wait, benchmark_with_notification_lease,
};

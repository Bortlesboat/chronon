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
//!     LinuxLiveCapture, LiveNativeCapture, NativeConfig, NativeUnwinderCore,
//! };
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
//! let mut unwinder = NativeUnwinderCore::new(pid, NativeConfig::default())?;
//!
//! for &tid_raw in &tids {
//!     let stopped = ctl.stop_thread_scoped(tid_raw)?;
//!     println!("thread {} stopped: {:?}", tid_raw, stopped.token()?.reason());
//!
//!     // 4. Capture registers + stack while stopped.
//!     if let Ok(captured) = LiveNativeCapture::capture(&capture, stopped.token()?) {
//!         // 5. Resume before any native unwind or symbolization.
//!         let resumed = stopped.resume(None)?;
//!         let mut captured = captured.after_resume(resumed)?;
//!         let raw = unwinder.unwind_live_raw(&mut captured, |_| false)?;
//!         let stack = unwinder.symbolize_stack(raw);
//!         println!("  {} frames", stack.len());
//!     }
//! }
//!
//! // 6. Detach from all threads. Also runs automatically on Drop.
//! ctl.detach_all()?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # How do I handle new threads in a sampling loop?
//!
//! Threads can be created or destroyed between samples. Call `drain_events()`
//! at the top of each sampling iteration. Linux rate-limits task-directory
//! scans; call `refresh_threads()` only when discovery must happen immediately:
//!
//! ```rust,ignore
//! use chronon_suspend::ProcessController;
//!
//! let mut ctl = ProcessController::new(12345);
//! ctl.seize_all_threads()?;
//!
//! loop {
//!     let poll = ctl.drain_events()?;
//!     if poll.new_threads > 0 {
//!         println!("{} new threads since last sample", poll.new_threads);
//!     }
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
//! (`ProcessController::new(pid, task)`). Linux uses [`NativeThreadId`],
//! while macOS uses a `u32` Mach thread port name. On Linux, ptrace
//! `SEIZE` + `INTERRUPT` keeps threads seized across samples. On macOS, `thread_suspend` +
//! `thread_resume` pauses individual Mach threads (requires the
//! `task-for-pid` entitlement).
//!
//! # Debugging suspension issues
//!
//! [`EventQueue`] records seize/stop/resume/detach events, useful for
//! debugging missed captures or unexpected hangs:
//!
//! ```rust
//! use chronon_suspend::{EventKind, EventQueue, ThreadId};
//!
//! #[cfg(target_os = "linux")]
//! let tid = ThreadId::try_from(42_u64)?;
//! #[cfg(target_os = "macos")]
//! let tid: ThreadId = 42;
//!
//! let events = EventQueue::new();
//! events.record(Some(tid), EventKind::ThreadSeized);
//! events.record(Some(tid), EventKind::ThreadStopped {
//!     reason: chronon_suspend::StopReason::Interrupted,
//! });
//! events.record(Some(tid), EventKind::ThreadResumed);
//!
//! let events = events.events();
//! assert_eq!(events.len(), 3);
//! assert_eq!(events.iter().filter(|event| event.thread_id == Some(tid)).count(), 3);
//! # Ok::<(), chronon_suspend::Error>(())
//! ```
//!
//! When a thread is stopped, the controller reports why via [`StopReason`]:
//! `Interrupted` (profiler stopped it), `Trap` (breakpoint), `GroupStop`
//! (Linux ptrace group-stop), `MachException` (macOS), or `Signal(sig)`
//! (received an OS signal). On Linux, calling `continue_thread(stopped, None)`
//! after `StopReason::Signal(sig)` re-delivers that pending signal; pass
//! `Some(other_sig)` to override it. Signal suppression is not currently
//! supported by this API.
mod process_exit;
pub mod spawn_tracing;
pub mod suspension;

pub use process_exit::ProcessExit;
pub use suspension::drain_and_confirm_exit;
pub use suspension::{
    ControllerEvent, ControllerLivenessHint, DetachReport, EventKind, EventQueue,
};
pub use suspension::{
    PollResult, StopReason, StoppedThread, ThreadId, ThreadResumed, ThreadStopped,
};

#[cfg(target_os = "linux")]
pub use suspension::linux::ProcessController;

#[cfg(target_os = "linux")]
pub use suspension::linux::{reap_process, ReapProcessOutcome};

#[cfg(target_os = "macos")]
pub use suspension::macos::ProcessController;

pub use chronon_process::{Error, NativeThreadId, Result};

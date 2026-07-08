//! macOS thread suspension and process control using Mach APIs.
//!
//! `ProcessController` mirrors the Linux interface, providing thread enumeration
//! via Mach task APIs and thread suspension via `thread_suspend`/`thread_resume`.
//!
//! All these APIs are an abomination and ridiculously undocumented but here we are :)

use chronon_process::{Error, NativeThreadId, Result};
use mach2::kern_return::KERN_SUCCESS;
use mach2::mach_types::thread_act_t;
use mach2::port::mach_port_t;
use mach2::task::task_threads;
use mach2::thread_act::{thread_resume, thread_suspend};
use mach2::traps::mach_task_self;
use mach2::vm::mach_vm_deallocate;
use mach2::vm_types::mach_vm_address_t;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::mem;
use tracing::{debug, trace};

use super::{
    ControllerLivenessHint, DetachReport, EventKind, EventQueue, PollResult, StopReason,
    ThreadResumed, ThreadStopped,
};

extern "C" {
    fn mach_port_deallocate(task: mach_port_t, name: mach_port_t) -> i32;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ThreadInfo {
    port: thread_act_t,
    state: ThreadState,
    generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThreadState {
    Running,
    Stopped(StopReason),
}

#[must_use]
pub struct ProcessController {
    pid: i32,
    task: mach_port_t,
    threads: BTreeMap<u32, ThreadInfo>,
    event_queue: Option<EventQueue>,
}

// SAFETY: ProcessController is safe to send across threads because:
// - mach_port_t values are just u32 port names, valid process-wide
unsafe impl Send for ProcessController {}

impl ProcessController {
    pub fn new(pid: i32, task: mach_port_t) -> Self {
        Self {
            pid,
            task,
            threads: BTreeMap::new(),
            event_queue: None,
        }
    }

    pub fn enable_event_recording(&mut self) -> EventQueue {
        let queue = EventQueue::new();
        self.event_queue = Some(queue.clone());
        queue
    }

    fn record_event(&self, thread_id: Option<u32>, kind: EventKind) {
        if let Some(ref queue) = self.event_queue {
            queue.record(thread_id, kind);
        }
    }

    #[must_use]
    pub fn pid(&self) -> i32 {
        self.pid
    }

    #[must_use]
    pub fn task(&self) -> mach_port_t {
        self.task
    }

    #[must_use]
    pub fn thread_count(&self) -> usize {
        self.threads.len()
    }

    /// Returns `true` when the controller currently tracks no threads.
    ///
    /// This reflects only controller-owned thread state and is not
    /// authoritative proof that the OS process has exited.
    #[must_use]
    pub fn is_process_dead(&self) -> bool {
        self.threads.is_empty()
    }

    #[must_use]
    pub fn liveness_hint(&self) -> ControllerLivenessHint {
        if self.threads.is_empty() {
            ControllerLivenessHint::TrackedThreadsGone
        } else {
            ControllerLivenessHint::AliveOrUnknown
        }
    }

    /// Return currently tracked thread IDs.
    ///
    /// # Errors
    /// Returns an error if thread enumeration fails.
    pub fn enumerate_threads(&self) -> Result<Vec<u32>> {
        get_task_threads(self.task, false)
    }
    pub fn seize_all_threads(&mut self) -> Result<()> {
        let threads = get_task_threads(self.task, true)?;

        for thread_port in threads {
            if let std::collections::btree_map::Entry::Vacant(e) = self.threads.entry(thread_port) {
                trace!(target: "chronon::mach::thread", thread_port, "thread seized/tracked");
                e.insert(ThreadInfo {
                    port: thread_port,
                    state: ThreadState::Running,
                    generation: 0,
                });
                self.record_event(Some(thread_port), EventKind::ThreadSeized);
            } else {
                // Already tracked, release the duplicate send right
                unsafe { mach_port_deallocate(mach_task_self(), thread_port) };
            }
        }

        Ok(())
    }
    pub fn stop_thread(&mut self, tid: u32) -> Result<ThreadStopped> {
        if let Some(info) = self.threads.get(&tid) {
            if let ThreadState::Stopped(reason) = info.state {
                trace!(target: "chronon::mach::thread", tid, ?reason, "thread already stopped");
                return Ok(ThreadStopped::new(tid, info.generation, reason));
            }
        }

        let thread_port =
            self.threads
                .get(&tid)
                .map(|info| info.port)
                .ok_or(Error::ThreadNotFound {
                    tid: NativeThreadId::try_from(tid)?,
                })?;

        trace!(target: "chronon::mach::thread", tid, "suspending thread");
        let kr = unsafe { thread_suspend(thread_port) };
        if kr != KERN_SUCCESS {
            return Err(Error::NativeOperationFailed {
                operation: "thread_suspend",
                target: Some(u64::from(tid)),
                code: kr,
            });
        }

        let reason = StopReason::Interrupted;
        if let Some(info) = self.threads.get_mut(&tid) {
            info.state = ThreadState::Stopped(reason);
            info.generation = info.generation.saturating_add(1);
            let generation = info.generation;
            let token = ThreadStopped::new(tid, generation, reason);
            let _ = info;
            self.record_event(Some(tid), EventKind::ThreadStopped { reason });
            return Ok(token);
        }
        Err(Error::ThreadNotFound {
            tid: NativeThreadId::try_from(tid)?,
        })
    }
    pub fn continue_thread(
        &mut self,
        stopped: ThreadStopped,
        _signal: Option<nix::sys::signal::Signal>,
    ) -> Result<ThreadResumed> {
        let tid = stopped.tid();
        let generation = stopped.generation();
        let info = self.threads.get(&tid).copied();

        match info {
            Some(ThreadInfo {
                port,
                state: ThreadState::Stopped(_),
                generation: current_generation,
            }) if current_generation == generation => {
                trace!(target: "chronon::mach::thread", tid, "resuming thread");
                let kr = unsafe { thread_resume(port) };
                if kr != KERN_SUCCESS {
                    // Thread may have exited - deallocate our send right
                    if let Some(old) = self.threads.remove(&tid) {
                        unsafe { mach_port_deallocate(mach_task_self(), old.port) };
                    }
                    return Ok(ThreadResumed::new(tid, generation));
                }
                if let Some(info) = self.threads.get_mut(&tid) {
                    info.state = ThreadState::Running;
                }
                self.record_event(Some(tid), EventKind::ThreadResumed);
                Ok(ThreadResumed::new(tid, generation))
            }
            Some(_) => Err(Error::StaleThreadStopToken {
                tid: u64::from(tid),
            }),
            None => Ok(ThreadResumed::new(tid, generation)),
        }
    }
    pub fn drain_events(&mut self) -> Result<PollResult> {
        let new_threads = self.refresh_thread_list()?;
        Ok(PollResult { new_threads })
    }

    pub fn refresh_threads(&mut self) -> Result<PollResult> {
        self.drain_events()
    }

    fn refresh_thread_list(&mut self) -> Result<usize> {
        let current_threads = get_task_threads(self.task, true)?;

        let current_set: BTreeSet<u32> = current_threads.iter().copied().collect();

        let dead_threads: Vec<u32> = self
            .threads
            .keys()
            .copied()
            .filter(|tid| !current_set.contains(tid))
            .collect();

        for tid in dead_threads {
            if let Some(info) = self.threads.remove(&tid) {
                debug!(target: "chronon::mach::thread", tid, "thread exited, removing from tracking");
                self.record_event(Some(tid), EventKind::ThreadDetached);
                unsafe { mach_port_deallocate(mach_task_self(), info.port) };
            }
        }

        let mut new_count = 0;
        for thread_port in current_threads {
            if !self.threads.contains_key(&thread_port) {
                debug!(target: "chronon::mach::thread", thread_port, "new thread discovered");
                self.record_event(
                    Some(thread_port),
                    EventKind::ThreadCreated { parent_tid: None },
                );
                self.threads.insert(
                    thread_port,
                    ThreadInfo {
                        port: thread_port,
                        state: ThreadState::Running,
                        generation: 0,
                    },
                );
                new_count += 1;
            } else {
                // Already tracked, release the duplicate send right
                unsafe { mach_port_deallocate(mach_task_self(), thread_port) };
            }
        }

        Ok(new_count)
    }

    pub fn detach_all(&mut self) -> Result<DetachReport> {
        let mut report = DetachReport::default();
        for (&tid, info) in &self.threads {
            trace!(target: "chronon::mach::thread", tid, "detaching thread");
            self.record_event(Some(tid), EventKind::ThreadDetached);
            unsafe { mach_port_deallocate(mach_task_self(), info.port) };
            report.detached_threads += 1;
        }

        self.threads.clear();
        Ok(report)
    }

    fn detach_all_best_effort(&mut self) {
        if let Err(error) = self.detach_all() {
            debug!(
                target: "chronon::mach::thread",
                pid = self.pid,
                error = %error,
                "best-effort detach failed"
            );
        }
    }

    pub fn detach_and_take_root_process_exit(&mut self) -> Result<Option<crate::ProcessExit>> {
        self.detach_all()?;
        Ok(None)
    }
}

impl Drop for ProcessController {
    fn drop(&mut self) {
        if !self.threads.is_empty() {
            self.detach_all_best_effort();
        }
    }
}

/// Get list of threads in a task.
///
/// If `retain_rights` is true, the caller owns the send rights on the returned
/// ports and must deallocate them when done. If false, send rights are released
/// immediately and the returned values are just port names (useful for enumeration
/// only, not for Mach calls).
fn get_task_threads(task: mach_port_t, retain_rights: bool) -> Result<Vec<u32>> {
    let mut thread_list: *mut thread_act_t = std::ptr::null_mut();
    let mut thread_count: u32 = 0;

    let kr = unsafe { task_threads(task, &raw mut thread_list, &raw mut thread_count) };

    if kr != KERN_SUCCESS {
        return Err(Error::NativeOperationFailed {
            operation: "task_threads",
            target: Some(u64::from(task)),
            code: kr,
        });
    }

    let thread_count = usize::try_from(thread_count)
        .map_err(|_| Error::InvalidData("task_threads count exceeds usize".to_string()))?;
    if thread_count > 0 && thread_list.is_null() {
        return Err(Error::InvalidData(
            "task_threads returned a null array with a nonzero count".to_string(),
        ));
    }
    let array_size = thread_count
        .checked_mul(mem::size_of::<thread_act_t>())
        .ok_or_else(|| Error::InvalidData("task_threads array size overflow".to_string()))?;
    let threads = if thread_count == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(thread_list, thread_count) }.to_vec()
    };

    let mut cleanup_error = None;

    if !retain_rights {
        for &thread in &threads {
            let code = unsafe { mach_port_deallocate(mach_task_self(), thread) };
            if code != KERN_SUCCESS && cleanup_error.is_none() {
                cleanup_error = Some(Error::NativeOperationFailed {
                    operation: "mach_port_deallocate task thread",
                    target: Some(u64::from(thread)),
                    code,
                });
            }
        }
    }

    if array_size != 0 {
        let code = unsafe {
            mach_vm_deallocate(
                mach_task_self(),
                mach_vm_address_t::try_from(thread_list.addr()).map_err(|_| {
                    Error::InvalidData("task_threads array address exceeds u64".to_string())
                })?,
                u64::try_from(array_size).map_err(|_| {
                    Error::InvalidData("task_threads array size exceeds u64".to_string())
                })?,
            )
        };
        if code != KERN_SUCCESS && cleanup_error.is_none() {
            cleanup_error = Some(Error::NativeOperationFailed {
                operation: "mach_vm_deallocate task thread array",
                target: None,
                code,
            });
        }
    }

    if let Some(error) = cleanup_error {
        if retain_rights {
            for &thread in &threads {
                let code = unsafe { mach_port_deallocate(mach_task_self(), thread) };
                if code != KERN_SUCCESS {
                    tracing::warn!(
                        thread,
                        code,
                        "failed to release task thread port after cleanup error"
                    );
                }
            }
        }
        return Err(error);
    }

    Ok(threads)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mach2::port::MACH_PORT_NULL;

    #[test]
    fn test_process_controller_enumerate_threads() {
        let task = unsafe { mach_task_self() };
        let pid = std::process::id() as i32;
        let controller = ProcessController::new(pid, task);
        let threads = controller.enumerate_threads().unwrap();
        assert!(!threads.is_empty(), "should have at least one thread");
    }

    #[test]
    fn refresh_error_preserves_tracked_threads() {
        let tid = 42;
        let thread = ThreadInfo {
            port: MACH_PORT_NULL,
            state: ThreadState::Running,
            generation: 7,
        };
        let mut controller = ProcessController::new(std::process::id() as i32, MACH_PORT_NULL);
        controller.threads.insert(tid, thread);

        assert!(controller.drain_events().is_err());
        assert_eq!(controller.threads.get(&tid), Some(&thread));
        controller.threads.clear();
    }
}

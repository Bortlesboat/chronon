//! macOS thread suspension and process control using Mach APIs.
//!
//! `ProcessController` mirrors the Linux interface, providing thread enumeration
//! via Mach task APIs and thread suspension via `thread_suspend`/`thread_resume`.
//!
//! All these APIs are an abomination and ridiculously undocumented but here we are :)

use chronon_process::{Error, Result};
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
    #[must_use]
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

    #[must_use]
    pub fn event_queue(&self) -> Option<&EventQueue> {
        self.event_queue.as_ref()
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

    #[must_use]
    pub fn enumerate_threads(&self) -> Vec<u32> {
        get_task_threads(self.task, false).unwrap_or_default()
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

        let thread_port = self
            .threads
            .get(&tid)
            .map(|info| info.port)
            .ok_or_else(|| Error::RuntimeError(format!("Unknown thread {tid}")))?;

        trace!(target: "chronon::mach::thread", tid, "suspending thread");
        let kr = unsafe { thread_suspend(thread_port) };
        if kr != KERN_SUCCESS {
            return Err(Error::RuntimeError(format!(
                "thread_suspend failed for {tid}: kern_return {kr}"
            )));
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
        Err(Error::RuntimeError(format!("Unknown thread {tid}")))
    }
    pub fn continue_thread(
        &mut self,
        stopped: ThreadStopped,
        _signal: Option<i32>,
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
            Some(_) => Err(Error::RuntimeError(format!(
                "stale or mismatched stop token for tid {tid}"
            ))),
            None => Ok(ThreadResumed::new(tid, generation)),
        }
    }
    pub fn drain_events(&mut self) -> Result<PollResult> {
        self.refresh_threads()
    }
    pub fn refresh_threads(&mut self) -> Result<PollResult> {
        let new_threads = self.refresh_thread_list();
        Ok(PollResult { new_threads })
    }

    fn refresh_thread_list(&mut self) -> usize {
        let current_threads: Vec<u32> = get_task_threads(self.task, true).unwrap_or_default();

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

        new_count
    }

    pub fn try_detach_all(&mut self) -> Result<DetachReport> {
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

    pub fn detach_all(&mut self) {
        if let Err(error) = self.try_detach_all() {
            debug!(
                target: "chronon::mach::thread",
                pid = self.pid,
                error = %error,
                "best-effort detach failed"
            );
        }
    }

    pub fn detach_and_take_root_process_exit(&mut self) -> Option<crate::ProcessExit> {
        self.detach_all();
        None
    }
}

impl Drop for ProcessController {
    fn drop(&mut self) {
        if !self.threads.is_empty() {
            self.detach_all();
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
        return Err(Error::RuntimeError(format!(
            "task_threads failed: kern_return {kr}"
        )));
    }

    let threads =
        unsafe { std::slice::from_raw_parts(thread_list, thread_count as usize) }.to_vec();

    if !retain_rights {
        // Release send rights on each thread port
        for &thread in &threads {
            unsafe { mach_port_deallocate(mach_task_self(), thread) };
        }
    }

    // Free the kernel-allocated array (this is separate from the port rights)
    unsafe {
        mach_vm_deallocate(
            mach_task_self(),
            thread_list as usize as mach_vm_address_t,
            (thread_count as usize * mem::size_of::<thread_act_t>()) as u64,
        );
    }

    Ok(threads)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_process_controller_enumerate_threads() {
        let task = unsafe { mach_task_self() };
        let pid = std::process::id() as i32;
        let controller = ProcessController::new(pid, task);
        let threads = controller.enumerate_threads();
        assert!(!threads.is_empty(), "should have at least one thread");
    }
}

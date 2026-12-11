//! macOS thread suspension and process control using Mach APIs.
//!
//! `ProcessController` mirrors the Linux interface, providing thread enumeration
//! via Mach task APIs and thread suspension via `thread_suspend`/`thread_resume`.
//!
//! Each thread port returned by `task_threads` carries a send right. Enumeration
//! retains one right per tracked thread and releases rights that are not retained.

use crate::{Error, Result};
use chronon_process::NativeThreadId;
use mach2::kern_return::{KERN_FAILURE, KERN_INVALID_ARGUMENT, KERN_SUCCESS, KERN_TERMINATED};
use mach2::mach_types::thread_act_t;
use mach2::message::MACH_SEND_INVALID_DEST;
use mach2::port::mach_port_t;
use mach2::task::task_threads;
use mach2::thread_act;
use mach2::traps::mach_task_self;
use mach2::vm::mach_vm_deallocate;
use mach2::vm_types::mach_vm_address_t;
use std::collections::BTreeMap;
use std::mem;
use tracing::{debug, trace};

use super::{next_controller_id, ControllerLivenessHint, ThreadStopped};

extern "C" {
    fn mach_port_deallocate(task: mach_port_t, name: mach_port_t) -> i32;
}

fn resume_thread(port: thread_act_t) -> i32 {
    // SAFETY: the controller owns the send right for this stopped thread.
    #[expect(deprecated, reason = "macOS 15 does not provide thread_resume2")]
    unsafe {
        thread_act::thread_resume(port)
    }
}

/// Whether this controller owns a Mach suspension for a tracked thread.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ThreadState {
    /// The controller does not own a suspension.
    Running,
    /// The controller owns a suspension for one stop generation.
    Stopped {
        /// Rejects resume tokens from an earlier stop.
        generation: u64,
    },
}

#[must_use]
/// Owns the Mach send rights used to suspend a process's threads.
///
/// Drop resumes stopped threads and releases all thread rights still held by
/// the controller.
pub struct ProcessController {
    controller_id: u64,
    next_stop_generation: u64,
    pid: i32,
    task: mach_port_t,
    threads: BTreeMap<u32, ThreadState>,
}

impl ProcessController {
    /// Create a controller for a process and an existing Mach task port.
    pub fn new(pid: i32, task: mach_port_t) -> Self {
        Self {
            controller_id: next_controller_id(),
            next_stop_generation: 1,
            pid,
            task,
            threads: BTreeMap::new(),
        }
    }

    #[must_use]
    pub(super) fn liveness_hint(&self) -> ControllerLivenessHint {
        if self.threads.is_empty() {
            ControllerLivenessHint::TrackedThreadsGone
        } else {
            ControllerLivenessHint::AliveOrUnknown
        }
    }

    /// Return currently tracked thread IDs.
    pub fn enumerate_threads(&self) -> Result<Vec<u32>> {
        Ok(self.threads.keys().copied().collect())
    }
    /// Add every current task thread to this controller.
    ///
    /// The controller takes ownership of one send right per new thread and
    /// releases duplicate rights returned by later scans.
    pub fn seize_all_threads(&mut self) -> Result<()> {
        let threads = get_task_threads(self.task)?;

        for thread_port in threads {
            if let std::collections::btree_map::Entry::Vacant(e) = self.threads.entry(thread_port) {
                trace!(target: "chronon::mach::thread", thread_port, "thread seized/tracked");
                e.insert(ThreadState::Running);
            } else {
                // Already tracked, release the duplicate send right
                // SAFETY: task_threads returned a separate owned send right.
                unsafe { mach_port_deallocate(mach_task_self(), thread_port) };
            }
        }

        Ok(())
    }
    /// Suspend a tracked Mach thread and return a token for that exact stop.
    pub fn stop_thread(&mut self, tid: u32) -> Result<ThreadStopped> {
        let Some(state) = self.threads.get_mut(&tid) else {
            return Err(Error::ThreadNotFound {
                tid: NativeThreadId::try_from(tid)?,
            });
        };
        if let ThreadState::Stopped { generation } = state {
            trace!(target: "chronon::mach::thread", tid, "thread already stopped");
            return Ok(ThreadStopped::new(tid, *generation, self.controller_id));
        }

        let generation = self.next_stop_generation;
        self.next_stop_generation = self
            .next_stop_generation
            .checked_add(1)
            .ok_or(Error::IntegerOverflow("thread stop generation"))?;

        trace!(target: "chronon::mach::thread", tid, "suspending thread");
        // SAFETY: the controller owns a send right for this tracked thread port.
        #[expect(deprecated, reason = "macOS 15 does not provide thread_suspend2")]
        let kr = unsafe { thread_act::thread_suspend(tid) };
        if kr != KERN_SUCCESS {
            return Err(Error::NativeOperationFailed {
                operation: "thread_suspend",
                target: Some(u64::from(tid)),
                code: kr,
            });
        }

        *state = ThreadState::Stopped { generation };
        Ok(ThreadStopped::new(tid, generation, self.controller_id))
    }
    /// Resume the thread named by a current stop token.
    pub fn continue_thread(
        &mut self,
        stopped: ThreadStopped,
        _signal: Option<nix::sys::signal::Signal>,
    ) -> Result<()> {
        self.continue_thread_with(stopped, resume_thread)
    }

    fn continue_thread_with(
        &mut self,
        stopped: ThreadStopped,
        resume: impl FnOnce(thread_act_t) -> i32,
    ) -> Result<()> {
        if !stopped.belongs_to(self.controller_id) {
            return Err(Error::StaleThreadStopToken {
                tid: u64::from(stopped.tid()),
            });
        }
        let tid = stopped.tid();
        let generation = stopped.generation();

        match self.threads.get_mut(&tid) {
            Some(state) if *state == (ThreadState::Stopped { generation }) => {
                trace!(target: "chronon::mach::thread", tid, "resuming thread");
                let kr = resume(tid);
                if kr == KERN_FAILURE {
                    // Another debugger may have consumed our suspension while
                    // running this thread. There is no stop left to own.
                    *state = ThreadState::Running;
                    return Ok(());
                }
                if kr != KERN_SUCCESS {
                    return Err(Error::NativeOperationFailed {
                        operation: "thread_resume",
                        target: Some(u64::from(tid)),
                        code: kr,
                    });
                }
                *state = ThreadState::Running;
                Ok(())
            }
            _ => Err(Error::StaleThreadStopToken {
                tid: u64::from(tid),
            }),
        }
    }
    /// Refresh the tracked task-thread list.
    pub fn drain_events(&mut self) -> Result<()> {
        self.refresh_thread_list()
    }

    fn refresh_thread_list(&mut self) -> Result<()> {
        let mut current_threads = get_task_threads(self.task)?;
        current_threads.sort_unstable();

        self.threads.retain(|tid, _| {
            let is_current = current_threads.binary_search(tid).is_ok();
            if !is_current {
                debug!(target: "chronon::mach::thread", tid = *tid, "thread exited, removing from tracking");
                // SAFETY: removing the entry transfers its owned send right here.
                unsafe { mach_port_deallocate(mach_task_self(), *tid) };
            }
            is_current
        });

        for thread_port in current_threads {
            if let std::collections::btree_map::Entry::Vacant(entry) =
                self.threads.entry(thread_port)
            {
                debug!(target: "chronon::mach::thread", thread_port, "new thread discovered");
                entry.insert(ThreadState::Running);
            } else {
                // Already tracked, release the duplicate send right
                // SAFETY: deallocation consumes only that duplicate send right.
                unsafe { mach_port_deallocate(mach_task_self(), thread_port) };
            }
        }

        Ok(())
    }

    fn detach_all(&mut self) -> Result<()> {
        self.detach_all_with(resume_thread, |port| {
            // SAFETY: detach_all_with releases each owned send right once.
            unsafe { mach_port_deallocate(mach_task_self(), port) }
        })
    }

    fn detach_all_with(
        &mut self,
        mut resume: impl FnMut(thread_act_t) -> i32,
        mut release: impl FnMut(thread_act_t) -> i32,
    ) -> Result<()> {
        let mut first_error = None;
        let tids: Vec<u32> = self.threads.keys().copied().collect();
        for tid in tids {
            let Some(state) = self.threads.get(&tid).copied() else {
                continue;
            };
            trace!(target: "chronon::mach::thread", tid, "detaching thread");
            if let ThreadState::Stopped { generation } = state {
                let stopped = ThreadStopped::new(tid, generation, self.controller_id);
                match self.continue_thread_with(stopped, &mut resume) {
                    Ok(()) => {}
                    Err(Error::NativeOperationFailed {
                        operation: "thread_resume",
                        code: KERN_TERMINATED | KERN_INVALID_ARGUMENT | MACH_SEND_INVALID_DEST,
                        ..
                    }) => {}
                    Err(error) => {
                        first_error.get_or_insert(error);
                        continue;
                    }
                }
            }
            if self.threads.remove(&tid).is_some() {
                let _ = release(tid);
            }
        }

        first_error.map_or(Ok(()), Err)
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

    fn release_remaining_thread_rights(&mut self) {
        // SAFETY: mem::take below gives the closure each remaining owned right once.
        self.release_remaining_thread_rights_with(|port| unsafe {
            mach_port_deallocate(mach_task_self(), port)
        });
    }

    fn release_remaining_thread_rights_with(
        &mut self,
        mut release: impl FnMut(thread_act_t) -> i32,
    ) {
        for (tid, _) in mem::take(&mut self.threads) {
            let code = release(tid);
            if code != KERN_SUCCESS {
                debug!(
                    target: "chronon::mach::thread",
                    tid,
                    code,
                    "failed to release thread port during terminal cleanup"
                );
            }
        }
    }

    /// Resume and release all tracked threads.
    ///
    /// Mach thread control does not expose the root process's exit status, so a
    /// successful call always returns `None`.
    pub fn detach_and_take_root_process_exit(&mut self) -> Result<Option<crate::ProcessExit>> {
        self.detach_all()?;
        Ok(None)
    }
}

impl Drop for ProcessController {
    fn drop(&mut self) {
        if !self.threads.is_empty() {
            self.detach_all_best_effort();
            // Explicit detach retains failed resumes for retry. Drop is the
            // terminal path, so any rights still owned after that retry must
            // be released before the controller disappears.
            self.release_remaining_thread_rights();
        }
    }
}

/// Get list of threads in a task.
///
/// The caller owns the send rights on the returned ports and must deallocate them.
fn get_task_threads(task: mach_port_t) -> Result<Vec<u32>> {
    let mut thread_list: *mut thread_act_t = std::ptr::null_mut();
    let mut thread_count: u32 = 0;

    // SAFETY: both output pointers are writable. On success task_threads returns
    // an array allocated in this task and one owned send right per entry.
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
        // SAFETY: a successful task_threads call initialized thread_count entries,
        // and the nonzero case above rejects a null array.
        unsafe { std::slice::from_raw_parts(thread_list, thread_count) }.to_vec()
    };

    let mut cleanup_error = None;

    if array_size != 0 {
        // SAFETY: thread_list and array_size describe the VM allocation returned
        // by task_threads. The copied send rights remain valid after this call.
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
        for &thread in &threads {
            // SAFETY: task_threads gave the caller one owned send right per entry.
            let code = unsafe { mach_port_deallocate(mach_task_self(), thread) };
            if code != KERN_SUCCESS {
                tracing::warn!(
                    thread,
                    code,
                    "failed to release task thread port after cleanup error"
                );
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
        // SAFETY: mach_task_self takes no pointers and returns this task's port name.
        let task = unsafe { mach_task_self() };
        let pid = std::process::id() as i32;
        let mut controller = ProcessController::new(pid, task);
        controller.seize_all_threads().unwrap();
        let threads = controller.enumerate_threads().unwrap();
        assert!(!threads.is_empty(), "should have at least one thread");
    }

    #[test]
    fn refresh_error_preserves_tracked_threads() {
        let tid = 42;
        let thread = ThreadState::Running;
        let mut controller = ProcessController::new(std::process::id() as i32, MACH_PORT_NULL);
        controller.threads.insert(tid, thread);

        assert!(controller.drain_events().is_err());
        assert_eq!(controller.threads.get(&tid), Some(&thread));
        controller.threads.clear();
    }

    #[test]
    fn resume_failure_preserves_state_for_retry() {
        let tid = 42;
        let generation = 7;
        let mut controller = ProcessController::new(std::process::id() as i32, MACH_PORT_NULL);
        controller
            .threads
            .insert(tid, ThreadState::Stopped { generation });
        let stopped = ThreadStopped::new(tid, generation, controller.controller_id);

        let error = controller
            .continue_thread_with(stopped, |_| KERN_INVALID_ARGUMENT)
            .expect_err("failed resume must be reported");
        assert!(matches!(
            error,
            Error::NativeOperationFailed {
                operation: "thread_resume",
                target: Some(42),
                code: KERN_INVALID_ARGUMENT,
            }
        ));
        assert!(matches!(
            controller.threads.get(&tid),
            Some(ThreadState::Stopped { generation: 7 })
        ));

        controller
            .continue_thread_with(stopped, |_| KERN_SUCCESS)
            .expect("retry should resume the thread");
        assert!(matches!(
            controller.threads.get(&tid),
            Some(ThreadState::Running)
        ));
        controller.threads.clear();
    }

    #[test]
    fn resume_after_foreign_resume_clears_stopped_state() {
        let tid = 42;
        let generation = 7;
        let mut controller = ProcessController::new(std::process::id() as i32, MACH_PORT_NULL);
        controller
            .threads
            .insert(tid, ThreadState::Stopped { generation });
        let stopped = ThreadStopped::new(tid, generation, controller.controller_id);

        controller
            .continue_thread_with(stopped, |_| KERN_FAILURE)
            .unwrap();
        assert_eq!(controller.threads.get(&tid), Some(&ThreadState::Running));
        controller.threads.clear();
    }

    #[test]
    fn resume_rejects_invalid_stop_tokens() {
        let tid = 42;
        let generation = 7;
        let mut controller = ProcessController::new(std::process::id() as i32, MACH_PORT_NULL);
        controller
            .threads
            .insert(tid, ThreadState::Stopped { generation });

        let wrong_controller = ThreadStopped::new(tid, generation, controller.controller_id + 1);
        let missing_thread = ThreadStopped::new(tid + 1, generation, controller.controller_id);
        let wrong_generation = ThreadStopped::new(tid, generation + 1, controller.controller_id);
        for (stopped, expected_tid) in [
            (wrong_controller, tid),
            (missing_thread, tid + 1),
            (wrong_generation, tid),
        ] {
            assert!(matches!(
                controller.continue_thread_with(stopped, |_| panic!("resume must not be called")),
                Err(Error::StaleThreadStopToken { tid }) if tid == u64::from(expected_tid)
            ));
        }
        assert!(matches!(
            controller.threads.get(&tid),
            Some(ThreadState::Stopped { generation: 7 })
        ));
        controller.threads.clear();
    }

    #[test]
    fn release_remaining_thread_rights_drains_map() {
        let mut controller = ProcessController::new(std::process::id() as i32, MACH_PORT_NULL);
        controller.threads.insert(141, ThreadState::Running);
        controller
            .threads
            .insert(142, ThreadState::Stopped { generation: 2 });
        let mut released = Vec::new();

        controller.release_remaining_thread_rights_with(|port| {
            released.push(port);
            KERN_SUCCESS
        });

        assert_eq!(released, vec![141, 142]);
        assert!(controller.threads.is_empty());
    }

    #[test]
    fn detach_ignores_dead_thread_resumes() {
        let mut controller = ProcessController::new(std::process::id() as i32, MACH_PORT_NULL);
        let mut released = Vec::new();
        for (tid, code) in [
            (42, KERN_TERMINATED),
            (43, KERN_INVALID_ARGUMENT),
            (44, MACH_SEND_INVALID_DEST),
        ] {
            controller
                .threads
                .insert(tid, ThreadState::Stopped { generation: 7 });
            controller
                .detach_all_with(
                    |_| code,
                    |port| {
                        released.push(port);
                        KERN_SUCCESS
                    },
                )
                .expect("dead thread should already be detached");
        }
        assert_eq!(released, vec![42, 43, 44]);

        controller
            .threads
            .insert(45, ThreadState::Stopped { generation: 8 });
        let error = controller
            .detach_all_with(|_| 6, |_| panic!("failed resume must retain the port"))
            .expect_err("other resume failures must remain visible");
        assert!(matches!(
            error,
            Error::NativeOperationFailed {
                operation: "thread_resume",
                target: Some(45),
                code: 6,
            }
        ));
        assert!(controller.threads.contains_key(&45));
        controller.threads.clear();
    }
}

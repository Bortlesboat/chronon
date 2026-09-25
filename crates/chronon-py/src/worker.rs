//! Cancellation and cleanup for Python background workers.

use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;

/// Join handle with cooperative cancellation and nonblocking drop.
///
/// Explicit `join` waits with the GIL released. Drop uses the process-wide
/// reaper when it is available, so Python object cleanup does not wait.
pub(crate) struct BackgroundWorker {
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    creator_pid: u32,
}

impl BackgroundWorker {
    pub(crate) fn new(cancel: Arc<AtomicBool>, handle: JoinHandle<()>) -> Self {
        Self {
            cancel,
            handle: Some(handle),
            creator_pid: std::process::id(),
        }
    }

    pub(crate) fn check_process(&self) -> PyResult<()> {
        if !self.is_creator_process() {
            return Err(PyRuntimeError::new_err(
                "background profiling handles cannot be used after fork",
            ));
        }
        Ok(())
    }

    pub(crate) fn is_creator_process(&self) -> bool {
        self.creator_pid == std::process::id()
    }

    pub(crate) fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(handle) = &self.handle {
            handle.thread().unpark();
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        self.handle.is_some()
    }

    pub(crate) fn join(&mut self, py: Python<'_>, panic_message: &'static str) -> PyResult<()> {
        self.check_process()?;
        if let Some(handle) = self.handle.take() {
            py.detach(move || handle.join())
                .map_err(|_| PyRuntimeError::new_err(panic_message))?;
        }
        Ok(())
    }
}

impl Drop for BackgroundWorker {
    fn drop(&mut self) {
        if !self.is_creator_process() {
            return;
        }
        self.cancel();
        if let Some(handle) = self.handle.take() {
            // If the reaper is unavailable or the send fails, dropping the
            // handle detaches the worker. Drop must not wait while Python can
            // hold the GIL.
            if let Some(tx) = join_reaper_sender() {
                let _ = tx.send(handle);
            }
        }
    }
}

static JOIN_REAPER: OnceLock<Option<Sender<JoinHandle<()>>>> = OnceLock::new();

fn join_reaper_sender() -> Option<Sender<JoinHandle<()>>> {
    JOIN_REAPER
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel::<JoinHandle<()>>();
            let spawn = std::thread::Builder::new()
                .name("chronon-join-reaper".to_string())
                .spawn(move || {
                    while let Ok(handle) = rx.recv() {
                        let _ = handle.join();
                    }
                });
            match spawn {
                Ok(_) => Some(tx),
                Err(_) => None,
            }
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn dropping_worker_cancels_without_waiting_for_completion() {
        let cancel = Arc::new(AtomicBool::new(false));
        let (release, blocked) = mpsc::channel();
        let handle = std::thread::spawn(move || blocked.recv().unwrap());
        let worker = BackgroundWorker::new(Arc::clone(&cancel), handle);
        let (dropped, drop_received) = mpsc::channel();
        let dropper = std::thread::spawn(move || {
            drop(worker);
            dropped.send(()).unwrap();
        });

        let result = drop_received.recv_timeout(Duration::from_secs(3));
        release.send(()).unwrap();
        dropper.join().unwrap();

        assert!(result.is_ok());
        assert!(cancel.load(Ordering::Relaxed));
    }
}

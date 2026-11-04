//! Linux core-file native-only unwinding.

use super::{get_stats_gated, CoreNativeOnlyUnwinder};
use crate::stats::record_native_unwind_outcome;
use crate::{
    time_phase, CoreFileCapture, LibDiscoveryMethod, NativeUnwindConfig, NativeUnwinder, Result,
    ThreadSample, ThreadStatus, ThreadStopState, UnwinderStats,
};
use chronon_native_engine::capture_contract::{CapturedThreadIdentity, ThreadCapture};
use chronon_process::CoreFileProcess;
use std::path::Path;

impl CoreNativeOnlyUnwinder {
    /// Open a core file and build native unwind state from its modules.
    ///
    /// A core file with no captured thread state is rejected.
    pub fn from_core_file(
        path: &Path,
        lib_method: LibDiscoveryMethod,
        native_config: NativeUnwindConfig,
        collect_stats: bool,
    ) -> Result<Self> {
        let core = CoreFileProcess::open(path, lib_method)?;
        let thread_states = core.parse_thread_states()?;

        if thread_states.is_empty() {
            return Err(crate::Error::CoreFileHasNoThreadStates);
        }

        let native_unwinder = NativeUnwinder::for_core_file(&core, native_config.engine)?;
        let capture = CoreFileCapture::new(thread_states, core);

        Ok(Self {
            capture,
            native_unwinder,
            stats: UnwinderStats::default(),
            collect_stats,
        })
    }

    /// Return statistics when collection was enabled in the config.
    pub fn get_stats(&self) -> Result<&UnwinderStats> {
        get_stats_gated(self.collect_stats, &self.stats)
    }

    /// Sample all threads in the core file and invoke the callback for each native stack.
    ///
    /// Empty stacks and per-thread capture or unwind failures are skipped.
    /// Callback errors stop the traversal.
    pub fn sample_all_threads<F>(&mut self, mut callback: F) -> Result<()>
    where
        F: FnMut(ThreadSample<'_>) -> Result<()>,
    {
        if self.collect_stats {
            self.stats.total_samples += 1;
        }

        let thread_ids = self.capture.thread_ids();

        for tid in thread_ids {
            let mut captured = match self
                .capture
                .capture_inner(CapturedThreadIdentity::Native(tid))
            {
                Ok(captured) => captured,
                Err(error) => {
                    if self.collect_stats {
                        self.stats
                            .error_stats
                            .record(crate::SampleErrorKind::NativeThreadCapture);
                    }
                    tracing::trace!(
                        target: "chronon::unwinder::native",
                        tid = %tid,
                        error = %error,
                        "failed to capture native thread state"
                    );
                    continue;
                }
            };

            let regs = captured.regs;
            let mut read_fn = |address| captured.stack.read_u64(address).ok_or(());
            let result = time_phase!(
                self.collect_stats,
                self.stats.phase_timing.native_unwind,
                self.native_unwinder
                    .unwind_with_memory_reader(&regs, &mut read_fn)
                    .map_err(crate::Error::from)
                    .and_then(|stack| stack.ok_or(crate::Error::NativeUnwinderUnavailable))
            );
            record_native_unwind_outcome(
                &self.stats.error_stats,
                self.collect_stats,
                result.as_ref().map(|stack| &stack.stop_reason),
            );
            let native_stack = match result {
                Ok(stack) => stack,
                Err(e) => {
                    tracing::trace!(
                        target: "chronon::unwinder::native",
                        tid = %tid,
                        error = %e,
                        "core native unwind failed"
                    );
                    continue;
                }
            };

            if native_stack.is_empty() {
                continue;
            }

            let frame_list = crate::native::frame_list_from_native_stack(native_stack);

            if !frame_list.is_empty() {
                callback(ThreadSample {
                    interpreter_id: None,
                    thread_id: tid,
                    status: ThreadStatus::UNKNOWN,
                    frames: &frame_list,
                    incomplete_reason: None,
                    trace_context: None,
                    stop_state: ThreadStopState::None,
                    syscall_description: None,
                })?;
            }
        }

        Ok(())
    }
}

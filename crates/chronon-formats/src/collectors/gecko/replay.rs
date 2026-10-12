//! Prepared replay integration for Gecko output.

use super::*;

#[derive(Default)]
/// Replay caches global frame data first, then interns stack prefixes separately
/// in each thread because Gecko stack indices are thread-local.
pub(in crate::collectors) struct GeckoReplayState {
    frames: Vec<GeckoFrame>,
    frame_index: FxHashMap<GeckoFrame, u32>,
    thread_stacks: FxHashMap<(PreparedStackId, ThreadKey), Option<StackIdx>>,
}

#[derive(Debug, thiserror::Error)]
pub(in crate::collectors) enum GeckoReplayError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("prepared Gecko frame table exceeds u32::MAX")]
    FrameTableOverflow,
    #[error("Gecko thread {process_id}:{thread_id} was not prepared")]
    ThreadNotPrepared { process_id: i32, thread_id: u64 },
}

impl From<GeckoReplayError> for io::Error {
    fn from(error: GeckoReplayError) -> Self {
        match error {
            GeckoReplayError::Io(error) => error,
            error => Self::other(error),
        }
    }
}

impl ReplayStrategy for GeckoCollector {
    type State = GeckoReplayState;
    type Stack = Box<[u32]>;
    type Batch = Vec<ReplaySampleInfo>;
    type Error = GeckoReplayError;

    fn prepare_sample(
        &mut self,
        process_id: i32,
        tid: u64,
        timestamp_us: u64,
        status: ThreadStatus,
    ) -> io::Result<bool> {
        let elapsed_us = timestamp_us.saturating_sub(self.start_timestamp_us);
        let time_ms = elapsed_us as f64 / 1000.0;
        self.observe_thread_status(process_id, tid, status, time_ms)?;
        Ok(!self.should_skip_sample(status))
    }

    fn prepare_stack(
        &mut self,
        state: &mut Self::State,
        frame_list: &FrameList,
    ) -> Result<Option<Self::Stack>, Self::Error> {
        let mut frame_data = std::mem::take(&mut self.frame_data_buf);
        let result = (|| {
            self.collect_frame_list_data(frame_list, &mut frame_data)?;
            if frame_data.is_empty() {
                return Ok(None);
            }
            let mut prepared_stack = Vec::with_capacity(frame_data.len());
            for frame in &frame_data {
                let frame_idx = if let Some(&frame_idx) = state.frame_index.get(frame) {
                    frame_idx
                } else {
                    let frame_idx = u32::try_from(state.frames.len())
                        .map_err(|_| GeckoReplayError::FrameTableOverflow)?;
                    state.frames.push(*frame);
                    state.frame_index.insert(*frame, frame_idx);
                    frame_idx
                };
                prepared_stack.push(frame_idx);
            }
            Ok(Some(prepared_stack.into_boxed_slice()))
        })();
        self.frame_data_buf = frame_data;
        result
    }

    fn collect_stack(
        &mut self,
        state: &mut Self::State,
        process_id: i32,
        tid: u64,
        stack_id: PreparedStackId,
        stack: &Self::Stack,
        samples: &Self::Batch,
    ) -> Result<(), Self::Error> {
        if samples.is_empty() {
            return Ok(());
        }
        let thread_key = ThreadKey::new(process_id, tid);
        let cache_key = (stack_id, thread_key);
        let stack_idx = if let Some(stack_idx) = state.thread_stacks.get(&cache_key) {
            *stack_idx
        } else {
            let thread =
                self.threads
                    .get_mut(&thread_key)
                    .ok_or(GeckoReplayError::ThreadNotPrepared {
                        process_id,
                        thread_id: tid,
                    })?;
            let frame_data = stack
                .iter()
                .map(|&frame_idx| &state.frames[frame_idx as usize]);
            let stack_idx = Self::build_stack_idx(&mut thread.data, frame_data)?;
            state.thread_stacks.insert(cache_key, stack_idx);
            stack_idx
        };

        for sample in samples {
            let elapsed_us = sample.timestamp_us.saturating_sub(self.start_timestamp_us);
            self.add_sample_with_stack_idx(thread_key, elapsed_us, stack_idx, sample.status)?;
        }
        Ok(())
    }

    fn reset_state(&mut self, state: &mut Self::State) {
        // Collector string, frame, sample, and marker tables remain valid.
        // Only handles owned by the prepared replay are reset.
        state.frames.clear();
        state.frame_index.clear();
        state.thread_stacks.clear();
    }
}

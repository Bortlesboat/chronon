//! Typed snapshots from speculative batched Python reads.

use chronon_python_engine::objects::remote::{
    RemoteInterpreterFrame, RemoteThreadState, RemoteThreadStateReadSpec,
};
use chronon_python_engine::offsets::PyDebugOffsets;
use chronon_python_engine::{FrameAddr, ThreadStateAddr};

use chronon_process::Result;

/// Bytes for a predicted frame read, paired with the address they came from.
pub(crate) struct FrameReadBuffer<'a> {
    addr: FrameAddr,
    buffer: &'a [u8],
}

impl<'a> FrameReadBuffer<'a> {
    #[must_use]
    pub(crate) fn new(addr: FrameAddr, buffer: &'a [u8]) -> Self {
        Self { addr, buffer }
    }
}

/// Parsed `_PyInterpreterFrame` captured before the frame walker asks for it.
pub(crate) struct FrameSnapshot {
    pub(crate) addr: FrameAddr,
    pub(crate) frame: RemoteInterpreterFrame,
}

/// Parsed `PyThreadState` captured by a speculative sample read.
pub(crate) struct ThreadStateSnapshot {
    tstate_addr: ThreadStateAddr,
    state: RemoteThreadState,
    top_frame: Option<FrameSnapshot>,
}

impl ThreadStateSnapshot {
    pub(crate) fn from_buffers(
        tstate_addr: ThreadStateAddr,
        thread_buffer: &[u8],
        thread_state: RemoteThreadStateReadSpec,
        frame_read: Option<FrameReadBuffer<'_>>,
        debug_offsets: &PyDebugOffsets,
    ) -> Result<Self> {
        let state = thread_state.parse(thread_buffer)?;
        let top_frame = match frame_read {
            Some(frame_read) if state.current_frame() == frame_read.addr => Some(FrameSnapshot {
                addr: frame_read.addr,
                frame: RemoteInterpreterFrame::from_slice(frame_read.buffer, debug_offsets)?,
            }),
            _ => None,
        };

        Ok(Self {
            tstate_addr,
            state,
            top_frame,
        })
    }

    #[must_use]
    pub(crate) fn tstate_addr(&self) -> ThreadStateAddr {
        self.tstate_addr
    }

    #[must_use]
    pub(crate) fn into_parts(self) -> (RemoteThreadState, Option<FrameSnapshot>) {
        (self.state, self.top_frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronon_python_engine::constants::{SIZEOF_INTERP_FRAME, SIZEOF_THREAD_STATE};

    #[test]
    fn thread_snapshot_ignores_stale_predicted_frame() {
        let mut debug_offsets = PyDebugOffsets::default();
        debug_offsets.thread_state.size = SIZEOF_THREAD_STATE as u64;
        debug_offsets.thread_state.current_frame = 16;

        let tstate_addr = ThreadStateAddr::new(0xCAFE);
        let current_frame = FrameAddr::new(0x1000);
        let predicted_frame = FrameAddr::new(0x2000);
        let read_spec = RemoteThreadState::read_spec(&debug_offsets);
        let mut thread_buffer = vec![0; read_spec.byte_len()];
        let frame_offset = debug_offsets.thread_state.current_frame as usize;
        thread_buffer[frame_offset..frame_offset + std::mem::size_of::<usize>()]
            .copy_from_slice(&current_frame.as_usize().to_ne_bytes());
        let frame_buffer = [0u8; SIZEOF_INTERP_FRAME];

        let snapshot = ThreadStateSnapshot::from_buffers(
            tstate_addr,
            &thread_buffer,
            read_spec,
            Some(FrameReadBuffer::new(predicted_frame, &frame_buffer)),
            &debug_offsets,
        )
        .expect("thread snapshot should parse");
        let (state, top_frame) = snapshot.into_parts();

        assert_eq!(state.current_frame(), current_frame);
        assert!(top_frame.is_none());
    }
}

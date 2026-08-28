//! Typed snapshots from speculative batched Python reads.

use crate::Result;
use chronon_python_engine::constants::{SIZEOF_INTERP_FRAME, SIZEOF_THREAD_STATE};
use chronon_python_engine::objects::remote::{
    RemoteInterpreterFrame, RemoteThreadState, RemoteThreadStateReadSpec,
};
use chronon_python_engine::offsets::PyDebugOffsets;
use chronon_python_engine::{FrameAddr, ThreadStateAddr};

/// Read the predicted frame before the thread state that validates it.
pub(crate) fn read_frame_then_tstate<P: crate::ProcessMemory>(
    process: &P,
    frame: FrameAddr,
    frame_buffer: &mut [u8],
    tstate: ThreadStateAddr,
    thread_buffer: &mut [u8],
) -> Result<()> {
    use chronon_process::RemoteRead;
    Ok(process.read_vectored(&mut [
        RemoteRead::new(frame.as_remote(), frame_buffer),
        RemoteRead::new(tstate.as_remote(), thread_buffer),
    ])?)
}

/// Read the predicted frame and interpreter before the validating thread state.
pub(crate) fn read_frame_then_interp_then_tstate<P: crate::ProcessMemory>(
    process: &P,
    frame: FrameAddr,
    frame_buffer: &mut [u8],
    interp: chronon_process::RemoteAddress,
    interp_buffer: &mut [u8],
    tstate: ThreadStateAddr,
    thread_buffer: &mut [u8],
) -> Result<()> {
    use chronon_process::RemoteRead;
    Ok(process.read_vectored(&mut [
        RemoteRead::new(frame.as_remote(), frame_buffer),
        RemoteRead::new(interp, interp_buffer),
        RemoteRead::new(tstate.as_remote(), thread_buffer),
    ])?)
}

/// Bytes for a predicted frame read, paired with the address they came from.
pub(crate) struct FrameReadBuffer {
    addr: FrameAddr,
    buffer: [u8; SIZEOF_INTERP_FRAME],
}

impl FrameReadBuffer {
    #[must_use]
    pub(crate) fn new(addr: FrameAddr, buffer: [u8; SIZEOF_INTERP_FRAME]) -> Self {
        Self { addr, buffer }
    }
}

/// Parsed `_PyInterpreterFrame` captured before the frame walker asks for it.
pub(super) struct FrameSnapshot {
    pub(super) addr: FrameAddr,
    pub(super) frame: RemoteInterpreterFrame,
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
        thread_buffer: [u8; SIZEOF_THREAD_STATE],
        thread_state: RemoteThreadStateReadSpec,
        frame_read: Option<FrameReadBuffer>,
        debug_offsets: &PyDebugOffsets,
    ) -> Result<Self> {
        let state = thread_state.parse_array(thread_buffer);
        let current_frame = state.current_frame()?;
        let top_frame = frame_read
            .filter(|frame_read| current_frame == frame_read.addr)
            .map(|frame_read| FrameSnapshot {
                addr: frame_read.addr,
                frame: RemoteInterpreterFrame::from_buffer(frame_read.buffer, debug_offsets),
            });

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
    pub(super) fn into_parts(self) -> (RemoteThreadState, Option<FrameSnapshot>) {
        (self.state, self.top_frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronon_python_engine::constants::{SIZEOF_INTERP_FRAME, SIZEOF_THREAD_STATE};

    #[test]
    fn thread_snapshot_ignores_stale_predicted_frame() -> crate::Result<()> {
        let mut debug_offsets = chronon_python_engine::offsets::test_support::debug_offsets();
        debug_offsets.thread_state.size = chronon_python_engine::offsets::RemoteStructSize::new(
            std::num::NonZeroUsize::new(SIZEOF_THREAD_STATE)
                .expect("nonzero thread-state test size"),
        );
        debug_offsets.thread_state.current_frame = chronon_process::StructOffset::new(16);

        let tstate_addr = ThreadStateAddr::new(0xCAFE);
        let current_frame = FrameAddr::new(0x1000);
        let predicted_frame = FrameAddr::new(0x2000);
        let read_spec = RemoteThreadStateReadSpec::new(&debug_offsets)?;
        let mut thread_buffer = [0; SIZEOF_THREAD_STATE];
        let frame_offset = debug_offsets.thread_state.current_frame.as_usize();
        thread_buffer[frame_offset..frame_offset + std::mem::size_of::<usize>()]
            .copy_from_slice(&current_frame.as_usize().to_ne_bytes());
        let frame_buffer = [0u8; SIZEOF_INTERP_FRAME];

        let snapshot = ThreadStateSnapshot::from_buffers(
            tstate_addr,
            thread_buffer,
            read_spec,
            Some(FrameReadBuffer::new(predicted_frame, frame_buffer)),
            &debug_offsets,
        )?;
        let (state, top_frame) = snapshot.into_parts();

        assert_eq!(state.current_frame()?, current_frame);
        assert!(top_frame.is_none());
        Ok(())
    }
}

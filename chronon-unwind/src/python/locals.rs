//! Local-variable extraction for Python frames.

use crate::python::stack::frames::{validate_frame, FrameSkipReason};
use crate::stats::SampleErrorKind;
use crate::unwinder::RemoteUnwinder;
use crate::ProcessMemory;
use chronon_process::capture::ThreadCapture;
pub use chronon_python_engine::objects::locals::FrameBindings as FrameLocals;
use chronon_python_engine::objects::locals::LocalsReader;
use chronon_python_engine::objects::remote::RemoteInterpreterFrame;
use chronon_python_engine::{FrameAddr, LocalRenderMode};

/// Read locals for selected frames without failing the enclosing stack sample.
pub(crate) fn collect_thread_frame_locals<P: ProcessMemory, C: ThreadCapture, S>(
    unwinder: &mut RemoteUnwinder<P, C, S>,
    start_frame: FrameAddr,
    expected_python_frames: usize,
    render_mode: LocalRenderMode,
) -> Vec<FrameLocals> {
    // Walk at most 4096 live records. Skipped records do not consume the
    // requested Python-frame count, so locals stay aligned with sampled frames.
    const MAX_FRAMES: usize = 4096;

    let mut out = Vec::with_capacity(expected_python_frames);
    let mut current = start_frame;
    let mut seen = 0usize;
    let mut local_reader = LocalsReader::default();

    while !current.is_null() && seen < MAX_FRAMES && out.len() < expected_python_frames {
        seen += 1;

        let frame = match RemoteInterpreterFrame::read(
            &unwinder.core.handle,
            current,
            &unwinder.core.debug_offsets,
        ) {
            Ok(frame) => frame,
            Err(_) => break,
        };

        let (Ok(next), Ok(code_addr)) = (frame.previous(), frame.executable()) else {
            break;
        };

        match validate_frame(&frame, code_addr) {
            Ok(Ok(())) => {
                let locals = local_reader
                    .read_frame(
                        &unwinder.core.handle,
                        &unwinder.core.debug_offsets,
                        &frame,
                        current,
                        code_addr,
                        render_mode,
                    )
                    .unwrap_or_default();

                out.push(locals);
            }
            skipped => {
                // Nothing pushed: the sampling walk records no frame for a
                // skipped one either, so an entry here would shift every later
                // frame's locals onto its caller, and contextvars.Context.run
                // alone is enough to trigger that. A garbage owner still earns
                // the counter the sampling walk would have given it.
                if let Ok(Err(FrameSkipReason::GarbageOwner(_))) = skipped {
                    unwinder
                        .core
                        .record_sample_error(SampleErrorKind::FrameUnknownOwner);
                }
            }
        }

        current = next;
    }

    out
}

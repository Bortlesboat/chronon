//! Local-variable extraction for Python frames.

use crate::python::stack::frames::{validate_frame, FrameSkipReason};
use crate::stats::SampleErrorKind;
use crate::unwinder::RemoteUnwinderState;
use crate::ProcessMemory;
pub use chronon_python_engine::objects::locals::FrameVariables as FrameLocals;
use chronon_python_engine::objects::locals::LocalsReader;
use chronon_python_engine::objects::remote::RemoteInterpreterFrame;
use chronon_python_engine::{
    preview::StopReason, CaptureLimits, CaptureMemory, FrameAddr, LocalRenderMode,
};

/// Read locals for selected frames without failing the enclosing stack sample.
pub(crate) fn collect_thread_frame_locals<P: ProcessMemory>(
    state: &mut RemoteUnwinderState<P>,
    start_frame: FrameAddr,
    expected_python_frames: usize,
    render_mode: LocalRenderMode,
) -> Vec<FrameLocals> {
    // Walk at most 4096 live records. Skipped records do not consume the
    // requested Python-frame count, so locals stay aligned with sampled frames.
    const MAX_FRAMES: usize = 4096;

    let limits = if render_mode == LocalRenderMode::Verbose {
        CaptureLimits::VERBOSE_DUMP
    } else {
        CaptureLimits::NORMAL_DUMP
    };
    state.locals_budget.begin_frame(limits);
    let Some(bytes) = expected_python_frames.checked_mul(std::mem::size_of::<FrameLocals>()) else {
        return Vec::new();
    };
    if !state.locals_budget.reserve_storage(bytes) {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(expected_python_frames);
    let mut stopped = StopReason::ReadError;
    let mut current = start_frame;
    let mut seen = 0usize;
    let mut local_reader = LocalsReader::default();

    while !current.is_null() && seen < MAX_FRAMES && out.len() < expected_python_frames {
        seen += 1;
        state.locals_budget.begin_frame(limits);

        let frame = match RemoteInterpreterFrame::read(
            &CaptureMemory::new(&state.handle, &state.locals_budget),
            current,
            &state.debug_offsets,
        ) {
            Ok(frame) => frame,
            Err(_) => {
                stopped = state
                    .locals_budget
                    .stop_reason()
                    .unwrap_or(StopReason::ReadError);
                break;
            }
        };

        let (Ok(next), Ok(code_addr)) = (frame.previous(), frame.executable()) else {
            break;
        };

        match validate_frame(&frame, code_addr) {
            Ok(Ok(())) => {
                let locals = local_reader.read_frame(
                    &state.handle,
                    &state.debug_offsets,
                    &frame,
                    current,
                    render_mode,
                    &state.locals_budget,
                );

                out.push(locals);
            }
            skipped => {
                // Nothing pushed: the sampling walk records no frame for a
                // skipped one either, so an entry here would shift every later
                // frame's locals onto its caller, and contextvars.Context.run
                // alone is enough to trigger that. A garbage owner still earns
                // the counter the sampling walk would have given it.
                if let Ok(Err(FrameSkipReason::GarbageOwner(_))) = skipped {
                    state.record_sample_error(SampleErrorKind::FrameUnknownOwner);
                }
            }
        }

        current = next;
    }

    if seen >= MAX_FRAMES {
        stopped = StopReason::ScanLimit;
    }
    // Storage for every aligned result was admitted before the first frame read.
    out.resize_with(expected_python_frames, || FrameLocals::unavailable(stopped));
    state.locals_budget.end_frame();
    out
}

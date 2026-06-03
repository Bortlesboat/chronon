//! Local-variable extraction for Python frames.

use crate::python::stack::frames::{validate_frame, FrameValidation};
use crate::unwinder::{ControllerState, NativeState, RemoteUnwinder};
use crate::ProcessMemory;
use chronon_process::capture::ThreadCapture;
use chronon_python_engine::objects::remote::RemoteInterpreterFrame;
use chronon_python_engine::{read_frame_locals_with_mode, FrameAddr, LocalRenderMode};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameLocals {
    pub bindings: Vec<chronon_python_engine::LocalBinding>,
}

pub fn collect_thread_frame_locals<
    P: ProcessMemory,
    C: ThreadCapture,
    S: ControllerState,
    N: NativeState,
>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    start_frame: FrameAddr,
    expected_python_frames: usize,
    render_mode: LocalRenderMode,
) -> Vec<FrameLocals> {
    const MAX_FRAMES: usize = 4096;

    let mut out = Vec::with_capacity(expected_python_frames);
    let mut current = start_frame;
    let mut seen = 0usize;

    while !current.is_null() && seen < MAX_FRAMES && out.len() < expected_python_frames {
        seen += 1;

        let frame = match RemoteInterpreterFrame::read(
            &unwinder.handle,
            current,
            &unwinder.debug_offsets,
        ) {
            Ok(frame) => frame,
            Err(_) => break,
        };

        let next = frame.previous();
        let code_addr = frame.executable();

        match validate_frame(&frame, code_addr) {
            FrameValidation::Valid => {
                let bindings = read_frame_locals_with_mode(
                    &unwinder.handle,
                    &unwinder.debug_offsets,
                    current,
                    code_addr,
                    render_mode,
                )
                .unwrap_or_default();

                out.push(FrameLocals { bindings });
            }
            FrameValidation::NullCodeObject
            | FrameValidation::InterpreterOwned
            | FrameValidation::FrameObjectOwned
            | FrameValidation::GarbageOwner(_) => {
                // Preserve 1:1 ordering with non-synthetic Python frames in thread.stack
                // so dump formatting cannot misalign locals across frames.
                out.push(FrameLocals {
                    bindings: Vec::new(),
                });
            }
        }

        current = next;
    }

    out
}

//! Local-variable extraction for Python frames.

use crate::python::stack::frames::{validate_frame, FrameValidation};
use crate::unwinder::{ControllerState, NativeState, RemoteUnwinder};
use crate::ProcessMemory;
use chronon_process::capture::ThreadCapture;
use chronon_python_engine::objects::locals::{FrameBindings, LocalsReader};
use chronon_python_engine::objects::remote::RemoteInterpreterFrame;
use chronon_python_engine::{FrameAddr, LocalRenderMode};

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FrameLocals {
    is_globals_namespace: bool,
    truncated: bool,
    pub bindings: Vec<chronon_python_engine::LocalBinding>,
}

impl FrameLocals {
    fn empty() -> Self {
        Self {
            is_globals_namespace: false,
            truncated: false,
            bindings: Vec::new(),
        }
    }

    #[must_use]
    pub const fn is_globals_namespace(&self) -> bool {
        self.is_globals_namespace
    }

    /// Whether some bindings were dropped because the namespace mapping was
    /// larger than the per-frame cap.
    #[must_use]
    pub const fn truncated(&self) -> bool {
        self.truncated
    }
}

impl From<FrameBindings> for FrameLocals {
    fn from(bindings: FrameBindings) -> Self {
        Self {
            is_globals_namespace: bindings.is_globals_namespace(),
            truncated: bindings.truncated(),
            bindings: bindings.bindings,
        }
    }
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
            Ok(FrameValidation::Valid) => {
                let locals = local_reader
                    .read_frame(
                        &unwinder.core.handle,
                        &unwinder.core.debug_offsets,
                        &frame,
                        current,
                        code_addr,
                        render_mode,
                    )
                    .map_or_else(|_| FrameLocals::empty(), FrameLocals::from);

                out.push(locals);
            }
            Ok(_) | Err(_) => {
                // Preserve 1:1 ordering with non-synthetic Python frames in thread.stack
                // so dump formatting cannot misalign locals across frames.
                out.push(FrameLocals::empty());
            }
        }

        current = next;
    }

    out
}

//! Tracks frozen importlib calls and emits synthetic import frames.

use crate::cache::FrameWalkBuffer;
use crate::unwinder::RemoteUnwinder;
use crate::ProcessMemory;
use chronon_process::capture::ThreadCapture;
use chronon_process::RemoteAddress;
use chronon_python_engine::objects::read_py_unicode_raw;
use chronon_python_engine::FrameInfo;

const MAX_IMPORT_NAME_LEN: usize = 256;
const FROZEN_IMPORTLIB_BOOTSTRAP: &str = "<frozen importlib._bootstrap>";
const FIND_AND_LOAD_UNLOCKED: &str = "_find_and_load_unlocked";

#[inline]
pub(super) fn is_find_and_load_unlocked(frame: &FrameInfo) -> bool {
    frame.is_func(FIND_AND_LOAD_UNLOCKED) && frame.is_file(FROZEN_IMPORTLIB_BOOTSTRAP)
}

#[inline]
pub(super) fn is_in_frozen_importlib_bootstrap(frame: &FrameInfo) -> bool {
    frame.is_file(FROZEN_IMPORTLIB_BOOTSTRAP)
}

/// Tracks one importlib region while a frame chain is walked leaf-to-base.
///
/// `_find_and_load_unlocked` supplies the pending name in argument zero. The
/// marker is emitted when the walk leaves frozen bootstrap code or reaches the
/// next load. Name reads are bounded and best effort.
pub(super) struct ImportTracker {
    enabled: bool,
    pub(super) pending_name: Option<String>,
}

impl ImportTracker {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            pending_name: None,
        }
    }

    pub(super) fn observe<P: ProcessMemory, C: ThreadCapture, S>(
        &mut self,
        unwinder: &RemoteUnwinder<P, C, S>,
        frame: &FrameInfo,
        localsplus0: RemoteAddress,
        buffer: &mut FrameWalkBuffer,
    ) {
        if !self.enabled {
            return;
        }

        if is_find_and_load_unlocked(frame) {
            self.flush(buffer);
            if !localsplus0.is_null() {
                if let Ok(name) = read_py_unicode_raw(
                    &unwinder.core.handle,
                    &unwinder.core.debug_offsets,
                    localsplus0,
                    MAX_IMPORT_NAME_LEN,
                ) {
                    self.pending_name = Some(name);
                }
            }
        } else if !is_in_frozen_importlib_bootstrap(frame) {
            self.flush(buffer);
        }
    }

    pub(super) fn flush(&mut self, buffer: &mut FrameWalkBuffer) {
        if !self.enabled {
            return;
        }
        if let Some(name) = self.pending_name.take() {
            let frame = FrameInfo::synthetic(&format!("<import {name}>"));
            buffer.push_synthetic(frame);
        }
    }

    pub(super) fn reset(&mut self) {
        self.pending_name = None;
    }
}

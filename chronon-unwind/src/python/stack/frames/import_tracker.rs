use crate::unwinder::RemoteUnwinder;
use crate::ProcessMemory;
use chronon_process::capture::ThreadCapture;
use chronon_process::RemoteAddress;
use chronon_python_engine::objects::read_py_unicode_raw;
use chronon_python_engine::{FrameAddr, FrameInfo};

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
        max_addrs: usize,
        frame_info: &mut Vec<FrameInfo>,
        frame_addrs: &mut Vec<FrameAddr>,
    ) {
        if !self.enabled {
            return;
        }

        if is_find_and_load_unlocked(frame) {
            self.flush(max_addrs, frame_info, frame_addrs);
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
            self.flush(max_addrs, frame_info, frame_addrs);
        }
    }

    pub(super) fn flush(
        &mut self,
        max_addrs: usize,
        frame_info: &mut Vec<FrameInfo>,
        frame_addrs: &mut Vec<FrameAddr>,
    ) {
        if !self.enabled {
            return;
        }
        if let Some(name) = self.pending_name.take() {
            frame_info.push(FrameInfo::synthetic(&format!("<import {name}>")));
            if frame_addrs.len() < max_addrs {
                frame_addrs.push(FrameAddr::NULL);
            }
        }
    }

    pub(super) fn reset(&mut self) {
        self.pending_name = None;
    }
}

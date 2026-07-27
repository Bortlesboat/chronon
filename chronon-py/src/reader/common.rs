use crate::error::ProfileError;
use chronon_formats::collectors::binary_format::ProfileReader;
use chronon_formats::collectors::CaptureMetadata;
use pyo3::exceptions::{PyIndexError, PyOverflowError};
use pyo3::prelude::*;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

/// Tri-state for lazily computed opcode presence.
const OPCODE_UNKNOWN: u8 = 0;
const OPCODE_YES: u8 = 1;
const OPCODE_NO: u8 = 2;

pub(super) struct SharedProfileData {
    pub(super) reader: ProfileReader,
    pub(super) python_version: (u8, u8, u8),
    pub(super) start_timestamp_us: u64,
    pub(super) sample_interval_us: Option<NonZeroU64>,
    pub(super) sample_count: u64,
    pub(super) capture_metadata: Option<CaptureMetadata>,
    has_opcodes: AtomicU8,
}

impl SharedProfileData {
    /// Check if any frame in the profile has opcode data. Computed lazily on
    /// first access and cached for subsequent calls.
    pub(super) fn has_opcodes(&self) -> bool {
        let state = self.has_opcodes.load(Ordering::Acquire);
        if state != OPCODE_UNKNOWN {
            return state == OPCODE_YES;
        }
        let result = self
            .reader
            .frames()
            .iter()
            .any(|f| f.position.opcode.is_some());
        self.has_opcodes.store(
            if result { OPCODE_YES } else { OPCODE_NO },
            Ordering::Release,
        );
        result
    }
}

#[inline]
pub(super) fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

#[inline]
pub(super) fn normalize_index(index: isize, len: usize) -> PyResult<usize> {
    if len == 0 {
        return Err(PyIndexError::new_err("index out of range"));
    }

    let len_isize = isize::try_from(len)
        .map_err(|_| PyOverflowError::new_err("sequence length exceeds Python index range"))?;
    let normalized = if index < 0 { len_isize + index } else { index };
    if normalized < 0 || normalized >= len_isize {
        return Err(PyIndexError::new_err("index out of range"));
    }
    usize::try_from(normalized).map_err(|_| PyIndexError::new_err("index out of range"))
}

pub(super) fn open_shared_profile(path: PathBuf) -> Result<Arc<SharedProfileData>, ProfileError> {
    let reader = ProfileReader::open(path)?;

    Ok(Arc::new(SharedProfileData {
        python_version: reader.python_version(),
        start_timestamp_us: reader.start_timestamp(),
        sample_interval_us: reader.sample_interval(),
        sample_count: u64::from(reader.sample_count()),
        capture_metadata: reader.capture_metadata().cloned(),
        has_opcodes: AtomicU8::new(OPCODE_UNKNOWN),
        reader,
    }))
}

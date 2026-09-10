//! Shared storage and indexing helpers for Python profile objects.

use crate::error::ProfileError;
use chronon_formats::collectors::binary_format::ProfileReader;
use pyo3::exceptions::{PyIndexError, PyOverflowError};
use pyo3::prelude::*;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

/// Reader state shared by every Python object derived from one profile.
pub(super) struct SharedProfileData {
    pub(super) reader: ProfileReader,
    has_opcodes: OnceLock<bool>,
}

impl SharedProfileData {
    /// Check if any frame in the profile has opcode data. Computed lazily on
    /// first access and cached for subsequent calls.
    pub(super) fn has_opcodes(&self) -> bool {
        *self.has_opcodes.get_or_init(|| {
            self.reader
                .frames()
                .iter()
                .any(|f| f.position.opcode.is_some())
        })
    }
}

#[inline]
pub(super) fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

#[inline]
/// Normalize a Python index and reject values outside the sequence.
pub(super) fn normalize_index(index: isize, len: usize) -> PyResult<usize> {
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
        has_opcodes: OnceLock::new(),
        reader,
    }))
}

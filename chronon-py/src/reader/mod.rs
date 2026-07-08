//! Python bindings for reading Chronon binary profiles (`.chronon` or `.bin`),
//! iterating samples, and deriving views such as collapsed stacks and
//! heatmap payloads.

use pyo3::exceptions::{PyOverflowError, PyValueError};
use pyo3::prelude::*;
use std::path::PathBuf;
use std::sync::Arc;

use crate::error::binary_err_to_py;

mod common;
use common::{open_shared_profile, SharedProfileData};

mod types;
pub use types::{
    CollapsedStack, Frame, FrameIter, HeatmapData, LineOpcodeStat, OpcodePosition, RuntimeStats,
    Sample, SampleIter,
};

fn make_sample_iter(shared: Arc<SharedProfileData>) -> PyResult<SampleIter> {
    Ok(SampleIter {
        stream: shared.reader.samples().map_err(binary_err_to_py)?,
        shared,
        yielded: 0,
    })
}

mod heatmap;
use heatmap::compute_heatmap_payload;

#[pyclass(module = "chronon.types", frozen)]
/// Opened Chronon binary profile.
pub struct Profile {
    shared: Arc<SharedProfileData>,
}

#[pymethods]
impl Profile {
    #[getter]
    fn python_version(&self) -> (u8, u8, u8) {
        self.shared.python_version
    }

    #[getter]
    fn start_timestamp_us(&self) -> u64 {
        self.shared.start_timestamp_us
    }

    #[getter]
    fn sample_interval_us(&self) -> Option<u64> {
        self.shared
            .sample_interval_us
            .map(std::num::NonZeroU64::get)
    }

    #[getter]
    fn sample_count(&self) -> u64 {
        self.shared.sample_count
    }

    fn __iter__(&self) -> PyResult<SampleIter> {
        make_sample_iter(Arc::clone(&self.shared))
    }

    fn has_opcodes(&self) -> bool {
        self.shared.has_opcodes()
    }

    #[pyo3(signature = (source_file, anchor_source_file=None, thread_id=None))]
    fn _heatmap_data(
        &self,
        py: Python<'_>,
        source_file: &str,
        anchor_source_file: Option<&str>,
        thread_id: Option<u64>,
    ) -> PyResult<HeatmapData> {
        if thread_id.is_some() && anchor_source_file.is_none() {
            return Err(PyValueError::new_err(
                "thread_id requires anchor_source_file",
            ));
        }
        let shared = Arc::clone(&self.shared);
        let source_file = source_file.to_owned();
        let anchor_source_file = anchor_source_file.map(ToOwned::to_owned);
        py.detach(move || {
            compute_heatmap_payload(
                &shared,
                &source_file,
                anchor_source_file.as_deref(),
                thread_id,
            )
        })
    }

    fn __len__(&self) -> PyResult<usize> {
        usize::try_from(self.shared.sample_count)
            .map_err(|_| PyOverflowError::new_err("profile sample count exceeds platform usize"))
    }

    fn __repr__(&self) -> String {
        format!(
            "Profile(python={}.{}.{}, samples={}, interval={})",
            self.shared.python_version.0,
            self.shared.python_version.1,
            self.shared.python_version.2,
            self.shared.sample_count,
            self.shared
                .sample_interval_us
                .map_or_else(|| "unspecified".to_string(), |value| format!("{value}us"))
        )
    }
}

#[pyfunction]
/// Open a Chronon binary profile (`.chronon` or `.bin`) for analysis.
pub fn read_profile(py: Python<'_>, path: PathBuf) -> PyResult<Profile> {
    py.detach(move || {
        let shared = open_shared_profile(path)?;
        Ok(Profile { shared })
    })
}

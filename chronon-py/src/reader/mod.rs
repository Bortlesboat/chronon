//! Python bindings for reading Chronon binary profiles (`.chronon` or `.bin`),
//! iterating samples, and deriving views such as collapsed stacks and
//! heatmap payloads.

use pyo3::exceptions::{PyOverflowError, PyValueError};
use pyo3::prelude::*;
use std::path::PathBuf;
use std::sync::Arc;

use crate::error::ProfileError;

mod common;
use common::{open_shared_profile, SharedProfileData};

mod types;
pub use types::{
    CollapsedStack, Frame, FrameIter, HeatmapData, LineOpcodeStat, OpcodePosition, RuntimeStats,
    Sample, SampleIter,
};

fn labels_to_dict<'py>(
    py: Python<'py>,
    labels: &std::collections::BTreeMap<String, String>,
) -> PyResult<pyo3::Bound<'py, pyo3::types::PyDict>> {
    use pyo3::types::IntoPyDict;
    labels
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .into_py_dict(py)
}

fn make_sample_iter(shared: Arc<SharedProfileData>) -> Result<SampleIter, ProfileError> {
    Ok(SampleIter {
        stream: shared.reader.samples()?,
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

impl Profile {
    fn first_process(&self) -> Option<&chronon_formats::collectors::ProcessCaptureInfo> {
        self.shared
            .reader
            .capture_metadata()
            .and_then(|metadata| metadata.processes.first())
    }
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

    /// Version of Chronon that captured the profile, when recorded.
    #[getter]
    fn profiler_version(&self) -> Option<String> {
        self.shared
            .reader
            .capture_metadata()
            .and_then(|metadata| metadata.profiler_version.clone())
    }

    /// Labels of the first recorded process as a dict, empty when none were set.
    ///
    /// Labels are stored per-process; for a merged profile with several
    /// processes, read `processes` to see each one's labels.
    #[getter]
    fn labels(&self, py: Python<'_>) -> PyResult<Py<pyo3::types::PyDict>> {
        let labels = match self.first_process() {
            Some(process) => labels_to_dict(py, &process.labels)?,
            None => pyo3::types::PyDict::new(py),
        };
        Ok(labels.unbind())
    }

    /// The capture host of the first recorded process, when available.
    #[getter]
    fn host(&self) -> Option<&str> {
        self.first_process()
            .and_then(|process| process.host.as_deref())
    }

    /// The capture user of the first recorded process, when available.
    #[getter]
    fn user(&self) -> Option<&str> {
        self.first_process()
            .and_then(|process| process.user.as_deref())
    }

    /// The command line of the first recorded process, when available.
    #[getter]
    fn command_line(&self) -> Option<&str> {
        self.first_process()
            .and_then(|process| process.command_line.as_deref())
    }

    /// Per-process capture context as a list of dicts.
    #[getter]
    fn processes(&self, py: Python<'_>) -> PyResult<Py<pyo3::types::PyList>> {
        let list = pyo3::types::PyList::empty(py);
        if let Some(metadata) = self.shared.reader.capture_metadata() {
            for process in &metadata.processes {
                let dict = pyo3::types::PyDict::new(py);
                dict.set_item("pid", process.pid)?;
                dict.set_item("host", process.host.as_deref())?;
                dict.set_item("user", process.user.as_deref())?;
                dict.set_item("command_line", process.command_line.as_deref())?;
                dict.set_item("name", process.name.as_deref())?;
                dict.set_item("labels", labels_to_dict(py, &process.labels)?)?;
                list.append(dict)?;
            }
        }
        Ok(list.unbind())
    }

    fn __iter__(&self) -> Result<SampleIter, ProfileError> {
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

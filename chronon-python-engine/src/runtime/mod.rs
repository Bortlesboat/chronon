//! Python runtime discovery, version probing, and dispatch helpers.

pub mod search;
pub mod version;
pub mod version_probe;

pub use search::get_py_runtime_address;
pub use version::PythonRuntime;
pub use version_probe::{
    detect_live_python_version, detect_python_version_from_executable, DetectedPythonVersion,
    VersionSource,
};

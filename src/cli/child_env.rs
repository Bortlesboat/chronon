//! Environment variables a parent profiler passes to its internal child
//! profilers, with the encoding of values that do not travel through argv.

use crate::pyroscope::{PyroscopeConfigError, PyroscopeHeader};

pub(crate) const INTERNAL_SUBPROCESS_PROFILER_ENV: &str = "CHRONON_SUBPROCESS_PROFILER";
pub(crate) const SUBPROCESS_CONTROL_DIR_ENV: &str = "CHRONON_SUBPROCESS_CONTROL_DIR";
/// Set when the child profiler's stdin is its target's memory file.
#[cfg(target_os = "linux")]
pub(crate) const TARGET_MEMORY_ON_STDIN_ENV: &str = "CHRONON_TARGET_MEMORY_ON_STDIN";
pub(crate) const MERGE_BUNDLE_DIR_ENV: &str = "CHRONON_MERGE_BUNDLE_DIR";
pub(crate) const PYROSCOPE_BASIC_AUTH_ENV: &str = "CHRONON_PYROSCOPE_BASIC_AUTH";
pub(crate) const PYROSCOPE_BEARER_TOKEN_ENV: &str = "CHRONON_PYROSCOPE_BEARER_TOKEN";
pub(crate) const PYROSCOPE_HEADERS_ENV: &str = "CHRONON_INTERNAL_PYROSCOPE_HEADERS";

/// Failure to decode the [`PYROSCOPE_HEADERS_ENV`] value.
#[derive(Debug)]
pub(crate) enum ForwardedHeadersError {
    Decode(serde_json::Error),
    Invalid(PyroscopeConfigError),
}

/// Encode Pyroscope headers as the [`PYROSCOPE_HEADERS_ENV`] value.
pub(crate) fn encode_pyroscope_headers(headers: &[PyroscopeHeader]) -> serde_json::Result<String> {
    let headers = headers
        .iter()
        .map(|header| (header.name(), header.value()))
        .collect::<Vec<_>>();
    serde_json::to_string(&headers)
}

/// Decode a [`PYROSCOPE_HEADERS_ENV`] value written by [`encode_pyroscope_headers`].
pub(crate) fn decode_pyroscope_headers(
    value: &str,
) -> Result<Vec<PyroscopeHeader>, ForwardedHeadersError> {
    serde_json::from_str::<Vec<(String, String)>>(value)
        .map_err(ForwardedHeadersError::Decode)?
        .into_iter()
        .map(|(name, value)| {
            PyroscopeHeader::new(name, value).map_err(ForwardedHeadersError::Invalid)
        })
        .collect()
}

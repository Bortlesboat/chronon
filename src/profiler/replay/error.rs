//! Typed failures from replay mechanics and workflows.

#[derive(Debug, thiserror::Error)]
/// Failure while decoding records or sending them to a replay collector.
pub enum ReplayError {
    #[error("failed to read replay record: {0}")]
    Profile(#[source] chronon_formats::collectors::binary_format::Error),
    #[error("replay collector failed: {0}")]
    Collector(#[source] std::io::Error),
    #[error("ran out of synthetic process IDs for merged replay")]
    SyntheticProcessIdsExhausted,
}

impl From<chronon_formats::collectors::binary_format::Error> for ReplayError {
    fn from(error: chronon_formats::collectors::binary_format::Error) -> Self {
        Self::Profile(error)
    }
}

impl From<std::io::Error> for ReplayError {
    fn from(error: std::io::Error) -> Self {
        Self::Collector(error)
    }
}

impl From<chronon_formats::collectors::PreparedReplayError> for ReplayError {
    /// Report the collector's own error, as `Collector` methods return it.
    fn from(error: chronon_formats::collectors::PreparedReplayError) -> Self {
        Self::Collector(error.into())
    }
}

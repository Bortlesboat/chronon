//! Replay of one binary profile into another output format.

use std::path::Path;

use chronon_formats::collectors::binary_format::{Error as BinaryProfileError, ProfileReader};
use chronon_formats::collectors::Collector;

use crate::profiler::collector::{self, CollectorOptions, OutputFormat};

use super::{
    validate_replay_output_path, FrameTable, FrameTableBuilder, IdentityReplayPolicy, ReplayDriver,
    ReplayError, ReplayOutputError, REPLAY_PREPARED_BATCH_LIMIT,
};

#[derive(Debug, thiserror::Error)]
/// Failure while opening, preparing, or replaying one profile.
pub(crate) enum SingleReplayError {
    #[error("could not open replay input: {0}")]
    Open(#[source] BinaryProfileError),
    #[error(transparent)]
    Output(#[from] ReplayOutputError),
    #[error("could not create replay collector: {0}")]
    Collector(#[source] std::io::Error),
    #[error("could not read replay frame table: {0}")]
    FrameTable(#[source] BinaryProfileError),
    #[error(transparent)]
    Replay(#[from] ReplayError),
}

/// Open input profile retained across validation and replay setup.
pub(crate) struct SingleReplay {
    reader: ProfileReader,
}

/// Output collector and shared frame table ready for record replay.
pub(crate) struct PreparedSingleReplay {
    collector: Box<dyn Collector>,
    frame_table: FrameTable,
}

impl SingleReplay {
    pub(crate) fn open(input: &str) -> Result<Self, SingleReplayError> {
        ProfileReader::open(input)
            .map(|reader| Self { reader })
            .map_err(SingleReplayError::Open)
    }

    pub(crate) fn reader(&self) -> &ProfileReader {
        &self.reader
    }

    pub(crate) fn validate_output(input: &str, output: &str) -> Result<(), SingleReplayError> {
        validate_replay_output_path(Path::new(output), std::iter::once(Path::new(input)))?;
        Ok(())
    }

    /// Build the output collector and materialize the input frame table.
    pub(crate) fn prepare(
        &self,
        format: OutputFormat,
        output: &str,
        opcodes: bool,
        options: &CollectorOptions,
        warning: &mut impl FnMut(&str),
    ) -> Result<PreparedSingleReplay, SingleReplayError> {
        let python_version = self.reader.python_version().into();
        let opcode_plan = collector::plan_opcode_labels(format, python_version, opcodes);
        if let Some(message) = opcode_plan.warning.as_deref() {
            warning(message);
        }

        let mut collector = collector::build_replay_collector_with_options(
            format,
            output,
            self.reader.start_timestamp(),
            self.reader.sample_interval(),
            python_version,
            opcode_plan.labels,
            options,
        )
        .map_err(SingleReplayError::Collector)?;
        if let Some(metadata) = self.reader.capture_metadata() {
            collector.set_capture_metadata(metadata);
        }

        let frame_table = FrameTableBuilder::default()
            .build(&self.reader)
            .map_err(SingleReplayError::FrameTable)?;
        Ok(PreparedSingleReplay {
            collector,
            frame_table,
        })
    }

    /// Decode all samples and return the collector for finalization.
    pub(crate) fn replay(
        &self,
        mut prepared: PreparedSingleReplay,
        progress: &mut impl FnMut(u64),
    ) -> Result<Box<dyn Collector>, SingleReplayError> {
        let mut cursor = self.reader.replay_records().map_err(ReplayError::from)?;
        let mut policy = IdentityReplayPolicy;
        let mut driver = ReplayDriver::new(
            prepared.collector.as_mut(),
            Some(progress),
            REPLAY_PREPARED_BATCH_LIMIT,
        );
        let replay_result = driver.run(&mut cursor, &prepared.frame_table, &mut policy);
        driver.flush_progress();
        replay_result?;
        Ok(prepared.collector)
    }
}

//! Replay of one binary profile into another output format.

use std::path::Path;

use chronon_formats::collectors::binary_format::{Error as BinaryProfileError, ProfileReader};
use chronon_formats::collectors::{PprofProfileKind, PreparedReplay};

use crate::profiler::collector::{self, CollectorOptions, OutputFormat};

use super::{
    validate_replay_output_path, FrameTable, FrameTableBuilder, IdentityReplayPolicy, ReplayDriver,
    ReplayError, ReplayOutputError,
};

#[derive(Debug, thiserror::Error)]
/// Failure while opening, preparing, or replaying one profile.
pub enum SingleReplayError {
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
pub struct SingleReplay {
    reader: ProfileReader,
}

/// Prepared output replay and shared frame table ready for record replay.
pub struct PreparedSingleReplay {
    replay: PreparedReplay,
    frame_table: FrameTable,
}

impl SingleReplay {
    pub fn open(input: &str) -> Result<Self, SingleReplayError> {
        ProfileReader::open(input)
            .map(|reader| Self { reader })
            .map_err(SingleReplayError::Open)
    }

    pub fn reader(&self) -> &ProfileReader {
        &self.reader
    }

    pub fn validate_output(input: &str, output: &str) -> Result<(), SingleReplayError> {
        validate_replay_output_path(Path::new(output), std::iter::once(Path::new(input)))?;
        Ok(())
    }

    /// Build the output collector and materialize the input frame table.
    pub fn prepare(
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

        let mut replay = collector::build_prepared_replay(
            format,
            output,
            self.reader.start_timestamp(),
            self.reader.sample_interval(),
            python_version,
            opcode_plan.labels,
            options,
            PprofProfileKind::Wall,
        )
        .map_err(SingleReplayError::Collector)?;
        if let Some(metadata) = self.reader.capture_metadata() {
            replay.set_capture_metadata(metadata);
        }

        let frame_table = FrameTableBuilder::default()
            .build(&self.reader)
            .map_err(SingleReplayError::FrameTable)?;
        Ok(PreparedSingleReplay {
            replay,
            frame_table,
        })
    }

    /// Decode all samples and return the prepared replay for finalization.
    pub fn replay(
        &self,
        prepared: PreparedSingleReplay,
        progress: &mut impl FnMut(u64),
    ) -> Result<PreparedReplay, SingleReplayError> {
        let mut cursor = self.reader.replay_records().map_err(ReplayError::from)?;
        let mut policy = IdentityReplayPolicy;
        let mut driver = ReplayDriver::new(prepared.replay, Some(progress));
        let replay_result = driver.run(&mut cursor, &prepared.frame_table, &mut policy);
        let replay = driver.into_replay();
        replay_result?;
        Ok(replay)
    }
}

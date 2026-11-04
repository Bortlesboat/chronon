//! Binary collector for Chronon's binary sample format (`.chronon` or `.bin`).
//!
//! `--hide-importlib` and runtime filtering are applied at write time. The
//! binary frame record does not carry `is_python_runtime`, so the runtime filter
//! cannot be reapplied on replay. Applying it here keeps capture and replay
//! in agreement.

use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use chronon_model::{FrameList, ThreadStatus};

use super::binary_format::{
    Error as BinaryError, ProfileProcessId, ProfileWriter, Result as BinaryResult, WriteOptions,
};
use super::capture::CaptureMetadata;
use super::output_fs::TemporaryFileGuard;
use super::prepared_replay::ReplayStrategy;
use super::stacks::FrameFilters;
use super::thread_key::ThreadKey;

use super::{Collector, ReplaySampleInfo, SampleInterval, SampleRun};

mod stack_encoding;

use stack_encoding::StackEncoder;

/// Binary collector that writes stack samples to the binary format.
///
/// Samples stream to a temporary sidecar for the whole run; `finish` finalizes
/// that sidecar and renames it onto the destination, so a failed or dropped run
/// never leaves a file with an unpatched placeholder header at the destination
/// name.
pub struct BinaryCollector {
    writer: ProfileWriter<BufWriter<File>>,
    encoder: StackEncoder,
    filters: FrameFilters,
    guard: TemporaryFileGuard,
}

impl BinaryCollector {
    /// Create a new binary collector.
    ///
    /// # Errors
    /// Returns an I/O error if the output file cannot be created.
    pub fn new(
        output: impl AsRef<Path>,
        python_version: (u8, u8, u8),
        start_timestamp_us: u64,
        sample_interval_us: SampleInterval,
        compression: bool,
    ) -> std::io::Result<Self> {
        let write_options = if compression {
            WriteOptions::default()
        } else {
            WriteOptions::no_compression()
        };

        let (guard, file) = TemporaryFileGuard::create_file(output.as_ref(), "chronon.tmp")?;
        let mut writer = ProfileWriter::from_file(file, write_options)?;

        writer.set_python_version(python_version.0, python_version.1, python_version.2);
        writer.set_start_timestamp(start_timestamp_us);
        writer.set_sample_interval(sample_interval_us);

        Ok(Self {
            writer,
            encoder: StackEncoder::new(),
            filters: FrameFilters::default(),
            guard,
        })
    }

    super::frame_filter_builders!();

    /// Empty (or fully filtered) stacks are dropped to keep the spool free of
    /// zero-frame entries.
    fn write_run(
        &mut self,
        process_id: i32,
        thread_id: u64,
        run: SampleRun,
        frame_list: &FrameList,
    ) -> BinaryResult<()> {
        if run.count == 0 {
            return Ok(());
        }
        let status = ThreadStatus::from_bits_truncate(run.status.bits());
        let thread_id = chronon_model::NativeThreadId::try_from(thread_id)
            .map_err(|_| BinaryError::InvalidThreadId { value: thread_id })?;
        let process_id = ProfileProcessId::try_from(process_id)?;
        let owner = ThreadKey::from_profile_ids(thread_id, process_id);
        let frame_indices =
            self.encoder
                .encode(owner, frame_list, &mut self.writer, self.filters)?;

        if frame_indices.is_empty() {
            return Ok(());
        }

        self.writer.write_sample_raw(
            thread_id,
            process_id,
            run.first_timestamp_us,
            status,
            frame_indices,
        )?;
        for index in 1..run.count {
            self.writer.write_sample_raw(
                thread_id,
                process_id,
                run.timestamp_at(index),
                status,
                frame_indices,
            )?;
        }
        Ok(())
    }
}

impl ReplayStrategy for BinaryCollector {
    type State = ();
    type Stack = Box<[u32]>;
    type Batch = Vec<ReplaySampleInfo>;
    type Error = BinaryError;

    fn prepare_stack(
        &mut self,
        _state: &mut Self::State,
        frame_list: &FrameList,
    ) -> BinaryResult<Option<Self::Stack>> {
        self.encoder
            .prepare(frame_list, &mut self.writer, self.filters)
    }

    fn collect_stack(
        &mut self,
        _state: &mut Self::State,
        process_id: i32,
        thread_id: u64,
        _stack_id: super::PreparedStackId,
        frame_indices: &Self::Stack,
        samples: &Self::Batch,
    ) -> BinaryResult<()> {
        let thread_id = chronon_model::NativeThreadId::try_from(thread_id)
            .map_err(|_| BinaryError::InvalidThreadId { value: thread_id })?;
        let process_id = ProfileProcessId::try_from(process_id)?;
        for sample in samples {
            self.writer.write_sample_raw(
                thread_id,
                process_id,
                sample.timestamp_us,
                ThreadStatus::from_bits_truncate(sample.status.bits()),
                frame_indices,
            )?;
        }
        Ok(())
    }
}

impl Collector for BinaryCollector {
    fn set_sample_interval_ns(&mut self, interval: f64) {
        self.writer.set_sample_interval_ns(interval);
    }

    fn collect(
        &mut self,
        process_id: i32,
        thread_id: u64,
        timestamp_us: u64,
        frame_list: &FrameList,
        status: chronon_model::ThreadStatus,
    ) -> std::io::Result<()> {
        self.write_run(
            process_id,
            thread_id,
            SampleRun {
                first_timestamp_us: timestamp_us,
                last_timestamp_us: timestamp_us,
                count: 1,
                status,
            },
            frame_list,
        )?;
        Ok(())
    }

    fn collect_run(
        &mut self,
        process_id: i32,
        thread_id: u64,
        run: SampleRun,
        frame_list: &FrameList,
    ) -> std::io::Result<()> {
        self.write_run(process_id, thread_id, run, frame_list)?;
        Ok(())
    }

    fn snapshot(&mut self, output: &str) -> std::io::Result<()> {
        let (guard, file) = TemporaryFileGuard::create_file(Path::new(output), "chronon.snap.tmp")?;
        self.writer.snapshot_to_file(file)?;
        guard.persist()
    }

    fn set_capture_metadata(&mut self, metadata: &CaptureMetadata) {
        self.writer.set_capture_metadata(metadata.clone());
    }

    fn set_thread_name(&mut self, pid: i32, tid: u64, name: &str) -> std::io::Result<()> {
        self.writer.set_thread_name(pid, tid, name);
        Ok(())
    }

    fn finish(self: Box<Self>) -> std::io::Result<()> {
        let Self { writer, guard, .. } = *self;
        writer.finish()?;
        guard.persist()
    }

    fn sample_count(&self) -> u64 {
        u64::from(self.writer.sample_count())
    }
}

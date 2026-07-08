use std::path::Path;

use chronon_formats::collectors::{BinaryCollector, Collector};

use super::error::map_sample_error;
use super::{Error, Result, Sampler};

/// Records samples from an attached sampler into a binary profile.
pub struct Recorder {
    sampler: Sampler,
    collector: BinaryCollector,
}

impl Recorder {
    /// Combine an attached sampler with its output collector.
    #[must_use]
    pub fn new(sampler: Sampler, collector: BinaryCollector) -> Self {
        Self { sampler, collector }
    }

    /// Collect one sampling tick.
    pub fn sample_once(&mut self, timestamp_us: u64) -> Result<()> {
        let pid = self.sampler.pid;
        let collector = &mut self.collector;
        let mut profile_error = None;
        let sample_result = self.sampler.unwinder.for_each_thread_sample(|sample| {
            if let Err(error) = collector.record_sample(
                pid,
                sample.thread_id.as_u64(),
                timestamp_us,
                sample.frames,
                sample.status,
            ) {
                profile_error = Some(error);
                return Err(chronon_unwind::Error::CallbackAborted);
            }
            Ok(())
        });
        if let Some(error) = profile_error {
            return Err(Error::Profile(error));
        }
        sample_result.map_err(map_sample_error)
    }

    /// Write a point-in-time snapshot while recording continues.
    pub fn snapshot(&mut self, output: &Path) -> std::io::Result<()> {
        self.collector.snapshot_path(output)
    }

    /// Finalize the profile and return its per-thread sample count.
    pub fn finish(self) -> std::io::Result<u64> {
        let sample_count = self.collector.sample_count();
        Box::new(self.collector).finish("")?;
        Ok(sample_count)
    }
}

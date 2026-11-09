//! Collector for Speedscope JSON output.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use rustc_hash::FxHashMap;

use chronon_model::{FrameList, FrameRef};

use super::capture::{write_capture_metadata_json, CaptureMetadata, ProcessNames};
use super::frame_intern::{FrameInternTable, FrameMetadata, PythonFramePolicy};
use super::json::{write_display_array, write_elements, write_escaped_json, Separator};
use super::output_fs::{remove_file_quiet, write_atomic};
use super::prepared_replay::ReplayStrategy;
use super::spool::{read_u32, read_u64_opt};
use super::spool::{SpoolDir, SpoolRecord, ThreadSpool, IO_BUF_CAPACITY};
use super::thread_key::ThreadKey;
use super::FrameFilters;
use super::{Collector, OpcodeLabels, ReplaySampleInfo, SampleRun};
const THREAD_SPOOL_MAGIC: &[u8] = b"CHSSTSPL2";

type SpeedscopeFrame = FrameMetadata<()>;

#[derive(Default)]
/// One root-first stack run and its total duration in microseconds.
struct RunRecord {
    weight_us: u64,
    stack: Vec<u32>,
}

impl SpoolRecord for RunRecord {
    const MAGIC: &'static [u8] = THREAD_SPOOL_MAGIC;
    const INVALID_MAGIC: &'static str = "invalid speedscope thread spool header";

    fn write_to<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        writer.write_all(&self.weight_us.to_le_bytes())?;
        let depth = u32::try_from(self.stack.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "SpeedScope stack depth exceeds u32",
            )
        })?;
        writer.write_all(&depth.to_le_bytes())?;
        for &frame_idx in &self.stack {
            writer.write_all(&frame_idx.to_le_bytes())?;
        }
        Ok(())
    }

    fn read_from<R: Read>(reader: &mut R, record: &mut Self) -> io::Result<bool> {
        let Some(weight_us) = read_u64_opt(reader, "truncated spool record (u64)")? else {
            return Ok(false);
        };
        let depth = read_u32(reader)? as usize;
        record.weight_us = weight_us;
        record.stack.clear();
        record.stack.reserve(depth);
        for _ in 0..depth {
            record.stack.push(read_u32(reader)?);
        }
        Ok(true)
    }
}

/// Spool and accumulated duration for one process and thread pair.
struct ProfileData {
    name: String,
    spool: ThreadSpool<RunRecord>,
    end_value_us: u64,
}

impl ProfileData {
    fn create(spool_dir: &SpoolDir, process_id: i32, thread_id: u64) -> io::Result<Self> {
        let key = ThreadKey::new(process_id, thread_id);
        Ok(Self {
            name: format!("PID {process_id} / Thread-{thread_id}"),
            spool: spool_dir.create_spool(format!("{key}.runs"))?,
            end_value_us: 0,
        })
    }

    #[inline]
    fn push_samples(
        &mut self,
        sample_interval_us: u64,
        count: u64,
        frames: &[u32],
    ) -> io::Result<()> {
        let weight_us = sample_interval_us.saturating_mul(count);
        self.end_value_us = self.end_value_us.saturating_add(weight_us);

        if self.spool.coalesce_pending_with(|pending| {
            if pending.stack == frames {
                pending.weight_us = pending.weight_us.saturating_add(weight_us);
                true
            } else {
                false
            }
        })? {
            return Ok(());
        }

        self.spool.replace_pending_with(|previous| {
            let mut record = previous.unwrap_or_default();
            record.weight_us = weight_us;
            record.stack.clear();
            record.stack.extend_from_slice(frames);
            record
        })?;
        Ok(())
    }
}

/// Collector that writes Speedscope JSON output.
///
/// Invariant: snapshot/finalize must serialize from spool-backed passes and
/// must not assemble the full profile JSON or a profile's full run history in
/// memory.
pub struct SpeedscopeCollector {
    output_path: PathBuf,

    frames: FrameInternTable<()>,
    profiles: FxHashMap<ThreadKey, ProfileData>,
    spool_dir: SpoolDir,

    sample_interval_us: u64,
    weight_scale: f64,
    sample_count: u64,
    sample_buf: Vec<u32>,
    filters: FrameFilters,
    preprocessor: super::stacks::FramePreprocessor,
    opcode_labels: Option<OpcodeLabels>,
    full_filenames: bool,
    capture_metadata: CaptureMetadata,
    process_names: ProcessNames,
}

impl SpeedscopeCollector {
    /// Create a new Speedscope collector.
    ///
    /// # Errors
    /// Returns an I/O error if the spool output file cannot be created.
    pub fn new(output: &str, sample_interval_us: super::SampleInterval) -> io::Result<Self> {
        let output_path = PathBuf::from(output);
        let spool_dir = SpoolDir::create(&output_path)?;

        Ok(Self {
            output_path,
            spool_dir,
            // Speedscope omits synthetic filenames and retains basename
            // offsets so `full_filenames` remains a rendering-time choice.
            frames: FrameInternTable::new(
                (),
                (),
                PythonFramePolicy {
                    drop_synthetic_file: true,
                },
            ),
            profiles: FxHashMap::default(),
            sample_interval_us: super::effective_sample_interval_us(sample_interval_us),
            weight_scale: 1.0,
            sample_count: 0,
            sample_buf: Vec::with_capacity(64),
            filters: FrameFilters::default(),
            preprocessor: super::stacks::FramePreprocessor::default(),
            opcode_labels: None,
            full_filenames: false,
            capture_metadata: CaptureMetadata::default(),
            process_names: ProcessNames::default(),
        })
    }

    super::frame_filter_builders!(opcodes);

    /// Show full file paths instead of basenames.
    #[must_use]
    pub fn with_full_filenames(mut self, full_filenames: bool) -> Self {
        self.full_filenames = full_filenames;
        self
    }

    fn get_or_create_profile<'a>(
        profiles: &'a mut FxHashMap<ThreadKey, ProfileData>,
        spool_dir: &SpoolDir,
        process_names: &ProcessNames,
        process_id: i32,
        thread_id: u64,
    ) -> io::Result<&'a mut ProfileData> {
        let key = ThreadKey::new(process_id, thread_id);
        match profiles.entry(key) {
            std::collections::hash_map::Entry::Occupied(entry) => Ok(entry.into_mut()),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let mut profile = ProfileData::create(spool_dir, process_id, thread_id)?;
                if let Some(name) = process_names.get(process_id) {
                    profile.name = format!("{name} ({process_id}) / Thread-{thread_id}");
                }
                Ok(entry.insert(profile))
            }
        }
    }

    #[inline]
    fn flush_pending_runs(&mut self) -> io::Result<()> {
        for profile in self.profiles.values_mut() {
            profile.spool.flush()?;
        }
        Ok(())
    }

    /// Process frames into the sample buffer.
    #[inline]
    fn process_frames<'a>(&mut self, frames: impl Iterator<Item = FrameRef<'a>>) -> io::Result<()> {
        self.sample_buf.clear();
        let (lower_bound, _) = frames.size_hint();
        self.sample_buf.reserve(lower_bound);

        for frame_ref in frames {
            if self.preprocessor.skip_frame(self.filters, &frame_ref) {
                continue;
            }
            let idx = self.frames.intern_ref(frame_ref)?;
            self.sample_buf.push(idx);
        }

        Ok(())
    }

    fn process_frame_list(&mut self, frame_list: &FrameList) -> io::Result<()> {
        match self.opcode_labels.clone() {
            Some(labels) => self
                .process_frames(labels.expand_flamegraph(frame_list.iter_all_flamegraph_order())),
            None => self.process_frames(frame_list.iter_all_flamegraph_order()),
        }
    }

    fn record_interned_stack(
        &mut self,
        process_id: i32,
        thread_id: u64,
        frames: &[u32],
        count: u64,
    ) -> io::Result<()> {
        let profile = Self::get_or_create_profile(
            &mut self.profiles,
            &self.spool_dir,
            &self.process_names,
            process_id,
            thread_id,
        )?;
        profile.push_samples(self.sample_interval_us, count, frames)?;
        self.sample_count = self.sample_count.saturating_add(count);
        Ok(())
    }

    fn record_frame_list_samples(
        &mut self,
        process_id: i32,
        thread_id: u64,
        count: u64,
        frame_list: &FrameList,
    ) -> io::Result<()> {
        if count == 0 || frame_list.is_empty() {
            return Ok(());
        }

        self.process_frame_list(frame_list)?;
        if self.sample_buf.is_empty() {
            return Ok(());
        }

        let sample_buf = std::mem::take(&mut self.sample_buf);
        let result = self.record_interned_stack(process_id, thread_id, &sample_buf, count);
        self.sample_buf = sample_buf;
        result
    }

    fn write_frames_json(
        frames: &[SpeedscopeFrame],
        full_filenames: bool,
        writer: &mut impl Write,
    ) -> io::Result<()> {
        write!(writer, r#""shared":{{"frames":["#)?;
        write_elements(writer, frames, |writer, frame| {
            write!(writer, r#"{{"name":""#)?;
            write_escaped_json(writer, &frame.name)?;
            write!(writer, r#"""#)?;
            if let Some(ref file) = frame.file {
                let display = if full_filenames {
                    file.as_ref()
                } else {
                    &file[frame.file_basename_start..]
                };
                write!(writer, r#","file":""#)?;
                write_escaped_json(writer, display)?;
                write!(writer, r#"""#)?;
            }
            if let Some(ref module) = frame.module {
                let display = if full_filenames {
                    module.as_ref()
                } else {
                    &module[frame.module_basename_start..]
                };
                write!(writer, r#","module":""#)?;
                write_escaped_json(writer, display)?;
                write!(writer, r#"""#)?;
            }
            if let Some(line) = frame.line {
                write!(writer, r#","line":{line}"#)?;
            }
            if let Some(col) = frame.col {
                write!(writer, r#","col":{col}"#)?;
            }
            if let Some(offset) = frame.offset {
                write!(writer, r#","offset":{offset}"#)?;
            }
            write!(writer, "}}")
        })?;
        write!(writer, "]}}")?;
        Ok(())
    }

    fn write_profiles_json(
        profiles: &[(&ThreadKey, &ProfileData)],
        metadata: &CaptureMetadata,
        weight_scale: f64,
        sample_interval_us: u64,
        writer: &mut impl Write,
    ) -> io::Result<()> {
        write!(writer, r#""profiles":["#)?;

        let intervals = metadata.process_intervals_ns();
        let mut profile_sep = Separator::default();
        for (key, profile) in profiles {
            let weight_scale = intervals
                .get(&(key.process_id() as i32))
                .map_or(weight_scale, |interval| {
                    interval / (sample_interval_us as f64 * 1_000.0)
                });
            profile_sep.next(writer)?;

            write!(writer, r#"{{"type":"sampled","#)?;
            write!(writer, r#""name":""#)?;
            write_escaped_json(writer, &profile.name)?;
            if let Some(name) = metadata.thread_name(key.process_id() as i32, key.tid()) {
                writer.write_all(b" (")?;
                write_escaped_json(writer, name)?;
                writer.write_all(b")")?;
            }
            write!(writer, r#"","#)?;
            write!(writer, r#""unit":"microseconds","#)?;
            write!(writer, r#""startValue":0,"#)?;
            let end_value_us = profile.end_value_us as f64 * weight_scale;
            write!(writer, r#""endValue":{end_value_us},"#)?;

            write!(writer, r#""samples":["#)?;
            let mut run_sep = Separator::default();
            profile.spool.for_each_record(|record| {
                run_sep.next(writer)?;
                write!(writer, "[")?;
                write_display_array(writer, &record.stack)?;
                write!(writer, "]")?;
                Ok(())
            })?;
            write!(writer, "],")?;

            write!(writer, r#""weights":["#)?;
            let mut weight_sep = Separator::default();
            profile.spool.for_each_record(|record| {
                weight_sep.next(writer)?;
                write!(writer, "{}", record.weight_us as f64 * weight_scale)
            })?;
            write!(writer, "]}}")?;
        }
        write!(writer, "]")?;
        Ok(())
    }

    fn write_final_json(
        frames: &[SpeedscopeFrame],
        profiles: &FxHashMap<ThreadKey, ProfileData>,
        full_filenames: bool,
        capture_metadata: &CaptureMetadata,
        weight_scale: f64,
        sample_interval_us: u64,
        writer: &mut impl Write,
    ) -> io::Result<()> {
        let mut profiles: Vec<_> = profiles.iter().collect();
        profiles.sort_unstable_by_key(|(thread_key, _)| *thread_key);
        let active_profile_index = profiles
            .iter()
            .position(|(thread_key, _)| thread_key.is_main_thread())
            .or_else(|| (!profiles.is_empty()).then_some(0));

        write!(writer, r#"{{"exporter":"chronon","#)?;
        write!(
            writer,
            r#""$schema":"https://www.speedscope.app/file-format-schema.json","#
        )?;
        write!(writer, r#""name":"Python Profile","#)?;
        // Non-schema key, ignored by the speedscope UI but preserved so the
        // profile stays self-describing.
        if !capture_metadata.is_empty() {
            write!(writer, r#""chrononCapture":"#)?;
            write_capture_metadata_json(writer, capture_metadata)?;
            write!(writer, ",")?;
        }
        if let Some(active_profile_index) = active_profile_index {
            write!(writer, r#""activeProfileIndex":{active_profile_index},"#)?;
        }
        Self::write_profiles_json(
            &profiles,
            capture_metadata,
            weight_scale,
            sample_interval_us,
            writer,
        )?;
        write!(writer, ",")?;
        Self::write_frames_json(frames, full_filenames, writer)?;
        write!(writer, "}}")?;

        Ok(())
    }
}

impl ReplayStrategy for SpeedscopeCollector {
    type State = ();
    type Stack = Box<[u32]>;
    type Batch = Vec<ReplaySampleInfo>;
    type Error = io::Error;

    fn prepare_stack(
        &mut self,
        _state: &mut Self::State,
        frame_list: &FrameList,
    ) -> io::Result<Option<Self::Stack>> {
        if frame_list.is_empty() {
            return Ok(None);
        }
        self.process_frame_list(frame_list)?;
        if self.sample_buf.is_empty() {
            return Ok(None);
        }
        Ok(Some(self.sample_buf.clone().into_boxed_slice()))
    }

    fn collect_stack(
        &mut self,
        _state: &mut Self::State,
        process_id: i32,
        thread_id: u64,
        _stack_id: super::PreparedStackId,
        frames: &Self::Stack,
        samples: &Self::Batch,
    ) -> io::Result<()> {
        self.record_interned_stack(process_id, thread_id, frames, samples.len() as u64)
    }
}

impl Collector for SpeedscopeCollector {
    fn set_sample_interval_ns(&mut self, interval: f64) {
        self.weight_scale = interval / (self.sample_interval_us as f64 * 1_000.0);
    }

    fn collect(
        &mut self,
        process_id: i32,
        thread_id: u64,
        _timestamp_us: u64,
        frame_list: &FrameList,
        _status: chronon_model::ThreadStatus,
    ) -> io::Result<()> {
        self.record_frame_list_samples(process_id, thread_id, 1, frame_list)
    }

    fn collect_run(
        &mut self,
        process_id: i32,
        thread_id: u64,
        run: SampleRun,
        frame_list: &FrameList,
    ) -> io::Result<()> {
        self.record_frame_list_samples(process_id, thread_id, run.count, frame_list)
    }

    fn snapshot(&mut self, output: &str) -> io::Result<()> {
        self.flush_pending_runs()?;

        if self.sample_count == 0 {
            return Ok(());
        }

        write_atomic(Path::new(output), "snap.tmp", IO_BUF_CAPACITY, |writer| {
            Self::write_final_json(
                self.frames.frames(),
                &self.profiles,
                self.full_filenames,
                &self.capture_metadata,
                self.weight_scale,
                self.sample_interval_us,
                writer,
            )
        })
    }

    fn finish(self: Box<Self>) -> io::Result<()> {
        let mut this = *self;
        this.flush_pending_runs()?;

        if this.sample_count == 0 {
            remove_file_quiet(&this.output_path);
            return Ok(());
        }

        write_atomic(&this.output_path, "final.tmp", IO_BUF_CAPACITY, |writer| {
            Self::write_final_json(
                this.frames.frames(),
                &this.profiles,
                this.full_filenames,
                &this.capture_metadata,
                this.weight_scale,
                this.sample_interval_us,
                writer,
            )
        })?;

        Ok(())
    }

    fn set_opcode_labels(&mut self, opcode_labels: Option<OpcodeLabels>) {
        self.opcode_labels = opcode_labels;
    }

    fn set_capture_metadata(&mut self, metadata: &CaptureMetadata) {
        self.process_names = metadata.process_names();
        self.capture_metadata = metadata.clone();
    }

    fn set_thread_name(&mut self, pid: i32, tid: u64, name: &str) -> io::Result<()> {
        self.capture_metadata.set_thread_name(pid, tid, name);
        Ok(())
    }

    fn sample_count(&self) -> u64 {
        self.sample_count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_transitions_reuse_pending_storage_and_preserve_runs() {
        let temp = tempfile::tempdir().unwrap();
        let spool_dir = SpoolDir::create(&temp.path().join("profile.json")).unwrap();
        let mut profile = ProfileData::create(&spool_dir, 1, 2).unwrap();
        profile.push_samples(10, 2, &[1, 2, 3, 4]).unwrap();
        let mut storage = None;
        profile
            .spool
            .coalesce_pending_with(|pending| {
                storage = Some((pending.stack.as_ptr(), pending.stack.capacity()));
                false
            })
            .unwrap();
        let storage = storage.unwrap();

        for (count, frames) in [(3, &[5, 6][..]), (1, &[5, 6][..]), (1, &[7, 8, 9][..])] {
            profile.push_samples(10, count, frames).unwrap();
            profile
                .spool
                .coalesce_pending_with(|pending| {
                    assert_eq!((pending.stack.as_ptr(), pending.stack.capacity()), storage);
                    false
                })
                .unwrap();
        }

        profile.spool.flush().unwrap();
        let mut records = Vec::new();
        profile
            .spool
            .for_each_record(|record| {
                records.push((record.weight_us, record.stack.clone()));
                Ok(())
            })
            .unwrap();
        assert_eq!(
            records,
            [
                (20, vec![1, 2, 3, 4]),
                (40, vec![5, 6]),
                (10, vec![7, 8, 9])
            ]
        );
        assert_eq!(profile.end_value_us, 70);
    }

    #[test]
    fn empty_profile_set_has_no_active_profile_index() {
        let mut output = Vec::new();
        SpeedscopeCollector::write_final_json(
            &[],
            &FxHashMap::default(),
            false,
            &CaptureMetadata::default(),
            1.0,
            1_000,
            &mut output,
        )
        .expect("serialize empty profile set");

        let json: serde_json::Value =
            serde_json::from_slice(&output).expect("parse speedscope output");
        assert!(json.get("activeProfileIndex").is_none());
        assert_eq!(json["profiles"].as_array().map(Vec::len), Some(0));
    }

    #[test]
    fn capture_metadata_appears_in_output() {
        let metadata = super::super::capture::sample_capture_metadata();
        let mut output = Vec::new();
        SpeedscopeCollector::write_final_json(
            &[],
            &FxHashMap::default(),
            false,
            &metadata,
            1.0,
            1_000,
            &mut output,
        )
        .expect("serialize with metadata");

        let json: serde_json::Value =
            serde_json::from_slice(&output).expect("parse speedscope output");
        assert_eq!(
            json["chrononCapture"],
            crate::collectors::capture::sample_capture_metadata_json()
        );
    }
}

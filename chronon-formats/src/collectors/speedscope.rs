//! Collector for Speedscope JSON output.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use rustc_hash::FxHashMap;

use chronon_unwind::{FrameList, FrameRef};

use super::capture::{write_capture_metadata_json, CaptureMetadata, ProcessNames};
use super::frame_intern::{FrameInternTable, FrameMetadata, PythonFramePolicy};
use super::json::{write_escaped_json, Separator};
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

struct ProfileData {
    name: String,
    spool: ThreadSpool<RunRecord>,
    end_value_us: u64,
    // Wall-clock of the last accepted sample. Each sample's weight is the
    // delta from the previous one so endValue tracks real time even when the
    // unwinder drops ticks (e.g. a Python thread parked in GIL-released native
    // code with no Python frames).
    last_timestamp_us: Option<u64>,
}

impl ProfileData {
    fn create(spool_dir: &SpoolDir, process_id: i32, thread_id: u64) -> io::Result<Self> {
        let key = ThreadKey::new(process_id, thread_id);
        Ok(Self {
            name: format!("PID {process_id} / Thread-{thread_id}"),
            spool: spool_dir.create_spool(format!("{key}.runs"))?,
            end_value_us: 0,
            last_timestamp_us: None,
        })
    }

    #[inline]
    fn push_sample(
        &mut self,
        timestamp_us: u64,
        default_weight_us: u64,
        frames: &[u32],
    ) -> io::Result<()> {
        // First sample on this thread uses the configured interval, not the
        // gap from t=0, so a late first sample doesn't gift a runaway weight
        // to whichever stack won the race.
        let weight_us = match self.last_timestamp_us {
            Some(prev) => timestamp_us.saturating_sub(prev),
            None => default_weight_us,
        };
        self.last_timestamp_us = Some(timestamp_us);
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

        self.spool.replace_pending_with(|| RunRecord {
            weight_us,
            stack: frames.to_vec(),
        })?;
        Ok(())
    }

    fn extend_last_sample(&mut self, timestamp_us: u64) -> io::Result<()> {
        let Some(previous) = self.last_timestamp_us.replace(timestamp_us) else {
            return Err(io::Error::other("Speedscope run has no first sample"));
        };
        let weight_us = timestamp_us.saturating_sub(previous);
        self.end_value_us = self.end_value_us.saturating_add(weight_us);
        if self.spool.coalesce_pending_with(|pending| {
            pending.weight_us = pending.weight_us.saturating_add(weight_us);
            true
        })? {
            Ok(())
        } else {
            Err(io::Error::other("Speedscope run was already flushed"))
        }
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
    sample_count: u64,
    sample_buf: Vec<u32>,
    filters: FrameFilters,
    opcode_labels: Option<Rc<OpcodeLabels>>,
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
                    full_path: false,
                },
            ),
            profiles: FxHashMap::default(),
            sample_interval_us: super::effective_sample_interval_us(sample_interval_us),
            sample_count: 0,
            sample_buf: Vec::with_capacity(64),
            filters: FrameFilters::default(),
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
            if self.filters.skip_frame(&frame_ref) {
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
        timestamps_us: impl IntoIterator<Item = u64>,
    ) -> io::Result<()> {
        let profile = Self::get_or_create_profile(
            &mut self.profiles,
            &self.spool_dir,
            &self.process_names,
            process_id,
            thread_id,
        )?;
        for timestamp_us in timestamps_us {
            profile.push_sample(timestamp_us, self.sample_interval_us, frames)?;
            self.sample_count += 1;
        }
        Ok(())
    }

    fn write_frames_json(
        frames: &[SpeedscopeFrame],
        full_filenames: bool,
        writer: &mut impl Write,
    ) -> io::Result<()> {
        write!(writer, r#""shared":{{"frames":["#)?;
        for (i, frame) in frames.iter().enumerate() {
            if i > 0 {
                write!(writer, ",")?;
            }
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
            write!(writer, "}}")?;
        }
        write!(writer, "]}}")?;
        Ok(())
    }

    fn write_profiles_json(
        profiles: &FxHashMap<ThreadKey, ProfileData>,
        thread_ids: &[ThreadKey],
        writer: &mut impl Write,
    ) -> io::Result<()> {
        write!(writer, r#""profiles":["#)?;

        let mut profile_sep = Separator::default();
        for &thread_id in thread_ids {
            let profile = profiles.get(&thread_id).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "missing thread profile")
            })?;

            profile_sep.next(writer)?;

            write!(writer, r#"{{"type":"sampled","#)?;
            write!(writer, r#""name":""#)?;
            write_escaped_json(writer, &profile.name)?;
            write!(writer, r#"","#)?;
            write!(writer, r#""unit":"microseconds","#)?;
            write!(writer, r#""startValue":0,"#)?;
            write!(writer, r#""endValue":{},"#, profile.end_value_us)?;

            write!(writer, r#""samples":["#)?;
            let mut run_sep = Separator::default();
            profile.spool.for_each_record(|record| {
                run_sep.next(writer)?;
                write!(writer, "[")?;
                for (j, frame_idx) in record.stack.iter().enumerate() {
                    if j > 0 {
                        write!(writer, ",")?;
                    }
                    write!(writer, "{frame_idx}")?;
                }
                write!(writer, "]")?;
                Ok(())
            })?;
            write!(writer, "],")?;

            write!(writer, r#""weights":["#)?;
            let mut weight_sep = Separator::default();
            profile.spool.for_each_record(|record| {
                weight_sep.next(writer)?;
                write!(writer, "{}", record.weight_us)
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
        writer: &mut impl Write,
    ) -> io::Result<()> {
        let mut thread_ids: Vec<ThreadKey> = profiles.keys().copied().collect();
        thread_ids.sort_unstable();
        let active_profile_index = thread_ids
            .iter()
            .position(|thread_key| thread_key.is_main_thread())
            .or_else(|| (!thread_ids.is_empty()).then_some(0));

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
        Self::write_profiles_json(profiles, &thread_ids, writer)?;
        write!(writer, ",")?;
        Self::write_frames_json(frames, full_filenames, writer)?;
        write!(writer, "}}")?;

        Ok(())
    }
}

impl ReplayStrategy for SpeedscopeCollector {
    type State = ();
    type Stack = Box<[u32]>;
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
        samples: &[ReplaySampleInfo],
    ) -> io::Result<()> {
        self.record_interned_stack(
            process_id,
            thread_id,
            frames,
            samples.iter().map(|sample| sample.timestamp_us),
        )
    }
}

impl Collector for SpeedscopeCollector {
    fn collect(
        &mut self,
        process_id: i32,
        thread_id: u64,
        timestamp_us: u64,
        frame_list: &FrameList,
        _status: chronon_unwind::ThreadStatus,
    ) -> io::Result<()> {
        if frame_list.is_empty() {
            return Ok(());
        }

        self.process_frame_list(frame_list)?;
        if self.sample_buf.is_empty() {
            return Ok(());
        }

        let sample_buf = std::mem::take(&mut self.sample_buf);
        let result = self.record_interned_stack(
            process_id,
            thread_id,
            &sample_buf,
            std::iter::once(timestamp_us),
        );
        self.sample_buf = sample_buf;
        result
    }

    fn collect_run(
        &mut self,
        process_id: i32,
        thread_id: u64,
        run: SampleRun,
        frame_list: &FrameList,
    ) -> io::Result<()> {
        if run.count == 0 {
            return Ok(());
        }
        let previous_count = self.sample_count;
        self.collect(
            process_id,
            thread_id,
            run.first_timestamp_us,
            frame_list,
            run.status,
        )?;
        if run.count == 1 || self.sample_count == previous_count {
            return Ok(());
        }
        let profile = self
            .profiles
            .get_mut(&ThreadKey::new(process_id, thread_id))
            .ok_or_else(|| io::Error::other("Speedscope run has no profile"))?;
        profile.extend_last_sample(run.last_timestamp_us)?;
        self.sample_count = self.sample_count.saturating_add(run.count - 1);
        Ok(())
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
                writer,
            )
        })
    }

    fn finish(self: Box<Self>, _output: &str) -> io::Result<()> {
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
                writer,
            )
        })?;

        Ok(())
    }

    fn set_opcode_labels(&mut self, opcode_labels: Option<OpcodeLabels>) {
        self.opcode_labels = opcode_labels.map(Rc::new);
    }

    fn set_capture_metadata(&mut self, metadata: &CaptureMetadata) {
        self.process_names = metadata.process_names();
        self.capture_metadata = metadata.clone();
    }

    fn sample_count(&self) -> u64 {
        self.sample_count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_profile_set_has_no_active_profile_index() {
        let mut output = Vec::new();
        SpeedscopeCollector::write_final_json(
            &[],
            &FxHashMap::default(),
            false,
            &CaptureMetadata::default(),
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

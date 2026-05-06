//! Collector for Speedscope JSON output.

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use rustc_hash::FxHashMap;

use chronon_unwind::native::NativeFrame;
use chronon_unwind::types::{FrameInfo, FrameList, FrameRef};

use super::utils::{
    insert_process_name, process_thread_key, read_and_validate_magic, read_u32, read_u64_opt,
    remove_file_quiet, sidecar_path, stream_file, write_escaped_json, FNV_OFFSET_BASIS, FNV_PRIME,
};
use super::{Collector, OpcodeLabels, DEFAULT_SAMPLE_INTERVAL_US};
const THREAD_SPOOL_MAGIC: &[u8] = b"CHSSTSPL2";
const IO_BUF_CAPACITY: usize = 256 * 1024;

/// A frame in the speedscope format.
#[derive(Clone)]
struct SpeedscopeFrame {
    name: Rc<str>,
    file: Option<Rc<str>>,
    module: Option<Rc<str>>,
    file_basename_start: u16,
    module_basename_start: u16,
    line: Option<i32>,
    col: Option<i32>,
    offset: Option<u64>,
}

/// Pending per-thread run state.
struct ProfileData {
    name: String,
    spool_path: PathBuf,
    spool_writer: BufWriter<File>,
    last_stack: Option<Box<[u32]>>,
    last_hash: u64,
    pending_weight_us: u64,
    end_value_us: u64,
    // Wall-clock of the last accepted sample. Each sample's weight is the
    // delta from the previous one so endValue tracks real time even when the
    // unwinder drops ticks (e.g. a Python thread parked in GIL-released native
    // code with no Python frames).
    last_timestamp_us: Option<u64>,
}

impl ProfileData {
    fn create(spool_dir: &Path, process_id: i32, thread_id: u64) -> io::Result<Self> {
        let key = process_thread_key(process_id, thread_id);
        let spool_path = spool_dir.join(format!("{key}.runs"));
        let file = File::create(&spool_path)?;
        let mut spool_writer = BufWriter::with_capacity(IO_BUF_CAPACITY, file);
        spool_writer.write_all(THREAD_SPOOL_MAGIC)?;

        Ok(Self {
            name: format!("PID {process_id} / Thread-{thread_id}"),
            spool_path,
            spool_writer,
            last_stack: None,
            last_hash: 0,
            pending_weight_us: 0,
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
        stack_hash: u64,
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

        // Fast-path fingerprint: most of the time a different hash means a different stack,
        // so we can skip the full slice equality walk and let the CPU keep its dignity.
        // If hashes match, we still check full stack equality for correctness,
        // because collisions are possible.
        if let Some(ref prev) = self.last_stack {
            if self.last_hash == stack_hash && **prev == *frames {
                self.pending_weight_us = self.pending_weight_us.saturating_add(weight_us);
                return Ok(());
            }
        }

        self.flush_pending()?;
        self.last_stack = Some(Box::from(frames));
        self.last_hash = stack_hash;
        self.pending_weight_us = weight_us;
        Ok(())
    }

    #[inline]
    fn flush_pending(&mut self) -> io::Result<()> {
        if let Some(stack) = self.last_stack.take() {
            write_run_record(&mut self.spool_writer, self.pending_weight_us, &stack)?;
            self.pending_weight_us = 0;
        }
        Ok(())
    }

    #[inline]
    fn flush_writer(&mut self) -> io::Result<()> {
        self.spool_writer.flush()
    }
}

/// Collector that writes Speedscope JSON output.
///
/// Invariant: snapshot/finalize must serialize from spool-backed passes and
/// must not assemble the full profile JSON or a profile's full run history in
/// memory.
pub struct SpeedscopeCollector {
    // We stream run records straight to disk while collecting, then assemble final JSON in
    // `finish()`. This keeps RAM bounded to frame interning + one pending run per thread.
    // Yes, finalization does extra I/O passes, but that's deliberate: disks are cheaper than
    // surprise memory cliffs.
    output_path: PathBuf,
    spool_dir: PathBuf,

    frames: Vec<SpeedscopeFrame>,
    frame_cache: FxHashMap<(usize, usize, usize, i32, i32, u64), u32>,
    profiles: FxHashMap<u128, ProfileData>,

    sample_interval_us: u64,
    sample_count: u64,
    sample_buf: Vec<u32>,
    filter_python_runtime: bool,
    opcode_labels: Option<Box<OpcodeLabels>>,
    full_filenames: bool,
    process_names: FxHashMap<i32, String>,
}

#[inline]
fn write_run_record(writer: &mut impl Write, weight_us: u64, stack: &[u32]) -> io::Result<()> {
    writer.write_all(&weight_us.to_le_bytes())?;
    let depth = stack.len() as u32;
    writer.write_all(&depth.to_le_bytes())?;
    for &frame_idx in stack {
        writer.write_all(&frame_idx.to_le_bytes())?;
    }
    Ok(())
}

impl SpeedscopeCollector {
    /// Create a new Speedscope collector.
    ///
    /// # Errors
    /// Returns an I/O error if the spool output file cannot be created.
    pub fn new(
        output: &str,
        _start_timestamp_us: u64,
        sample_interval_us: u64,
    ) -> io::Result<Self> {
        let output_path = PathBuf::from(output);
        let spool_dir = sidecar_path(&output_path, "spool.d");
        let _ = std::fs::remove_dir_all(&spool_dir);
        std::fs::create_dir_all(&spool_dir)?;

        Ok(Self {
            output_path,
            spool_dir,
            frames: Vec::with_capacity(256),
            frame_cache: FxHashMap::default(),
            profiles: FxHashMap::default(),
            sample_interval_us: if sample_interval_us == 0 {
                DEFAULT_SAMPLE_INTERVAL_US
            } else {
                sample_interval_us
            },
            sample_count: 0,
            sample_buf: Vec::with_capacity(64),
            filter_python_runtime: false,
            opcode_labels: None,
            full_filenames: false,
            process_names: FxHashMap::default(),
        })
    }

    /// Set whether to filter Python runtime frames.
    #[must_use]
    pub fn with_filter_python_runtime(mut self, filter: bool) -> Self {
        self.filter_python_runtime = filter;
        self
    }

    /// Enable opcode frame expansion.
    #[must_use]
    pub fn with_opcode_names(mut self, labels: OpcodeLabels) -> Self {
        self.opcode_labels = Some(Box::new(labels));
        self
    }

    /// Show full file paths instead of basenames.
    #[must_use]
    pub fn with_full_filenames(mut self, full_filenames: bool) -> Self {
        self.full_filenames = full_filenames;
        self
    }

    fn get_or_create_profile<'a>(
        profiles: &'a mut FxHashMap<u128, ProfileData>,
        spool_dir: &Path,
        process_names: &FxHashMap<i32, String>,
        process_id: i32,
        thread_id: u64,
    ) -> io::Result<&'a mut ProfileData> {
        let key = process_thread_key(process_id, thread_id);
        match profiles.entry(key) {
            std::collections::hash_map::Entry::Occupied(entry) => Ok(entry.into_mut()),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let mut profile = ProfileData::create(spool_dir, process_id, thread_id)?;
                if let Some(name) = process_names.get(&process_id) {
                    profile.name = format!("{name} ({process_id}) / Thread-{thread_id}");
                }
                Ok(entry.insert(profile))
            }
        }
    }

    #[inline]
    fn flush_pending_runs(&mut self) -> io::Result<()> {
        for profile in self.profiles.values_mut() {
            profile.flush_pending()?;
            profile.flush_writer()?;
        }
        Ok(())
    }

    fn cleanup_spool(&mut self) {
        self.profiles.clear();
        let _ = std::fs::remove_dir_all(&self.spool_dir);
    }

    /// Get or create a frame index for a Python frame.
    #[inline]
    fn get_or_create_python_frame(&mut self, frame: &FrameInfo) -> u32 {
        let key = (
            frame.func_name.as_ptr() as usize,
            0usize,
            frame.file_name.as_ptr() as usize,
            frame.location.lineno,
            frame.location.column,
            u64::MAX,
        );

        if let Some(&idx) = self.frame_cache.get(&key) {
            return idx;
        }

        // Frame count fits in u32
        let idx = self.frames.len() as u32;

        let (file, file_basename_start) = if frame.is_synthetic() {
            (None, 0)
        } else {
            (Some(frame.file_name.clone()), frame.basename_start)
        };

        self.frames.push(SpeedscopeFrame {
            name: frame.func_name.clone(),
            file,
            module: None,
            file_basename_start,
            module_basename_start: 0,
            line: Some(frame.location.lineno),
            col: if frame.location.column >= 0 {
                Some(frame.location.column)
            } else {
                None
            },
            offset: None,
        });

        self.frame_cache.insert(key, idx);
        idx
    }

    /// Get or create a frame index for a native frame.
    #[inline]
    fn get_or_create_native_frame(&mut self, frame: &NativeFrame) -> u32 {
        if let Some(ref sym) = frame.symbol {
            let key = (
                sym.name.as_ptr() as usize,
                sym.module.as_ptr() as usize,
                sym.file.as_ref().map_or(0, |file| file.as_ptr() as usize),
                // Native line numbers (u32 from DWARF/MachO) won't exceed i32::MAX
                sym.line.map_or(-1, |l| l as i32),
                sym.column.map_or(-1, |c| c as i32),
                sym.offset,
            );

            if let Some(&idx) = self.frame_cache.get(&key) {
                return idx;
            }

            // Frame count fits in u32
            let idx = self.frames.len() as u32;

            let module = sym.module.clone();
            let (file, file_basename_start) = if let Some(ref file) = sym.file {
                (file.clone(), sym.file_basename_start)
            } else {
                (Rc::clone(&module), sym.module_basename_start)
            };

            self.frames.push(SpeedscopeFrame {
                name: sym.name.clone(),
                file: Some(file),
                module: Some(module),
                file_basename_start,
                module_basename_start: sym.module_basename_start,
                // Native line numbers (u32 from DWARF/MachO) won't exceed i32::MAX
                line: sym.line.map(|l| l as i32),
                col: sym.column.map(|c| c as i32),
                offset: Some(sym.offset),
            });

            self.frame_cache.insert(key, idx);
            idx
        } else {
            // 64-bit platform: u64 fits in usize
            let key = (frame.pc as usize, 0usize, 0usize, -1i32, -1i32, 0);

            if let Some(&idx) = self.frame_cache.get(&key) {
                return idx;
            }

            // Frame count fits in u32
            let idx = self.frames.len() as u32;
            let name = format!("<0x{:x}>", frame.pc);

            self.frames.push(SpeedscopeFrame {
                name: Rc::from(name.as_str()),
                file: None,
                module: None,
                file_basename_start: 0,
                module_basename_start: 0,
                line: None,
                col: None,
                offset: None,
            });

            self.frame_cache.insert(key, idx);
            idx
        }
    }

    /// Process frames into the sample buffer.
    #[inline]
    fn process_frames<'a>(&mut self, frames: impl Iterator<Item = FrameRef<'a>>) -> u64 {
        self.sample_buf.clear();
        let (lower_bound, _) = frames.size_hint();
        self.sample_buf.reserve(lower_bound);
        let mut hash = FNV_OFFSET_BASIS;

        for frame_ref in frames {
            let idx = match frame_ref {
                FrameRef::Python(pf) => self.get_or_create_python_frame(pf),
                FrameRef::Native(nf) => {
                    if self.filter_python_runtime
                        && matches!(nf.symbol.as_ref(), Some(sym) if sym.should_ignore)
                    {
                        continue;
                    }
                    self.get_or_create_native_frame(nf)
                }
            };
            self.sample_buf.push(idx);
            hash ^= idx as u64;
            hash = hash.wrapping_mul(FNV_PRIME);
        }

        hash
    }

    fn for_each_spool_run(
        spool_path: &Path,
        mut f: impl FnMut(u64, &[u32]) -> io::Result<()>,
    ) -> io::Result<usize> {
        let file = File::open(spool_path)?;
        let mut reader = BufReader::with_capacity(IO_BUF_CAPACITY, file);

        read_and_validate_magic(
            &mut reader,
            THREAD_SPOOL_MAGIC,
            "invalid speedscope thread spool header",
        )?;

        let mut count = 0usize;
        let mut frames = Vec::with_capacity(128);
        while let Some(weight_us) = read_u64_opt(&mut reader, "truncated spool record (u64)")? {
            let depth = read_u32(&mut reader)? as usize;

            frames.clear();
            frames.reserve(depth);
            for _ in 0..depth {
                frames.push(read_u32(&mut reader)?);
            }

            f(weight_us, &frames)?;
            count += 1;
        }

        Ok(count)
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
                    &file[frame.file_basename_start as usize..]
                };
                write!(writer, r#","file":""#)?;
                write_escaped_json(writer, display)?;
                write!(writer, r#"""#)?;
            }
            if let Some(ref module) = frame.module {
                let display = if full_filenames {
                    module.as_ref()
                } else {
                    &module[frame.module_basename_start as usize..]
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
        profiles: &FxHashMap<u128, ProfileData>,
        writer: &mut impl Write,
    ) -> io::Result<()> {
        write!(writer, r#""profiles":["#)?;
        let mut thread_ids: Vec<u128> = profiles.keys().copied().collect();
        thread_ids.sort_unstable();

        let mut first_profile = true;
        for thread_id in thread_ids {
            let profile = profiles.get(&thread_id).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "missing thread profile")
            })?;

            if !first_profile {
                write!(writer, ",")?;
            }
            first_profile = false;

            write!(writer, r#"{{"type":"sampled","#)?;
            write!(writer, r#""name":""#)?;
            write_escaped_json(writer, &profile.name)?;
            write!(writer, r#"","#)?;
            write!(writer, r#""unit":"microseconds","#)?;
            write!(writer, r#""startValue":0,"#)?;
            write!(writer, r#""endValue":{},"#, profile.end_value_us)?;

            write!(writer, r#""samples":["#)?;
            let weights_sidecar = sidecar_path(&profile.spool_path, "weights.json");
            let mut weights_writer =
                BufWriter::with_capacity(IO_BUF_CAPACITY, File::create(&weights_sidecar)?);
            let mut first_run = true;
            let mut first_weight = true;
            Self::for_each_spool_run(&profile.spool_path, |weight_us, stack| {
                if !first_run {
                    write!(writer, ",")?;
                }
                first_run = false;
                write!(writer, "[")?;
                for (j, frame_idx) in stack.iter().enumerate() {
                    if j > 0 {
                        write!(writer, ",")?;
                    }
                    write!(writer, "{frame_idx}")?;
                }
                write!(writer, "]")?;

                if !first_weight {
                    write!(weights_writer, ",")?;
                }
                first_weight = false;
                write!(weights_writer, "{weight_us}")?;
                Ok(())
            })?;
            weights_writer.flush()?;
            write!(writer, "],")?;

            write!(writer, r#""weights":["#)?;
            stream_file(writer, &weights_sidecar)?;
            write!(writer, "]}}")?;
            remove_file_quiet(&weights_sidecar);
        }
        write!(writer, "]")?;
        Ok(())
    }

    fn write_final_json(
        frames: &[SpeedscopeFrame],
        profiles: &FxHashMap<u128, ProfileData>,
        full_filenames: bool,
        writer: &mut impl Write,
    ) -> io::Result<()> {
        write!(writer, r#"{{"exporter":"chronon","#)?;
        write!(
            writer,
            r#""$schema":"https://www.speedscope.app/file-format-schema.json","#
        )?;
        write!(writer, r#""name":"Python Profile","#)?;
        write!(writer, r#""activeProfileIndex":0,"#)?;
        Self::write_profiles_json(profiles, writer)?;
        write!(writer, ",")?;
        Self::write_frames_json(frames, full_filenames, writer)?;
        write!(writer, "}}")?;

        Ok(())
    }
}

impl Collector for SpeedscopeCollector {
    fn collect(
        &mut self,
        process_id: i32,
        thread_id: u64,
        timestamp_us: u64,
        frame_list: &FrameList,
        _status: chronon_unwind::python::stack::ThreadStatus,
    ) -> io::Result<()> {
        if frame_list.is_empty() {
            return Ok(());
        }

        let labels = self.opcode_labels.take();
        let stack_hash = if let Some(ref labels) = labels {
            self.process_frames(labels.expand_flamegraph(frame_list.iter_all_flamegraph_order()))
        } else {
            self.process_frames(frame_list.iter_all_flamegraph_order())
        };
        self.opcode_labels = labels;
        if self.sample_buf.is_empty() {
            return Ok(());
        }

        let sample_interval_us = self.sample_interval_us;
        let spool_dir = &self.spool_dir;
        let sample_buf = &self.sample_buf;
        let profiles = &mut self.profiles;
        let profile = Self::get_or_create_profile(
            profiles,
            spool_dir,
            &self.process_names,
            process_id,
            thread_id,
        )?;
        profile.push_sample(timestamp_us, sample_interval_us, sample_buf, stack_hash)?;

        self.sample_count += 1;
        Ok(())
    }

    fn snapshot(&mut self, output: &str) -> io::Result<()> {
        self.flush_pending_runs()?;

        if self.sample_count == 0 {
            return Ok(());
        }

        let snap_path = PathBuf::from(output);
        let tmp_path = sidecar_path(&snap_path, "snap.tmp");
        remove_file_quiet(&tmp_path);

        let file = File::create(&tmp_path)?;
        let mut writer = BufWriter::with_capacity(IO_BUF_CAPACITY, file);
        Self::write_final_json(
            &self.frames,
            &self.profiles,
            self.full_filenames,
            &mut writer,
        )?;
        writer.flush()?;
        drop(writer);

        std::fs::rename(&tmp_path, &snap_path)?;
        Ok(())
    }

    fn finish(self: Box<Self>, _output: &str) -> io::Result<()> {
        let mut this = *self;
        this.flush_pending_runs()?;

        if this.sample_count == 0 {
            remove_file_quiet(&this.output_path);
            this.cleanup_spool();
            return Ok(());
        }

        let final_path = sidecar_path(&this.output_path, "final.tmp");
        remove_file_quiet(&final_path);

        let final_file = File::create(&final_path)?;
        let mut final_writer = BufWriter::with_capacity(IO_BUF_CAPACITY, final_file);
        Self::write_final_json(
            &this.frames,
            &this.profiles,
            this.full_filenames,
            &mut final_writer,
        )?;
        final_writer.flush()?;
        drop(final_writer);

        std::fs::rename(&final_path, &this.output_path)?;
        this.cleanup_spool();

        Ok(())
    }

    fn set_opcode_labels(&mut self, opcode_labels: Option<OpcodeLabels>) {
        self.opcode_labels = opcode_labels.map(Box::new);
    }

    fn set_process_name(&mut self, process_id: i32, process_name: &str) {
        insert_process_name(&mut self.process_names, process_id, process_name);
    }

    fn sample_count(&self) -> u64 {
        self.sample_count
    }
}

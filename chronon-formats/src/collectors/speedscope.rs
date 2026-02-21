//! Speedscope collector - produces speedscope.app compatible JSON.

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use rustc_hash::FxHashMap;

use chronon_unwind::native::NativeFrame;
use chronon_unwind::types::{FrameInfo, FrameList, FrameRef};

use super::utils::escape_json_string;
use super::Collector;

// 64-bit FNV-1a prime for stack fingerprinting.
const FNV_PRIME: u64 = 0x0100_0000_01b3;
// 64-bit FNV-1a offset basis to avoid trivial leading-zero collisions.
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
// Binary spool header marker/version for streamed run records.
const SPOOL_MAGIC: &[u8] = b"CHSSPOOL1";

/// A frame in the speedscope format.
#[derive(Clone)]
struct SpeedscopeFrame {
    name: Rc<str>,
    file: Option<Rc<str>>,
    line: Option<i32>,
    col: Option<i32>,
}

/// Pending per-thread run state (single in-flight run per thread).
struct ProfileData {
    name: String,
    last_stack: Option<Box<[u32]>>,
    last_hash: u64,
    weight_us: u64,
}

impl ProfileData {
    fn new(name: String) -> Self {
        Self {
            name,
            last_stack: None,
            last_hash: 0,
            weight_us: 0,
        }
    }

    #[inline]
    fn push_sample(
        &mut self,
        frames: &[u32],
        stack_hash: u64,
        weight_us: u64,
    ) -> Option<(Box<[u32]>, u64)> {
        // Fast-path fingerprint: most of the time a different hash means a different stack,
        // so we can skip the full slice equality walk and let the CPU keep its dignity.
        // If hashes match, we still check full stack equality for correctness,
        // because collisions are possible.
        if let Some(ref prev) = self.last_stack {
            if self.last_hash == stack_hash && **prev == *frames {
                self.weight_us = self.weight_us.saturating_add(weight_us);
                return None;
            }
        }

        let flushed = self.last_stack.take().map(|stack| (stack, self.weight_us));

        self.last_stack = Some(Box::from(frames));
        self.last_hash = stack_hash;
        self.weight_us = weight_us;
        flushed
    }

    #[inline]
    fn take_pending(&mut self) -> Option<(Box<[u32]>, u64)> {
        self.last_stack.take().map(|stack| (stack, self.weight_us))
    }
}

#[derive(Default)]
struct ThreadSummary {
    end_value_us: u64,
}

/// Speedscope collector - produces speedscope.app compatible JSON.
pub struct SpeedscopeCollector {
    // We stream run records straight to disk while collecting, then assemble final JSON in
    // `finish()`. This keeps RAM bounded to frame interning + one pending run per thread.
    // Yes, finalization does extra I/O passes, but that's deliberate: disks are cheaper than
    // surprise memory cliffs.
    output_path: PathBuf,
    spool_writer: BufWriter<File>,

    frames: Vec<SpeedscopeFrame>,
    frame_cache: FxHashMap<(usize, usize, i32), u32>,
    profiles: FxHashMap<u64, ProfileData>,

    sample_interval_us: u64,
    sample_count: u64,
    sample_buf: Vec<u32>,
    write_error: Option<io::Error>,
    filter_python_runtime: bool,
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
        let file = File::create(&output_path)?;
        let mut spool_writer = BufWriter::with_capacity(256 * 1024, file);
        spool_writer.write_all(SPOOL_MAGIC)?;

        Ok(Self {
            output_path,
            spool_writer,
            frames: Vec::with_capacity(256),
            frame_cache: FxHashMap::default(),
            profiles: FxHashMap::default(),
            sample_interval_us: if sample_interval_us == 0 {
                1000
            } else {
                sample_interval_us
            },
            sample_count: 0,
            sample_buf: Vec::with_capacity(64),
            write_error: None,
            filter_python_runtime: false,
        })
    }

    /// Set whether to filter Python runtime frames.
    #[must_use]
    pub fn with_filter_python_runtime(mut self, filter: bool) -> Self {
        self.filter_python_runtime = filter;
        self
    }

    #[inline]
    fn set_error_once(&mut self, err: io::Error) {
        if self.write_error.is_none() {
            self.write_error = Some(err);
        }
    }

    #[inline]
    fn write_run_record(
        &mut self,
        thread_id: u64,
        weight_us: u64,
        stack: &[u32],
    ) -> io::Result<()> {
        let writer = &mut self.spool_writer;
        writer.write_all(&thread_id.to_le_bytes())?;
        writer.write_all(&weight_us.to_le_bytes())?;
        let depth = stack.len() as u32;
        writer.write_all(&depth.to_le_bytes())?;
        for &frame_idx in stack {
            writer.write_all(&frame_idx.to_le_bytes())?;
        }
        Ok(())
    }

    #[inline]
    fn flush_pending_runs(&mut self) {
        let mut pending = Vec::new();
        for (&thread_id, profile) in &mut self.profiles {
            if let Some((stack, weight_us)) = profile.take_pending() {
                pending.push((thread_id, stack, weight_us));
            }
        }

        for (thread_id, stack, weight_us) in pending {
            if let Err(err) = self.write_run_record(thread_id, weight_us, &stack) {
                self.set_error_once(err);
                break;
            }
        }
    }

    /// Get or create a frame index for a Python frame.
    #[inline]
    fn get_or_create_python_frame(&mut self, frame: &FrameInfo) -> u32 {
        let key = (
            frame.func_name.as_ptr() as usize,
            frame.file_name.as_ptr() as usize,
            frame.location.lineno,
        );

        if let Some(&idx) = self.frame_cache.get(&key) {
            return idx;
        }

        // Frame count fits in u32
        let idx = self.frames.len() as u32;

        let file = if frame.is_synthetic() {
            None
        } else {
            Some(Rc::from(&frame.file_name[frame.basename_start as usize..]))
        };

        self.frames.push(SpeedscopeFrame {
            name: frame.func_name.clone(),
            file,
            line: Some(frame.location.lineno),
            col: if frame.location.column >= 0 {
                Some(frame.location.column)
            } else {
                None
            },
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
                // Native line numbers (u32 from DWARF/MachO) won't exceed i32::MAX
                sym.line.map_or(-1, |l| l as i32),
            );

            if let Some(&idx) = self.frame_cache.get(&key) {
                return idx;
            }

            // Frame count fits in u32
            let idx = self.frames.len() as u32;

            let basename_start = super::utils::basename_start_index(&sym.module);
            let basename = &sym.module[basename_start..];

            self.frames.push(SpeedscopeFrame {
                name: sym.name.clone(),
                file: Some(Rc::from(basename)),
                // Native line numbers (u32 from DWARF/MachO) won't exceed i32::MAX
                line: sym.line.map(|l| l as i32),
                col: None,
            });

            self.frame_cache.insert(key, idx);
            idx
        } else {
            // 64-bit platform: u64 fits in usize
            let key = (frame.pc as usize, 0usize, -1i32);

            if let Some(&idx) = self.frame_cache.get(&key) {
                return idx;
            }

            // Frame count fits in u32
            let idx = self.frames.len() as u32;
            let name = format!("<0x{:x}>", frame.pc);

            self.frames.push(SpeedscopeFrame {
                name: Rc::from(name.as_str()),
                file: None,
                line: None,
                col: None,
            });

            self.frame_cache.insert(key, idx);
            idx
        }
    }

    /// Process a frame list into the sample buffer.
    #[inline]
    fn process_frame_list(&mut self, frame_list: &FrameList) -> u64 {
        self.sample_buf.clear();
        let mut hash = FNV_OFFSET_BASIS;

        for frame_ref in frame_list.iter_all_flamegraph_order() {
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

    fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
        let mut base = path.as_os_str().to_os_string();
        base.push(format!(".{suffix}"));
        PathBuf::from(base)
    }

    fn read_u64_opt(reader: &mut impl Read) -> io::Result<Option<u64>> {
        let mut bytes = [0u8; 8];
        let mut read = 0usize;
        while read < bytes.len() {
            let n = reader.read(&mut bytes[read..])?;
            if n == 0 {
                if read == 0 {
                    return Ok(None);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated spool record (u64)",
                ));
            }
            read += n;
        }
        Ok(Some(u64::from_le_bytes(bytes)))
    }

    fn read_u64(reader: &mut impl Read) -> io::Result<u64> {
        let mut bytes = [0u8; 8];
        reader.read_exact(&mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn read_u32(reader: &mut impl Read) -> io::Result<u32> {
        let mut bytes = [0u8; 4];
        reader.read_exact(&mut bytes)?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn for_each_spool_run<F>(spool_path: &Path, mut f: F) -> io::Result<()>
    where
        F: FnMut(u64, u64, &[u32]) -> io::Result<()>,
    {
        let file = File::open(spool_path)?;
        let mut reader = BufReader::with_capacity(256 * 1024, file);

        let mut magic = vec![0u8; SPOOL_MAGIC.len()];
        reader.read_exact(&mut magic)?;
        if magic != SPOOL_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid speedscope spool header",
            ));
        }

        let mut frames = Vec::with_capacity(128);
        while let Some(thread_id) = Self::read_u64_opt(&mut reader)? {
            let weight_us = Self::read_u64(&mut reader)?;
            let depth = Self::read_u32(&mut reader)? as usize;

            frames.clear();
            frames.reserve(depth.saturating_sub(frames.capacity()));
            for _ in 0..depth {
                frames.push(Self::read_u32(&mut reader)?);
            }

            f(thread_id, weight_us, &frames)?;
        }

        Ok(())
    }

    fn write_frames_json(frames: &[SpeedscopeFrame], writer: &mut impl Write) -> io::Result<()> {
        write!(writer, r#""shared":{{"frames":["#)?;
        for (i, frame) in frames.iter().enumerate() {
            if i > 0 {
                write!(writer, ",")?;
            }
            write!(writer, r#"{{"name":"{}""#, escape_json_string(&frame.name))?;
            if let Some(ref file) = frame.file {
                write!(writer, r#","file":"{}""#, escape_json_string(file))?;
            }
            if let Some(line) = frame.line {
                write!(writer, r#","line":{line}"#)?;
            }
            if let Some(col) = frame.col {
                write!(writer, r#","col":{col}"#)?;
            }
            write!(writer, "}}")?;
        }
        write!(writer, "]}}")?;
        Ok(())
    }

    fn write_profiles_json(
        profiles: &FxHashMap<u64, ProfileData>,
        writer: &mut impl Write,
        spool_path: &Path,
        summaries: &FxHashMap<u64, ThreadSummary>,
    ) -> io::Result<()> {
        write!(writer, r#""profiles":["#)?;
        let mut thread_ids: Vec<u64> = summaries.keys().copied().collect();
        thread_ids.sort_unstable();

        let mut first_profile = true;
        for thread_id in thread_ids {
            let summary = summaries.get(&thread_id).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "missing thread summary")
            })?;

            if !first_profile {
                write!(writer, ",")?;
            }
            first_profile = false;

            let profile_name = profiles
                .get(&thread_id)
                .map(|p| p.name.as_str())
                .unwrap_or("Thread");

            write!(writer, r#"{{"type":"sampled","#)?;
            write!(writer, r#""name":"{}","#, escape_json_string(profile_name))?;
            write!(writer, r#""unit":"microseconds","#)?;
            write!(writer, r#""startValue":0,"#)?;
            write!(writer, r#""endValue":{},"#, summary.end_value_us)?;

            write!(writer, r#""samples":["#)?;
            let mut first_sample = true;
            Self::for_each_spool_run(spool_path, |run_tid, _weight, stack| {
                if run_tid != thread_id {
                    return Ok(());
                }
                if !first_sample {
                    write!(writer, ",")?;
                }
                first_sample = false;
                write!(writer, "[")?;
                for (i, frame_idx) in stack.iter().enumerate() {
                    if i > 0 {
                        write!(writer, ",")?;
                    }
                    write!(writer, "{frame_idx}")?;
                }
                write!(writer, "]")
            })?;
            write!(writer, "],")?;

            write!(writer, r#""weights":["#)?;
            let mut first_weight = true;
            Self::for_each_spool_run(spool_path, |run_tid, weight_us, _stack| {
                if run_tid != thread_id {
                    return Ok(());
                }
                if !first_weight {
                    write!(writer, ",")?;
                }
                first_weight = false;
                write!(writer, "{weight_us}")
            })?;
            write!(writer, "]}}")?;
        }
        write!(writer, "]")?;
        Ok(())
    }

    fn write_final_json(
        frames: &[SpeedscopeFrame],
        profiles: &FxHashMap<u64, ProfileData>,
        writer: &mut impl Write,
        spool_path: &Path,
    ) -> io::Result<()> {
        let mut summaries: FxHashMap<u64, ThreadSummary> = FxHashMap::default();
        Self::for_each_spool_run(spool_path, |thread_id, weight_us, _stack| {
            let summary = summaries.entry(thread_id).or_default();
            summary.end_value_us = summary.end_value_us.saturating_add(weight_us);
            Ok(())
        })?;

        write!(writer, r#"{{"exporter":"chronon","#)?;
        write!(
            writer,
            r#""$schema":"https://www.speedscope.app/file-format-schema.json","#
        )?;
        write!(writer, r#""name":"Python Profile","#)?;
        write!(writer, r#""activeProfileIndex":0,"#)?;
        Self::write_profiles_json(profiles, writer, spool_path, &summaries)?;
        write!(writer, ",")?;
        Self::write_frames_json(frames, writer)?;
        write!(writer, "}}")?;

        Ok(())
    }
}

impl Collector for SpeedscopeCollector {
    fn collect(
        &mut self,
        thread_id: u64,
        _timestamp_us: u64,
        frame_list: &FrameList,
        _status: chronon_unwind::python::stack::ThreadStatus,
    ) {
        if self.write_error.is_some() || frame_list.is_empty() {
            return;
        }

        let stack_hash = self.process_frame_list(frame_list);
        if self.sample_buf.is_empty() {
            return;
        }

        let profile = self
            .profiles
            .entry(thread_id)
            .or_insert_with(|| ProfileData::new(format!("Thread-{thread_id}")));

        if let Some((stack, weight_us)) =
            profile.push_sample(&self.sample_buf, stack_hash, self.sample_interval_us)
        {
            if let Err(err) = self.write_run_record(thread_id, weight_us, &stack) {
                self.set_error_once(err);
                return;
            }
        }

        self.sample_count += 1;
    }

    fn finish(self: Box<Self>, output: &str) -> io::Result<()> {
        let mut this = *self;

        this.flush_pending_runs();
        if let Err(err) = this.spool_writer.flush() {
            this.set_error_once(err);
        }

        let Self {
            spool_writer,
            write_error,
            output_path,
            sample_count,
            frames,
            profiles,
            ..
        } = this;

        if let Some(err) = write_error {
            return Err(err);
        }

        if sample_count == 0 {
            eprintln!("Warning: No samples collected, not writing profile");
            let _ = std::fs::remove_file(&output_path);
            return Ok(());
        }

        drop(spool_writer);

        let spool_path = Self::sidecar_path(&output_path, "spool");
        let final_path = Self::sidecar_path(&output_path, "final.tmp");

        let _ = std::fs::remove_file(&spool_path);
        let _ = std::fs::remove_file(&final_path);

        std::fs::rename(&output_path, &spool_path)?;

        let final_file = File::create(&final_path)?;
        let mut final_writer = BufWriter::with_capacity(256 * 1024, final_file);
        Self::write_final_json(&frames, &profiles, &mut final_writer, &spool_path)?;
        final_writer.flush()?;
        drop(final_writer);

        std::fs::rename(&final_path, &output_path)?;
        let _ = std::fs::remove_file(&spool_path);

        eprintln!("Speedscope profile written to {output}");
        eprintln!("Open at: https://www.speedscope.app/");

        Ok(())
    }

    fn sample_count(&self) -> u64 {
        self.sample_count
    }
}

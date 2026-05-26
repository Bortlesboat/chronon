//! Collector for Firefox Profiler JSON output.

mod state;
mod strings;
mod thread;
mod write;

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use rustc_hash::{FxBuildHasher, FxHashMap};

use chronon_unwind::native::NativeFrame;
use chronon_unwind::python::stack::ThreadStatus;
use chronon_unwind::types::{FrameInfo, FrameList, FrameRef};

use super::utils::{
    process_thread_key, read_and_validate_magic, read_i32, read_u64, read_u64_opt,
    remove_file_quiet, sidecar_path, stream_file, thread_id_from_key, unknown_pc_name,
    write_escaped_json, FNV_OFFSET_BASIS, FNV_PRIME,
};
use super::{Collector, OpcodeLabels, ReplaySampleInfo};

pub use state::{PendingMarker, StateTracker};
pub use strings::StringTable;
pub use thread::{MarkerData, ThreadData};
use write::{
    write_bool_array, write_f64_array, write_i32_array, write_null_array, write_option_i32_array,
    write_option_u32_array, write_repeated_u32, write_u32_array,
};

const GECKO_FORMAT_VERSION: u32 = 32;
const GECKO_PREPROCESSED_VERSION: u32 = 57;
const GECKO_THREAD_SPOOL_MAGIC: &[u8] = b"CHGTSPL2";
const SPOOL_BUF_CAPACITY: usize = 256 * 1024;

/// A single sample record, used both as in-flight pending state and as
/// deserialized spool data.
#[derive(Clone, Copy, Debug)]
struct SampleRecord {
    delta_us: u64,
    stack_idx: Option<u32>,
    weight: u64,
}

/// Frame slice paired with its precomputed stack hash.
///
/// The hash is derived from the frame contents, so the two values are always
/// produced and consumed together — bundling them keeps callers from passing
/// a mismatched pair.
struct StackData<'a> {
    frames: &'a [FrameData],
    hash: u64,
}

struct ThreadSampleSpool {
    path: PathBuf,
    writer: BufWriter<File>,
    last_timestamp_us: Option<u64>,
    pending_sample: Option<SampleRecord>,
    pending_can_merge: bool,
    has_non_default_weight: bool,
}

impl ThreadSampleSpool {
    fn create(spool_dir: &Path, tid: u128) -> io::Result<Self> {
        let path = spool_dir.join(format!("{tid}.samples"));
        let file = File::create(&path)?;
        let mut writer = BufWriter::with_capacity(SPOOL_BUF_CAPACITY, file);
        writer.write_all(GECKO_THREAD_SPOOL_MAGIC)?;
        Ok(Self {
            path,
            writer,
            last_timestamp_us: None,
            pending_sample: None,
            pending_can_merge: false,
            has_non_default_weight: false,
        })
    }

    fn push_sample(
        &mut self,
        timestamp_us: u64,
        stack_idx: Option<u32>,
        can_merge: bool,
    ) -> io::Result<bool> {
        let delta_us = self
            .last_timestamp_us
            .map_or(timestamp_us, |prev| timestamp_us.saturating_sub(prev));
        self.last_timestamp_us = Some(timestamp_us);

        if let Some(pending) = self.pending_sample.as_mut() {
            if can_merge && self.pending_can_merge && pending.stack_idx == stack_idx {
                pending.delta_us = pending.delta_us.saturating_add(delta_us);
                pending.weight = pending.weight.saturating_add(1);
                self.has_non_default_weight = true;
                return Ok(false);
            }
            self.flush_pending()?;
        }

        self.pending_sample = Some(SampleRecord {
            delta_us,
            stack_idx,
            weight: 1,
        });
        self.pending_can_merge = can_merge;
        Ok(true)
    }

    fn flush_pending(&mut self) -> io::Result<()> {
        if let Some(pending) = self.pending_sample.take() {
            write_spool_record(
                &mut self.writer,
                pending.delta_us,
                pending.stack_idx,
                pending.weight,
            )?;
        }
        Ok(())
    }

    fn flush_writer(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

#[inline]
fn write_spool_record(
    writer: &mut impl Write,
    delta_us: u64,
    stack_idx: Option<u32>,
    weight: u64,
) -> io::Result<()> {
    let stack = match stack_idx {
        Some(v) => i32::try_from(v).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "stack index exceeds i32::MAX")
        })?,
        None => -1,
    };
    writer.write_all(&delta_us.to_le_bytes())?;
    writer.write_all(&stack.to_le_bytes())?;
    writer.write_all(&weight.to_le_bytes())
}

const CATEGORY_PYTHON: u32 = 1;
const CATEGORY_NATIVE: u32 = 2;
const CATEGORY_GC: u32 = 3;
const CATEGORY_GIL: u32 = 4;
const CATEGORY_CPU: u32 = 5;
const CATEGORY_CODE_TYPE: u32 = 6;
const CATEGORY_EXCEPTION: u32 = 8;
const DEFAULT_SUBCATEGORY: u32 = 0;
const RESOURCE_TYPE_LIBRARY: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct PythonFrameCacheKey {
    func_ptr: *const u8,
    file_ptr: *const u8,
    lineno: i32,
    column: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct PythonSymbolCacheKey {
    func_ptr: *const u8,
    file_ptr: *const u8,
}

#[derive(Clone, Copy)]
struct CachedPythonSymbolValue {
    name_idx: u32,
    file_idx: u32,
    is_python: bool,
}

struct CachedPythonSymbolData {
    _func_name: Rc<str>,
    _file_name: Rc<str>,
    value: CachedPythonSymbolValue,
}

const CATEGORIES: &[(&str, &str)] = &[
    ("Other", "grey"),
    ("Python", "yellow"),
    ("Native", "blue"),
    ("GC", "orange"),
    ("GIL", "green"),
    ("CPU", "purple"),
    ("Code Type", "red"),
    ("Opcodes", "magenta"),
    ("Exception", "lightblue"),
];

fn platform_info() -> (&'static str, &'static str) {
    #[cfg(target_arch = "x86_64")]
    let arch = "x86_64";
    #[cfg(target_arch = "aarch64")]
    let arch = "aarch64";
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    let arch = "unknown";

    #[cfg(target_os = "linux")]
    let platform = "Linux";
    #[cfg(target_os = "macos")]
    let platform = "Darwin";
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let platform = "Unknown";

    (arch, platform)
}

fn write_categories(writer: &mut impl Write) -> std::io::Result<()> {
    write!(writer, r#""categories":["#)?;
    for (i, (name, color)) in CATEGORIES.iter().enumerate() {
        if i > 0 {
            write!(writer, ",")?;
        }
        write!(
            writer,
            r#"{{"name":"{name}","color":"{color}","subcategories":["Other"]}}"#
        )?;
    }
    write!(writer, r"],")?;
    Ok(())
}

#[derive(Clone, Debug, Default)]
pub struct GeckoOptions {
    pub skip_idle: bool,
    pub full_filenames: bool,
}

/// Collector that writes Firefox Profiler JSON output.
///
/// Invariant: snapshot/finalize must serialize from spool-backed passes and
/// must not assemble the full profile JSON or a thread's full sample history
/// in memory.
pub struct GeckoCollector {
    output_path: PathBuf,
    spool_dir: PathBuf,
    thread_spools: FxHashMap<u128, ThreadSampleSpool>,

    strings: StringTable,

    threads: FxHashMap<u128, ThreadData>,
    process_names: FxHashMap<i32, String>,
    /// Maps process_id -> thread_key of the main thread for that process.
    main_thread_keys: FxHashMap<i32, u128>,
    state_tracker: StateTracker,
    frame_data_buf: Vec<FrameData>,
    marker_buf: Vec<PendingMarker>,
    python_symbol_cache: FxHashMap<PythonSymbolCacheKey, CachedPythonSymbolData>,
    python_frame_cache: FxHashMap<PythonFrameCacheKey, FrameData>,
    last_python_symbol: Option<(PythonSymbolCacheKey, CachedPythonSymbolValue)>,
    last_python_frame: Option<(PythonFrameCacheKey, FrameData)>,

    start_timestamp_us: u64,
    start_time_ms: f64,
    sample_interval_ms: f64,
    last_sample_time_ms: f64,
    /// Like `last_sample_time_ms` but advanced for every sample, including
    /// dropped ones. Used by `finalize_markers` so trailing intervals close at
    /// the true run end even when the final samples are skipped.
    last_seen_time_ms: f64,
    sample_count: u64,
    options: GeckoOptions,
    filter_python_runtime: bool,
    hide_importlib: bool,
    opcode_labels: Option<Box<OpcodeLabels>>,
}

impl GeckoCollector {
    pub fn new(
        output: impl Into<PathBuf>,
        start_timestamp_us: u64,
        sample_interval_us: u64,
    ) -> io::Result<Self> {
        Self::with_options(
            output,
            start_timestamp_us,
            sample_interval_us,
            GeckoOptions::default(),
        )
    }

    /// # Errors
    /// Returns an I/O error if the spool output file cannot be created.
    pub fn with_options(
        output: impl Into<PathBuf>,
        start_timestamp_us: u64,
        sample_interval_us: u64,
        options: GeckoOptions,
    ) -> io::Result<Self> {
        let output_path = output.into();
        let spool_dir = sidecar_path(&output_path, "spool.d");
        let _ = std::fs::remove_dir_all(&spool_dir);
        std::fs::create_dir_all(&spool_dir)?;

        Ok(Self {
            output_path,
            spool_dir,
            thread_spools: FxHashMap::default(),
            strings: StringTable::new(),
            threads: FxHashMap::default(),
            process_names: FxHashMap::default(),
            main_thread_keys: FxHashMap::default(),
            state_tracker: StateTracker::default(),
            frame_data_buf: Vec::with_capacity(32),
            marker_buf: Vec::with_capacity(8),
            python_symbol_cache: FxHashMap::with_capacity_and_hasher(256, FxBuildHasher),
            python_frame_cache: FxHashMap::with_capacity_and_hasher(256, FxBuildHasher),
            last_python_symbol: None,
            last_python_frame: None,
            start_timestamp_us,
            // Microsecond timestamps converted to millisecond f64 for Gecko format
            start_time_ms: start_timestamp_us as f64 / 1000.0,
            sample_interval_ms: sample_interval_us as f64 / 1000.0,
            last_sample_time_ms: 0.0,
            last_seen_time_ms: 0.0,
            sample_count: 0,
            options,
            filter_python_runtime: false,
            hide_importlib: false,
            opcode_labels: None,
        })
    }

    fn get_or_create_thread_spool(
        &mut self,
        process_id: i32,
        tid: u64,
    ) -> io::Result<&mut ThreadSampleSpool> {
        let key = process_thread_key(process_id, tid);
        match self.thread_spools.entry(key) {
            std::collections::hash_map::Entry::Occupied(entry) => Ok(entry.into_mut()),
            std::collections::hash_map::Entry::Vacant(entry) => {
                Ok(entry.insert(ThreadSampleSpool::create(&self.spool_dir, key)?))
            }
        }
    }

    fn record_thread_sample(
        &mut self,
        process_id: i32,
        tid: u64,
        timestamp_us: u64,
        stack_idx: Option<u32>,
        status: ThreadStatus,
    ) -> io::Result<bool> {
        let spool = self.get_or_create_thread_spool(process_id, tid)?;
        spool.push_sample(
            timestamp_us,
            stack_idx,
            Self::should_coalesce_idle_sample(status),
        )
    }

    fn flush_thread_spools(&mut self) -> io::Result<()> {
        for spool in self.thread_spools.values_mut() {
            spool.flush_pending()?;
            spool.flush_writer()?;
        }
        Ok(())
    }

    fn cleanup_spool(&mut self) {
        self.thread_spools.clear();
        let _ = std::fs::remove_dir_all(&self.spool_dir);
    }

    fn for_each_thread_spool_record(
        spool: Option<&ThreadSampleSpool>,
        mut f: impl FnMut(SampleRecord) -> io::Result<()>,
    ) -> io::Result<usize> {
        let Some(spool) = spool else {
            return Ok(0);
        };

        let file = File::open(&spool.path)?;
        let mut reader = BufReader::with_capacity(SPOOL_BUF_CAPACITY, file);

        read_and_validate_magic(
            &mut reader,
            GECKO_THREAD_SPOOL_MAGIC,
            "invalid gecko thread spool header",
        )?;

        let mut count = 0usize;
        while let Some(delta_us) =
            read_u64_opt(&mut reader, "truncated gecko thread spool record (u64)")?
        {
            let raw_stack = read_i32(&mut reader)?;
            let weight = read_u64(&mut reader)?;
            let stack_idx = u32::try_from(raw_stack).ok();
            f(SampleRecord {
                delta_us,
                stack_idx,
                weight,
            })?;
            count += 1;
        }

        if let Some(pending) = spool.pending_sample {
            f(pending)?;
            count += 1;
        }

        Ok(count)
    }

    /// Set whether to filter Python runtime frames.
    #[must_use]
    pub fn with_filter_python_runtime(mut self, filter: bool) -> Self {
        self.filter_python_runtime = filter;
        self
    }

    /// Drop importlib bootstrap frames from collected stacks.
    #[must_use]
    pub fn with_hide_importlib(mut self, hide: bool) -> Self {
        self.hide_importlib = hide;
        self
    }

    /// Enable opcode frame expansion.
    #[must_use]
    pub fn with_opcode_names(mut self, labels: OpcodeLabels) -> Self {
        self.opcode_labels = Some(Box::new(labels));
        self
    }

    fn track_thread_status(
        &mut self,
        process_id: i32,
        tid: u64,
        status: ThreadStatus,
        current_time: f64,
    ) {
        self.last_seen_time_ms = self.last_seen_time_ms.max(current_time);
        let thread_key = process_thread_key(process_id, tid);
        let mut markers = std::mem::take(&mut self.marker_buf);
        self.state_tracker
            .process(thread_key, status, current_time, &mut markers);
        for m in markers.drain(..) {
            self.apply_pending_marker(m);
        }
        self.marker_buf = markers;
    }

    fn apply_pending_marker(&mut self, m: state::PendingMarker) {
        let name_idx = self.strings.intern_str(m.name);
        if let Some(thread) = self.threads.get_mut(&m.thread_key) {
            thread.add_marker(
                name_idx,
                m.start,
                m.end,
                m.category,
                MarkerData::StateTransition {
                    marker_type: m.marker_type,
                    duration: m.end - m.start,
                    tid: thread_id_from_key(m.thread_key),
                },
            );
        }
    }

    fn process_and_add_sample<'a>(
        &mut self,
        process_id: i32,
        tid: u64,
        timestamp_us: u64,
        time_ms: f64,
        frames: impl Iterator<Item = FrameRef<'a>>,
        status: ThreadStatus,
    ) -> io::Result<()> {
        // Create the thread entry before track_thread_status so its markers
        // (and finalize_markers' end-of-run markers) have somewhere to attach
        // even when every sample on this thread is filtered out.
        self.ensure_thread_entry(process_id, tid);
        self.track_thread_status(process_id, tid, status, time_ms);

        if self.should_skip_sample(status) {
            return Ok(());
        }

        let mut frame_data = std::mem::take(&mut self.frame_data_buf);
        let stack_hash = self.collect_frame_data_into(frames, &mut frame_data);
        let result = self.add_sample_with_stack_data(
            process_id,
            tid,
            timestamp_us,
            time_ms,
            StackData {
                frames: &frame_data,
                hash: stack_hash,
            },
            status,
        );
        self.frame_data_buf = frame_data;
        result
    }

    /// Insert the per-thread record if missing. Markers and Profiler swimlane
    /// visibility both require an entry, so we create it before any filter
    /// can decide to drop the sample.
    fn ensure_thread_entry(&mut self, process_id: i32, tid: u64) {
        let thread_key = process_thread_key(process_id, tid);
        let is_main = self.resolve_main_thread(process_id, tid, thread_key);
        let thread = self
            .threads
            .entry(thread_key)
            .or_insert_with(|| ThreadData::new(process_id, tid, is_main));
        if is_main {
            thread.is_main = true;
        }
    }

    fn add_sample_with_stack_data(
        &mut self,
        process_id: i32,
        tid: u64,
        timestamp_us: u64,
        time_ms: f64,
        stack: StackData<'_>,
        status: ThreadStatus,
    ) -> io::Result<()> {
        // Drop fully-filtered samples here: skipping last_sample_time_ms
        // along with sample_count keeps `interval = last/count` aligned, and
        // the thread entry is already in place so markers still attach.
        if stack.frames.is_empty() {
            return Ok(());
        }

        let thread_key = process_thread_key(process_id, tid);
        let thread = self
            .threads
            .get_mut(&thread_key)
            .expect("thread entry created by ensure_thread_entry");
        let stack_idx = Self::build_stack_idx(thread, stack.frames, stack.hash);

        let created_sample =
            self.record_thread_sample(process_id, tid, timestamp_us, stack_idx, status)?;
        if created_sample {
            // ensure_thread_entry guarantees the entry exists.
            self.threads.get_mut(&thread_key).unwrap().sample_len += 1;
        }

        // Advance the meta clock in lockstep with sample_count so dropped
        // samples don't stretch `interval = last_sample_time_ms / sample_count`.
        self.last_sample_time_ms = self.last_sample_time_ms.max(time_ms);
        self.sample_count += 1;
        Ok(())
    }

    fn replay_prepare_sample_status(
        &mut self,
        process_id: i32,
        tid: u64,
        timestamp_us: u64,
        status: ThreadStatus,
    ) -> bool {
        let elapsed_us = timestamp_us.saturating_sub(self.start_timestamp_us);
        let time_ms = elapsed_us as f64 / 1000.0;
        // Pre-create the thread entry so markers from track_thread_status
        // attach even when every surviving sample comes from a later batch.
        self.ensure_thread_entry(process_id, tid);
        self.track_thread_status(process_id, tid, status, time_ms);
        !self.should_skip_sample(status)
    }

    fn replay_collect_prepared_samples(
        &mut self,
        process_id: i32,
        tid: u64,
        frame_list: &FrameList,
        samples: &[ReplaySampleInfo],
    ) -> io::Result<()> {
        if samples.is_empty() {
            return Ok(());
        }

        let mut frame_data = std::mem::take(&mut self.frame_data_buf);
        let labels = self.opcode_labels.take();
        let stack_hash = if let Some(ref labels) = labels {
            self.collect_frame_data_into(
                labels.expand_stack(frame_list.iter_all()),
                &mut frame_data,
            )
        } else {
            self.collect_frame_data_into(frame_list.iter_all(), &mut frame_data)
        };
        self.opcode_labels = labels;

        let result = samples.iter().try_for_each(|sample| {
            let elapsed_us = sample.timestamp_us.saturating_sub(self.start_timestamp_us);
            let time_ms = elapsed_us as f64 / 1000.0;
            self.add_sample_with_stack_data(
                process_id,
                tid,
                elapsed_us,
                time_ms,
                StackData {
                    frames: &frame_data,
                    hash: stack_hash,
                },
                sample.status,
            )
        });
        self.frame_data_buf = frame_data;
        result
    }

    #[inline]
    fn should_skip_sample(&self, status: ThreadStatus) -> bool {
        self.options.skip_idle
            && !status.contains(ThreadStatus::HAS_GIL)
            && !status.contains(ThreadStatus::ON_CPU)
    }

    #[inline]
    fn should_coalesce_idle_sample(status: ThreadStatus) -> bool {
        !status.intersects(
            ThreadStatus::HAS_GIL
                | ThreadStatus::ON_CPU
                | ThreadStatus::UNKNOWN
                | ThreadStatus::GIL_REQUESTED
                | ThreadStatus::HAS_EXCEPTION
                | ThreadStatus::IN_GC,
        )
    }

    /// Determine whether the given thread is the main thread for its process.
    ///
    /// Two-tier heuristic:
    /// - On Linux, the main thread's TID equals the PID.  If we see
    ///   `tid == pid` (as unsigned 32-bit), that is authoritative and we
    ///   update the side-map, demoting any previously-tentative main thread
    ///   for this process in O(1).
    /// - Otherwise, the first thread seen for a process is tentatively
    ///   marked as main (recorded in `main_thread_keys`).
    fn resolve_main_thread(&mut self, process_id: i32, tid: u64, thread_key: u128) -> bool {
        let is_linux_main_thread = tid == u64::from(process_id as u32);

        if is_linux_main_thread {
            // Authoritative: demote the previous tentative main thread (if any)
            // using the side-map for O(1) lookup.
            if let Some(old_key) = self.main_thread_keys.insert(process_id, thread_key) {
                if old_key != thread_key {
                    if let Some(old_thread) = self.threads.get_mut(&old_key) {
                        old_thread.is_main = false;
                    }
                }
            }
            return true;
        }

        // If we already have a main thread for this process, this one is not main.
        if self.main_thread_keys.contains_key(&process_id) {
            return false;
        }

        // First thread seen for this process: tentatively mark as main.
        // We know main_thread_keys has no entry for this process (checked above),
        // so no thread has been designated main yet — mark this one.
        self.main_thread_keys.insert(process_id, thread_key);
        true
    }

    fn build_stack_idx(
        thread: &mut ThreadData,
        frame_data: &[FrameData],
        stack_hash: u64,
    ) -> Option<u32> {
        if let Some(stack_idx) = thread.cached_stack_idx(frame_data, stack_hash) {
            return stack_idx;
        }

        let mut prefix: Option<u32> = None;
        for fd in frame_data.iter().rev() {
            prefix = Some(match fd {
                FrameData::Python {
                    name_idx,
                    file_idx,
                    lineno,
                    column,
                    is_python,
                } => {
                    let col = (*column >= 0).then_some(*column);
                    thread.add_frame(
                        thread::GeckoFrameArgs {
                            name_idx: *name_idx,
                            file_idx: *file_idx,
                            resource_name_idx: *file_idx,
                            line: Some(*lineno),
                            column: col,
                            func_line: Some(*lineno),
                            func_column: None,
                            address: -1,
                            is_python: *is_python,
                        },
                        prefix,
                    )
                }
                FrameData::Native {
                    name_idx,
                    file_idx,
                    resource_idx,
                    line,
                    column,
                    function_start_line,
                    function_start_column,
                    address,
                } => thread.add_frame(
                    thread::GeckoFrameArgs {
                        name_idx: *name_idx,
                        file_idx: *file_idx,
                        resource_name_idx: *resource_idx,
                        line: *line,
                        column: *column,
                        func_line: *function_start_line,
                        func_column: *function_start_column,
                        address: *address,
                        is_python: false,
                    },
                    prefix,
                ),
            });
        }
        // Most samples reuse a small set of full stacks, so memoize the
        // completed stack index and skip rebuilding the chain on later hits.
        thread.cache_stack_idx(frame_data, stack_hash, prefix);
        prefix
    }

    fn collect_frame_data_into<'a>(
        &mut self,
        frames: impl Iterator<Item = FrameRef<'a>>,
        out: &mut Vec<FrameData>,
    ) -> u64 {
        out.clear();
        let (lower_bound, _) = frames.size_hint();
        out.reserve(lower_bound);
        let mut stack_hash = FNV_OFFSET_BASIS;

        let filters = crate::collectors::FrameFilters {
            python_runtime: self.filter_python_runtime,
            importlib: self.hide_importlib,
        };
        for frame_ref in frames {
            if filters.skip_frame(&frame_ref) {
                continue;
            }
            let frame_data = match frame_ref {
                FrameRef::Python(pf) => self.python_frame_data(pf),
                FrameRef::Native(nf) => self.native_frame_data(nf),
            };
            Self::update_stack_hash(&mut stack_hash, frame_data);
            out.push(frame_data);
        }
        stack_hash
    }

    #[inline]
    fn update_stack_hash(hash: &mut u64, frame_data: FrameData) {
        match frame_data {
            FrameData::Python {
                name_idx,
                file_idx,
                lineno,
                column,
                is_python,
            } => {
                Self::hash_u64(hash, 0);
                Self::hash_u64(hash, u64::from(name_idx));
                Self::hash_u64(hash, u64::from(file_idx));
                Self::hash_i32(hash, lineno);
                Self::hash_i32(hash, column);
                Self::hash_u64(hash, u64::from(is_python));
            }
            FrameData::Native {
                name_idx,
                file_idx,
                line,
                ..
            } => {
                Self::hash_u64(hash, 1);
                Self::hash_u64(hash, u64::from(name_idx));
                Self::hash_u64(hash, u64::from(file_idx));
                Self::hash_optional_i32(hash, line);
            }
        }
    }

    #[inline]
    fn hash_optional_i32(hash: &mut u64, value: Option<i32>) {
        match value {
            Some(v) => {
                Self::hash_u64(hash, 1);
                Self::hash_i32(hash, v);
            }
            None => Self::hash_u64(hash, 2),
        }
    }

    #[inline]
    fn hash_i32(hash: &mut u64, value: i32) {
        Self::hash_u64(hash, u64::from(value as u32));
    }

    #[inline]
    fn hash_u64(hash: &mut u64, value: u64) {
        *hash ^= value;
        *hash = hash.wrapping_mul(FNV_PRIME);
    }

    fn python_frame_data(&mut self, frame: &FrameInfo) -> FrameData {
        let key = PythonFrameCacheKey {
            func_ptr: Rc::as_ptr(&frame.func_name).cast::<u8>(),
            file_ptr: Rc::as_ptr(&frame.file_name).cast::<u8>(),
            lineno: frame.location.lineno,
            column: frame.location.column,
        };
        if let Some((last_key, last_frame)) = self.last_python_frame {
            if last_key == key {
                return last_frame;
            }
        }
        if let Some(cached) = self.python_frame_cache.get(&key) {
            self.last_python_frame = Some((key, *cached));
            return *cached;
        }

        let symbol_key = PythonSymbolCacheKey {
            func_ptr: key.func_ptr,
            file_ptr: key.file_ptr,
        };
        let cached_symbol = if self
            .last_python_symbol
            .is_some_and(|(k, _)| k == symbol_key)
        {
            self.last_python_symbol.unwrap().1
        } else if let Some(cached) = self.python_symbol_cache.get(&symbol_key) {
            self.last_python_symbol = Some((symbol_key, cached.value));
            cached.value
        } else {
            self.intern_python_symbol(frame, symbol_key)
        };

        let frame_data = FrameData::Python {
            name_idx: cached_symbol.name_idx,
            file_idx: cached_symbol.file_idx,
            lineno: frame.location.lineno,
            column: frame.location.column,
            is_python: cached_symbol.is_python,
        };
        self.python_frame_cache.insert(key, frame_data);
        self.last_python_frame = Some((key, frame_data));
        frame_data
    }

    fn intern_python_symbol(
        &mut self,
        frame: &FrameInfo,
        symbol_key: PythonSymbolCacheKey,
    ) -> CachedPythonSymbolValue {
        let name_idx = self.strings.intern(&frame.func_name);
        let file_idx = if self.options.full_filenames || frame.basename_start == 0 {
            self.strings.intern(&frame.file_name)
        } else {
            self.strings.intern_str(frame.basename())
        };

        let value = CachedPythonSymbolValue {
            name_idx,
            file_idx,
            // Any FrameRef::Python should retain Python categorization in Gecko,
            // including synthetic filenames like <frozen ...> and <string>.
            is_python: true,
        };
        self.python_symbol_cache.insert(
            symbol_key,
            CachedPythonSymbolData {
                _func_name: frame.func_name.clone(),
                _file_name: frame.file_name.clone(),
                value,
            },
        );
        self.last_python_symbol = Some((symbol_key, value));
        value
    }

    fn native_frame_data(&mut self, frame: &NativeFrame) -> FrameData {
        let (
            name_idx,
            file_idx,
            resource_idx,
            line,
            column,
            function_start_line,
            function_start_column,
            address,
        ) = if let Some(ref sym) = frame.symbol {
            let name_idx = self.strings.intern_str(&sym.name);
            let (resource_idx, file_idx) = if self.options.full_filenames {
                let resource_idx = self.strings.intern_str(&sym.module);
                let file_idx = if let Some(ref file) = sym.file {
                    self.strings.intern_str(file)
                } else {
                    resource_idx
                };
                (resource_idx, file_idx)
            } else {
                let module_basename = &sym.module[sym.module_basename_start as usize..];
                let resource_idx = self.strings.intern_str(module_basename);
                let file_idx = if let Some(ref file) = sym.file {
                    self.strings
                        .intern_str(&file[sym.file_basename_start as usize..])
                } else {
                    resource_idx
                };
                (resource_idx, file_idx)
            };
            // Native line numbers (u32 from DWARF/MachO) won't exceed i32::MAX
            let line = sym.line.map(|l| l as i32);
            let column = sym.column.map(|c| c as i32);
            let function_start_line = sym.function_start_line.map(|l| l as i32);
            let function_start_column = sym.function_start_column.map(|c| c as i32);
            let address = i32::try_from(sym.offset).unwrap_or(-1);
            (
                name_idx,
                file_idx,
                resource_idx,
                line,
                column,
                function_start_line,
                function_start_column,
                address,
            )
        } else {
            let name = unknown_pc_name(frame.pc);
            let name_idx = self.strings.intern_str(&name);
            let file_idx = self.strings.intern_str("<unknown>");
            (name_idx, file_idx, file_idx, None, None, None, None, -1)
        };

        FrameData::Native {
            name_idx,
            file_idx,
            resource_idx,
            line,
            column,
            function_start_line,
            function_start_column,
            address,
        }
    }

    fn finalize_markers(&mut self) {
        let pending = self.state_tracker.finalize(self.last_seen_time_ms);
        for m in pending {
            self.apply_pending_marker(m);
        }
    }

    fn write_json(&self, writer: &mut impl Write) -> std::io::Result<()> {
        self.write_meta(writer)?;
        write!(writer, r#""libs":[],"#)?;
        self.write_threads(writer)?;
        write!(writer, r#""pages":[],"#)?;
        self.write_shared(writer)?;
        write!(writer, r"}}")?;
        Ok(())
    }

    fn write_meta(&self, writer: &mut impl Write) -> std::io::Result<()> {
        let interval = if self.sample_count > 0 && self.last_sample_time_ms > 0.0 {
            // Sample count converted to f64 for interval calculation
            {
                self.last_sample_time_ms / self.sample_count as f64
            }
        } else {
            self.sample_interval_ms
        };

        let (arch, platform) = platform_info();
        let cpu_count = std::thread::available_parallelism()
            .map(std::num::NonZero::get)
            .unwrap_or(1);

        write!(writer, r#"{{"meta":{{"interval":{interval},"#)?;
        write!(writer, r#""startTime":{},"#, self.start_time_ms)?;
        write!(writer, r#""abi":"{arch}","#)?;
        write!(writer, r#""misc":"Python profiler","#)?;
        write!(writer, r#""oscpu":"{arch}","#)?;
        write!(writer, r#""platform":"{platform}","#)?;
        write!(writer, r#""processType":0,"#)?;

        write_categories(writer)?;

        write!(writer, r#""stackwalk":0,"#)?;
        write!(writer, r#""toolkit":"","#)?;
        write!(writer, r#""version":{GECKO_FORMAT_VERSION},"#)?;
        write!(
            writer,
            r#""preprocessedProfileVersion":{GECKO_PREPROCESSED_VERSION},"#
        )?;
        write!(writer, r#""appBuildID":"","#)?;
        write!(writer, r#""physicalCPUs":{cpu_count},"#)?;
        write!(writer, r#""logicalCPUs":{cpu_count},"#)?;
        write!(writer, r#""CPUName":"","#)?;
        write!(writer, r#""product":"Python","#)?;
        write!(writer, r#""symbolicated":true,"#)?;

        Self::write_marker_schema(writer)?;
        write!(writer, r",")?;

        write!(writer, r#""importedFrom":"Chronon Sampling Profiler","#)?;
        write!(
            writer,
            r#""extensions":{{"id":[],"name":[],"baseURL":[],"length":0}}"#
        )?;
        write!(writer, r"}},")?;

        Ok(())
    }

    fn write_threads(&self, writer: &mut impl Write) -> std::io::Result<()> {
        write!(writer, r#""threads":["#)?;
        let mut threads: Vec<_> = self.threads.values().collect();
        threads.sort_unstable_by_key(|thread| (thread.pid, !thread.is_main, thread.tid));

        let mut first_thread = true;
        for thread in threads {
            if !first_thread {
                write!(writer, ",")?;
            }
            first_thread = false;
            self.write_thread(
                writer,
                thread,
                self.thread_spools
                    .get(&process_thread_key(thread.pid, thread.tid)),
            )?;
        }
        write!(writer, r"],")?;
        Ok(())
    }

    fn write_shared(&self, writer: &mut impl Write) -> std::io::Result<()> {
        write!(writer, r#""shared":{{"stringArray":["#)?;
        for (i, s) in self.strings.strings.iter().enumerate() {
            if i > 0 {
                write!(writer, ",")?;
            }
            writer.write_all(b"\"")?;
            write_escaped_json(writer, s)?;
            writer.write_all(b"\"")?;
        }
        write!(writer, r"],")?;
        write!(
            writer,
            r#""sources":{{"length":0,"uuid":[],"filename":[]}}"#
        )?;
        write!(writer, r"}}")?;
        Ok(())
    }

    fn write_marker_schema(writer: &mut impl Write) -> std::io::Result<()> {
        write!(writer, r#""markerSchema":[]"#)?;
        Ok(())
    }

    fn write_thread(
        &self,
        writer: &mut impl Write,
        thread: &ThreadData,
        spool: Option<&ThreadSampleSpool>,
    ) -> std::io::Result<()> {
        let process_name = self
            .process_names
            .get(&thread.pid)
            .map_or("Process", String::as_str);
        write!(writer, r#"{{"name":""#)?;
        if thread.is_main {
            Self::write_process_display_name(writer, process_name, thread.pid)?;
        } else {
            write_escaped_json(writer, &thread.name)?;
        }
        write!(writer, r#"","#)?;
        write!(writer, r#""isMainThread":{},"#, thread.is_main)?;
        write!(writer, r#""processStartupTime":0,"#)?;
        write!(writer, r#""processShutdownTime":null,"#)?;
        write!(writer, r#""registerTime":0,"#)?;
        write!(writer, r#""unregisterTime":null,"#)?;
        write!(writer, r#""pausedRanges":[],"#)?;
        write!(writer, r#""pid":"{}","#, thread.pid)?;
        write!(writer, r#""tid":{},"#, thread.tid)?;
        write!(writer, r#""processType":"default","#)?;
        write!(writer, r#""processName":""#)?;
        Self::write_process_display_name(writer, process_name, thread.pid)?;
        write!(writer, r#"","#)?;

        Self::write_samples_table(writer, thread.sample_len, spool)?;
        Self::write_stack_table(writer, thread)?;
        Self::write_frame_table(writer, thread)?;
        Self::write_func_table(writer, thread)?;
        Self::write_resource_table(writer, thread)?;

        write!(
            writer,
            r#""nativeSymbols":{{"libIndex":[],"address":[],"name":[],"functionSize":[],"length":0}},"#
        )?;

        Self::write_markers_table(writer, thread)?;

        Ok(())
    }

    fn write_samples_table(
        writer: &mut impl Write,
        sample_len: usize,
        spool: Option<&ThreadSampleSpool>,
    ) -> std::io::Result<()> {
        write!(writer, r#""samples":{{"stack":["#)?;
        let mut first_stack = true;
        let delta_sidecar = spool.map(|spool| sidecar_path(&spool.path, "time_deltas.json"));
        let weight_sidecar = spool
            .filter(|spool| spool.has_non_default_weight)
            .map(|spool| sidecar_path(&spool.path, "weights.json"));
        let mut delta_writer = match delta_sidecar.as_ref() {
            Some(path) => Some(BufWriter::with_capacity(
                SPOOL_BUF_CAPACITY,
                File::create(path)?,
            )),
            None => None,
        };
        let mut weight_writer = match weight_sidecar.as_ref() {
            Some(path) => Some(BufWriter::with_capacity(
                SPOOL_BUF_CAPACITY,
                File::create(path)?,
            )),
            None => None,
        };
        let mut first_delta = true;
        let mut first_weight = true;
        let actual_len = Self::for_each_thread_spool_record(spool, |record| {
            if !first_stack {
                write!(writer, ",")?;
            }
            first_stack = false;
            match record.stack_idx {
                Some(v) => write!(writer, "{v}")?,
                None => writer.write_all(b"null")?,
            }

            if let Some(delta_writer) = delta_writer.as_mut() {
                if !first_delta {
                    write!(delta_writer, ",")?;
                }
                first_delta = false;
                Self::write_millis_from_us(delta_writer, record.delta_us)?;
            }

            if let Some(weight_writer) = weight_writer.as_mut() {
                if !first_weight {
                    write!(weight_writer, ",")?;
                }
                first_weight = false;
                write!(weight_writer, "{}", record.weight)?;
            }

            Ok(())
        })?;

        if let Some(delta_writer) = delta_writer.as_mut() {
            delta_writer.flush()?;
        }
        if let Some(weight_writer) = weight_writer.as_mut() {
            weight_writer.flush()?;
        }

        write!(writer, r#"],"timeDeltas":["#)?;
        if let Some(path) = delta_sidecar.as_ref() {
            stream_file(writer, path)?;
            remove_file_quiet(path);
        }

        if let Some(path) = weight_sidecar.as_ref() {
            write!(writer, r#"],"weight":["#)?;
            stream_file(writer, path)?;
            write!(writer, "]")?;
            remove_file_quiet(path);
        } else {
            write!(writer, r#"],"weight":null"#)?;
        }

        debug_assert_eq!(
            actual_len, sample_len,
            "spool records vs sample_len mismatch"
        );
        write!(
            writer,
            r#","weightType":"samples","length":{actual_len}}},"#
        )?;
        Ok(())
    }

    #[inline]
    fn write_millis_from_us(writer: &mut impl Write, micros: u64) -> io::Result<()> {
        let whole = micros / 1000;
        let frac = micros % 1000;
        if frac == 0 {
            write!(writer, "{whole}")
        } else if frac.is_multiple_of(100) {
            write!(writer, "{whole}.{}", frac / 100)
        } else if frac.is_multiple_of(10) {
            write!(writer, "{whole}.{:02}", frac / 10)
        } else {
            write!(writer, "{whole}.{frac:03}")
        }
    }

    fn write_stack_table(writer: &mut impl Write, thread: &ThreadData) -> std::io::Result<()> {
        write!(writer, r#""stackTable":{{"frame":["#)?;
        write_u32_array(writer, &thread.stack_frames)?;
        write!(writer, r#"],"category":["#)?;
        write_u32_array(writer, &thread.stack_categories)?;
        write!(writer, r#"],"subcategory":["#)?;
        write_repeated_u32(writer, DEFAULT_SUBCATEGORY, thread.stack_frames.len())?;
        write!(writer, r#"],"prefix":["#)?;
        write_option_u32_array(writer, &thread.stack_prefixes)?;
        write!(writer, r#"],"length":{}}},"#, thread.stack_frames.len())?;
        Ok(())
    }

    fn write_frame_table(writer: &mut impl Write, thread: &ThreadData) -> std::io::Result<()> {
        let frame_count = thread.frame_funcs.len();
        write!(writer, r#""frameTable":{{"address":["#)?;
        write_i32_array(writer, &thread.frame_addresses)?;
        write!(writer, r#"],"inlineDepth":["#)?;
        write_repeated_u32(writer, 0, frame_count)?;
        write!(writer, r#"],"category":["#)?;
        write_u32_array(writer, &thread.frame_categories)?;
        write!(writer, r#"],"subcategory":["#)?;
        write_repeated_u32(writer, DEFAULT_SUBCATEGORY, frame_count)?;
        write!(writer, r#"],"func":["#)?;
        write_u32_array(writer, &thread.frame_funcs)?;
        write!(writer, r#"],"nativeSymbol":["#)?;
        write_null_array(writer, frame_count)?;
        write!(writer, r#"],"innerWindowID":["#)?;
        write_null_array(writer, frame_count)?;
        write!(writer, r#"],"implementation":["#)?;
        write_null_array(writer, frame_count)?;
        write!(writer, r#"],"line":["#)?;
        write_option_i32_array(writer, &thread.frame_lines)?;
        write!(writer, r#"],"column":["#)?;
        write_option_i32_array(writer, &thread.frame_columns)?;
        write!(writer, r#"],"optimizations":["#)?;
        write_null_array(writer, frame_count)?;
        write!(writer, r#"],"length":{frame_count}}},"#)?;
        Ok(())
    }

    fn write_func_table(writer: &mut impl Write, thread: &ThreadData) -> std::io::Result<()> {
        let func_count = thread.func_names.len();
        write!(writer, r#""funcTable":{{"name":["#)?;
        write_u32_array(writer, &thread.func_names)?;
        write!(writer, r#"],"isJS":["#)?;
        write_bool_array(writer, &thread.func_is_js)?;
        write!(writer, r#"],"relevantForJS":["#)?;
        write_bool_array(writer, &thread.func_is_js)?;
        write!(writer, r#"],"resource":["#)?;
        write_option_u32_array(writer, &thread.func_resources)?;
        write!(writer, r#"],"fileName":["#)?;
        write_option_u32_array(writer, &thread.func_filenames)?;
        write!(writer, r#"],"lineNumber":["#)?;
        write_option_i32_array(writer, &thread.func_line_numbers)?;
        write!(writer, r#"],"columnNumber":["#)?;
        write_option_i32_array(writer, &thread.func_column_numbers)?;
        write!(writer, r#"],"length":{func_count}}},"#)?;
        Ok(())
    }

    fn write_resource_table(writer: &mut impl Write, thread: &ThreadData) -> std::io::Result<()> {
        let resource_count = thread.resource_names.len();
        write!(writer, r#""resourceTable":{{"lib":["#)?;
        write_null_array(writer, resource_count)?;
        write!(writer, r#"],"name":["#)?;
        write_u32_array(writer, &thread.resource_names)?;
        write!(writer, r#"],"host":["#)?;
        write_null_array(writer, resource_count)?;
        write!(writer, r#"],"type":["#)?;
        write_u32_array(writer, &thread.resource_types)?;
        write!(writer, r#"],"length":{resource_count}}},"#)?;
        Ok(())
    }

    fn write_markers_table(writer: &mut impl Write, thread: &ThreadData) -> std::io::Result<()> {
        write!(writer, r#""markers":{{"name":["#)?;
        write_u32_array(writer, &thread.marker_names)?;
        write!(writer, r#"],"startTime":["#)?;
        write_f64_array(writer, &thread.marker_start_times)?;
        write!(writer, r#"],"endTime":["#)?;
        write_f64_array(writer, &thread.marker_end_times)?;
        write!(writer, r#"],"phase":["#)?;
        write_u32_array(writer, &thread.marker_phases)?;
        write!(writer, r#"],"category":["#)?;
        write_u32_array(writer, &thread.marker_categories)?;
        write!(writer, r#"],"data":["#)?;
        for (i, data) in thread.marker_data.iter().enumerate() {
            if i > 0 {
                write!(writer, ",")?;
            }
            Self::write_marker_data(writer, data)?;
        }
        write!(writer, r#"],"length":{}}}}}"#, thread.marker_names.len())?;
        Ok(())
    }

    fn write_marker_data(writer: &mut impl Write, data: &MarkerData) -> std::io::Result<()> {
        match data {
            MarkerData::StateTransition {
                marker_type,
                duration,
                tid,
            } => {
                write!(
                    writer,
                    r#"{{"type":"{marker_type}","duration":{duration},"tid":{tid}}}"#
                )?;
            }
        }
        Ok(())
    }

    fn write_process_display_name(
        writer: &mut impl Write,
        process_name: &str,
        pid: i32,
    ) -> io::Result<()> {
        write_escaped_json(writer, process_name)?;
        write!(writer, " ({pid})")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameData {
    Python {
        name_idx: u32,
        file_idx: u32,
        lineno: i32,
        column: i32,
        is_python: bool,
    },
    Native {
        name_idx: u32,
        file_idx: u32,
        resource_idx: u32,
        line: Option<i32>,
        column: Option<i32>,
        function_start_line: Option<i32>,
        function_start_column: Option<i32>,
        address: i32,
    },
}

impl Collector for GeckoCollector {
    fn collect(
        &mut self,
        process_id: i32,
        thread_id: u64,
        timestamp_us: u64,
        frame_list: &FrameList,
        status: ThreadStatus,
    ) -> io::Result<()> {
        let elapsed_us = timestamp_us.saturating_sub(self.start_timestamp_us);
        // Microsecond timestamps converted to millisecond f64 for Gecko metadata and markers.
        let time_ms = elapsed_us as f64 / 1000.0;
        let labels = self.opcode_labels.take();
        let result = if let Some(ref labels) = labels {
            self.process_and_add_sample(
                process_id,
                thread_id,
                elapsed_us,
                time_ms,
                labels.expand_stack(frame_list.iter_all()),
                status,
            )
        } else {
            self.process_and_add_sample(
                process_id,
                thread_id,
                elapsed_us,
                time_ms,
                frame_list.iter_all(),
                status,
            )
        };
        self.opcode_labels = labels;
        result
    }

    fn snapshot(&mut self, output: &str) -> io::Result<()> {
        if self.threads.is_empty() || self.sample_count == 0 {
            return Ok(());
        }

        self.flush_thread_spools()?;

        let snap_path = PathBuf::from(output);
        let tmp_path = sidecar_path(&snap_path, "snap.tmp");
        remove_file_quiet(&tmp_path);

        let file = File::create(&tmp_path)?;
        let mut writer = BufWriter::with_capacity(SPOOL_BUF_CAPACITY, file);
        self.write_json(&mut writer)?;
        writer.flush()?;
        drop(writer);

        std::fs::rename(&tmp_path, &snap_path)?;
        Ok(())
    }

    fn finish(self: Box<Self>, _output: &str) -> std::io::Result<()> {
        let mut this = *self;
        if this.threads.is_empty() {
            remove_file_quiet(&this.output_path);
            this.cleanup_spool();
            return Ok(());
        }

        this.finalize_markers();
        this.flush_thread_spools()?;

        if this.sample_count == 0 {
            remove_file_quiet(&this.output_path);
            this.cleanup_spool();
            return Ok(());
        }

        let final_path = sidecar_path(&this.output_path, "final.tmp");
        remove_file_quiet(&final_path);

        let file = File::create(&final_path)?;
        let mut writer = BufWriter::with_capacity(SPOOL_BUF_CAPACITY, file);
        this.write_json(&mut writer)?;
        writer.flush()?;
        drop(writer);

        std::fs::rename(&final_path, &this.output_path)?;
        this.cleanup_spool();

        Ok(())
    }

    fn set_process_name(&mut self, process_id: i32, process_name: &str) {
        super::utils::insert_process_name(&mut self.process_names, process_id, process_name);
    }

    fn set_opcode_labels(&mut self, opcode_labels: Option<OpcodeLabels>) {
        self.opcode_labels = opcode_labels.map(Box::new);
    }

    fn replay_prepare_sample(
        &mut self,
        process_id: i32,
        thread_id: u64,
        timestamp_us: u64,
        status: ThreadStatus,
    ) -> io::Result<bool> {
        Ok(self.replay_prepare_sample_status(process_id, thread_id, timestamp_us, status))
    }

    fn replay_collect_prepared(
        &mut self,
        process_id: i32,
        thread_id: u64,
        frame_list: &FrameList,
        samples: &[ReplaySampleInfo],
    ) -> io::Result<()> {
        self.replay_collect_prepared_samples(process_id, thread_id, frame_list, samples)
    }

    fn sample_count(&self) -> u64 {
        self.sample_count
    }
}

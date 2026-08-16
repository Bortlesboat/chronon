//! Collector for Firefox Profiler JSON output.

mod frames;
mod replay;
mod samples;
mod serialize;
mod state;
mod strings;
mod thread;
mod write;

macro_rules! index_type {
    ($($name:ident),+ $(,)?) => {
        $(
            #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
            pub(super) struct $name(u32);

            impl $name {
                fn from_len(len: usize) -> io::Result<Self> {
                    u32::try_from(len)
                        .map(Self)
                        .map_err(|_| io::Error::other("Gecko table index exceeds u32::MAX"))
                }
            }

            impl From<$name> for u32 {
                fn from(value: $name) -> Self {
                    value.0
                }
            }

            impl From<$name> for u64 {
                fn from(value: $name) -> Self {
                    u64::from(value.0)
                }
            }

            impl std::fmt::Display for $name {
                fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    self.0.fmt(f)
                }
            }
        )+
    };
}

index_type!(StringIdx, FuncIdx, FrameIdx, StackIdx, ResourceIdx);

use rustc_hash::FxHashMap;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use chronon_unwind::FrameList;
use chronon_unwind::ThreadStatus;

use super::capture::{write_capture_metadata_json, CaptureMetadata, ProcessNames};
use super::json::{write_escaped_json, Separator};
use super::output_fs::{remove_file_quiet, sidecar_path, stream_file, write_atomic};
use super::prepared_replay::ReplayStrategy;
use super::spool::{SpoolDir, ThreadSpool, IO_BUF_CAPACITY};
use super::thread_key::ThreadKey;
use super::{Collector, FrameFilters, OpcodeLabels, PreparedStackId, ReplaySampleInfo, SampleRun};

use frames::FrameData;
use samples::{GeckoThread, SampleRecord};
use state::{PendingMarker as InternalPendingMarker, FINAL_MARKER_NAMES};
use strings::StringTable as InternalStringTable;
use thread::{MarkerData as InternalMarkerData, ThreadData as InternalThreadData};
use write::{write_display_array, write_option_display_array, write_repeated};

const GECKO_FORMAT_VERSION: u32 = 32;
const GECKO_PREPROCESSED_VERSION: u32 = 57;
const DEFAULT_SUBCATEGORY: u32 = 0;
const RESOURCE_TYPE_LIBRARY: u32 = 1;

macro_rules! gecko_categories {
    ($($variant:ident = $index:literal => ($name:literal, $color:literal)),+ $(,)?) => {
        /// Category discriminants are indices into the serialized Gecko category list.
        #[repr(u32)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        enum Category {
            $($variant = $index),+
        }

        impl Category {
            const ALL: &'static [Self] = &[$(Self::$variant),+];

            const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name),+
                }
            }

            const fn color(self) -> &'static str {
                match self {
                    $(Self::$variant => $color),+
                }
            }
        }
    };
}

gecko_categories! {
    Other = 0 => ("Other", "grey"),
    Python = 1 => ("Python", "yellow"),
    Native = 2 => ("Native", "blue"),
    Gc = 3 => ("GC", "orange"),
    Gil = 4 => ("GIL", "green"),
    Cpu = 5 => ("CPU", "purple"),
    CodeType = 6 => ("Code Type", "red"),
    Opcodes = 7 => ("Opcodes", "magenta"),
    Exception = 8 => ("Exception", "lightblue"),
    Kernel = 9 => ("Kernel", "brown"),
}

impl std::fmt::Display for Category {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", *self as u32)
    }
}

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
    for (i, category) in Category::ALL.iter().copied().enumerate() {
        debug_assert_eq!(i, category as usize);
        if i > 0 {
            write!(writer, ",")?;
        }
        let name = category.name();
        let color = category.color();
        write!(
            writer,
            r#"{{"name":"{name}","color":"{color}","subcategories":["Other"]}}"#
        )?;
    }
    write!(writer, r"],")?;
    Ok(())
}

#[derive(Default)]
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

    strings: InternalStringTable,

    threads: FxHashMap<ThreadKey, GeckoThread>,
    spool_dir: SpoolDir,
    /// Maps process_id -> thread_key of the main thread for that process.
    main_thread_keys: FxHashMap<i32, ThreadKey>,
    frame_data_buf: Vec<FrameData>,
    marker_buf: Vec<InternalPendingMarker>,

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
    filters: FrameFilters,
    opcode_labels: Option<Rc<OpcodeLabels>>,
    capture_metadata: CaptureMetadata,
    process_names: ProcessNames,
}

impl GeckoCollector {
    /// # Errors
    /// Returns an I/O error if the spool output file cannot be created.
    pub fn with_options(
        output: impl Into<PathBuf>,
        start_timestamp_us: u64,
        sample_interval_us: super::SampleInterval,
        options: GeckoOptions,
    ) -> io::Result<Self> {
        let output_path = output.into();
        let spool_dir = SpoolDir::create(&output_path)?;

        Ok(Self {
            output_path,
            spool_dir,
            strings: InternalStringTable::new(),
            threads: FxHashMap::default(),
            main_thread_keys: FxHashMap::default(),
            frame_data_buf: Vec::with_capacity(32),
            marker_buf: Vec::with_capacity(8),
            start_timestamp_us,
            // Microsecond timestamps converted to millisecond f64 for Gecko format
            start_time_ms: start_timestamp_us as f64 / 1000.0,
            sample_interval_ms: super::effective_sample_interval_us(sample_interval_us) as f64
                / 1000.0,
            last_sample_time_ms: 0.0,
            last_seen_time_ms: 0.0,
            sample_count: 0,
            options,
            filters: FrameFilters::default(),
            opcode_labels: None,
            capture_metadata: CaptureMetadata::default(),
            process_names: ProcessNames::default(),
        })
    }

    fn flush_thread_spools(&mut self) -> io::Result<()> {
        for thread in self.threads.values_mut() {
            if let Some(spool) = thread.spool.as_mut() {
                spool.flush()?;
            }
        }
        Ok(())
    }

    super::frame_filter_builders!(opcodes);

    fn observe_thread_status(
        &mut self,
        process_id: i32,
        tid: u64,
        status: ThreadStatus,
        current_time: f64,
    ) -> io::Result<()> {
        self.last_seen_time_ms = self.last_seen_time_ms.max(current_time);
        let thread_key = ThreadKey::new(process_id, tid);
        let is_main = self.resolve_main_thread(process_id, tid, thread_key);
        let thread = self
            .threads
            .entry(thread_key)
            .or_insert_with(|| GeckoThread::new(process_id, tid, is_main));
        if is_main {
            thread.data.is_main = true;
        }

        let mut markers = std::mem::take(&mut self.marker_buf);
        thread.state.process(status, current_time, &mut markers);
        Self::append_pending_markers(
            &mut self.strings,
            thread_key,
            &mut thread.data,
            &mut markers,
        )?;
        self.marker_buf = markers;
        Ok(())
    }

    fn append_pending_markers(
        strings: &mut InternalStringTable,
        thread_key: ThreadKey,
        thread: &mut InternalThreadData,
        markers: &mut Vec<InternalPendingMarker>,
    ) -> io::Result<()> {
        for marker in markers.drain(..) {
            let name_idx = strings.intern_str(marker.name)?;
            thread.add_marker(
                name_idx,
                marker.start,
                marker.end,
                marker.category,
                InternalMarkerData {
                    marker_type: marker.marker_type,
                    duration: marker.end - marker.start,
                    tid: thread_key.tid(),
                },
            )?;
        }
        Ok(())
    }

    fn process_and_add_sample(
        &mut self,
        process_id: i32,
        tid: u64,
        timestamp_us: u64,
        time_ms: f64,
        frame_list: &FrameList,
        status: ThreadStatus,
    ) -> io::Result<()> {
        self.observe_thread_status(process_id, tid, status, time_ms)?;

        if self.should_skip_sample(status) {
            return Ok(());
        }

        let mut frame_data = std::mem::take(&mut self.frame_data_buf);
        let result = self
            .collect_frame_list_data(frame_list, &mut frame_data)
            .and_then(|()| {
                self.add_sample_with_stack_data(
                    process_id,
                    tid,
                    timestamp_us,
                    time_ms,
                    &frame_data,
                    status,
                )
            });
        self.frame_data_buf = frame_data;
        result
    }

    fn add_sample_with_stack_data(
        &mut self,
        process_id: i32,
        tid: u64,
        timestamp_us: u64,
        time_ms: f64,
        frame_data: &[FrameData],
        status: ThreadStatus,
    ) -> io::Result<()> {
        // Drop fully-filtered samples here: skipping last_sample_time_ms
        // along with sample_count keeps `interval = last/count` aligned, and
        // the thread entry is already in place so markers still attach.
        if frame_data.is_empty() {
            return Ok(());
        }

        let thread_key = ThreadKey::new(process_id, tid);
        let stack_idx = {
            let thread = self
                .threads
                .get_mut(&thread_key)
                .ok_or_else(|| io::Error::other("thread state was not initialized"))?;
            Self::build_stack_idx(&mut thread.data, frame_data.iter())?
        };
        self.add_sample_with_stack_idx(thread_key, timestamp_us, time_ms, stack_idx, status)
    }

    fn add_sample_with_stack_idx(
        &mut self,
        thread_key: ThreadKey,
        timestamp_us: u64,
        time_ms: f64,
        stack_idx: Option<StackIdx>,
        status: ThreadStatus,
    ) -> io::Result<()> {
        let thread = self
            .threads
            .get_mut(&thread_key)
            .ok_or_else(|| io::Error::other("thread state was not initialized"))?;
        let created_sample = thread.push_sample(
            &self.spool_dir,
            thread_key,
            timestamp_us,
            stack_idx,
            Self::should_coalesce_idle_sample(status),
        )?;
        if created_sample {
            thread.data.sample_len += 1;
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
    ) -> io::Result<bool> {
        let elapsed_us = timestamp_us.saturating_sub(self.start_timestamp_us);
        let time_ms = elapsed_us as f64 / 1000.0;
        self.observe_thread_status(process_id, tid, status, time_ms)?;
        Ok(!self.should_skip_sample(status))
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
        let result = self
            .collect_frame_list_data(frame_list, &mut frame_data)
            .and_then(|()| {
                samples.iter().try_for_each(|sample| {
                    let elapsed_us = sample.timestamp_us.saturating_sub(self.start_timestamp_us);
                    let time_ms = elapsed_us as f64 / 1000.0;
                    self.add_sample_with_stack_data(
                        process_id,
                        tid,
                        elapsed_us,
                        time_ms,
                        &frame_data,
                        sample.status,
                    )
                })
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
    fn resolve_main_thread(&mut self, process_id: i32, tid: u64, thread_key: ThreadKey) -> bool {
        let is_linux_main_thread = tid == u64::from(process_id as u32);

        if is_linux_main_thread {
            // Authoritative: demote the previous tentative main thread (if any)
            // using the side-map for O(1) lookup.
            if let Some(old_key) = self.main_thread_keys.insert(process_id, thread_key) {
                if old_key != thread_key {
                    if let Some(old_thread) = self.threads.get_mut(&old_key) {
                        old_thread.data.is_main = false;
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

    fn finalize_markers(&mut self) -> io::Result<()> {
        let mut thread_keys: Vec<_> = self.threads.keys().copied().collect();
        thread_keys.sort_unstable();
        let mut markers = std::mem::take(&mut self.marker_buf);
        let mut finalized = Vec::with_capacity(thread_keys.len());

        let mut present = [false; FINAL_MARKER_NAMES.len()];
        for thread_key in &thread_keys {
            let Some(thread) = self.threads.get(thread_key) else {
                continue;
            };
            thread.state.finalize(self.last_seen_time_ms, &mut markers);
            for marker in &markers {
                let marker_index = FINAL_MARKER_NAMES
                    .iter()
                    .position(|name| *name == marker.name);
                debug_assert!(marker_index.is_some());
                if let Some(marker_index) = marker_index {
                    present[marker_index] = true;
                }
            }
            finalized.push((*thread_key, std::mem::take(&mut markers)));
        }
        for (name, present) in FINAL_MARKER_NAMES.into_iter().zip(present) {
            if present {
                self.strings.intern_str(name)?;
            }
        }

        for (thread_key, mut markers) in finalized {
            let Some(thread) = self.threads.get_mut(&thread_key) else {
                continue;
            };
            Self::append_pending_markers(
                &mut self.strings,
                thread_key,
                &mut thread.data,
                &mut markers,
            )?;
        }
        self.marker_buf = markers;
        Ok(())
    }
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
        self.process_and_add_sample(
            process_id, thread_id, elapsed_us, time_ms, frame_list, status,
        )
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
        let last_timestamp_us = run
            .last_timestamp_us
            .saturating_sub(self.start_timestamp_us);
        if run.last_timestamp_us != run.first_timestamp_us {
            self.observe_thread_status(
                process_id,
                thread_id,
                run.status,
                last_timestamp_us as f64 / 1000.0,
            )?;
        }
        if run.count == 1 || self.sample_count == previous_count {
            return Ok(());
        }
        let thread = self
            .threads
            .get_mut(&ThreadKey::new(process_id, thread_id))
            .ok_or_else(|| io::Error::other("Gecko run has no thread"))?;
        thread.extend_last_sample(last_timestamp_us, run.count - 1)?;
        self.last_sample_time_ms = self
            .last_sample_time_ms
            .max(last_timestamp_us as f64 / 1000.0);
        self.sample_count = self.sample_count.saturating_add(run.count - 1);
        Ok(())
    }

    fn snapshot(&mut self, output: &str) -> io::Result<()> {
        if self.threads.is_empty() || self.sample_count == 0 {
            return Ok(());
        }

        self.flush_thread_spools()?;

        write_atomic(Path::new(output), "snap.tmp", IO_BUF_CAPACITY, |writer| {
            self.write_json(writer)
        })
    }

    fn finish(self: Box<Self>, _output: &str) -> std::io::Result<()> {
        let mut this = *self;
        if this.threads.is_empty() {
            remove_file_quiet(&this.output_path);
            return Ok(());
        }

        this.finalize_markers()?;
        this.flush_thread_spools()?;

        if this.sample_count == 0 {
            remove_file_quiet(&this.output_path);
            return Ok(());
        }

        write_atomic(&this.output_path, "final.tmp", IO_BUF_CAPACITY, |writer| {
            this.write_json(writer)
        })?;

        Ok(())
    }

    fn set_capture_metadata(&mut self, metadata: &CaptureMetadata) {
        self.process_names = metadata.process_names();
        self.capture_metadata = metadata.clone();
    }

    fn set_opcode_labels(&mut self, opcode_labels: Option<OpcodeLabels>) {
        self.opcode_labels = opcode_labels.map(Rc::new);
    }

    fn replay_prepare_sample(
        &mut self,
        process_id: i32,
        thread_id: u64,
        timestamp_us: u64,
        status: ThreadStatus,
    ) -> io::Result<bool> {
        self.replay_prepare_sample_status(process_id, thread_id, timestamp_us, status)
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

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

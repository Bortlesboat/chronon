//! Collector for Firefox Profiler JSON output.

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
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use chronon_unwind::NativeFrame;
use chronon_unwind::ThreadStatus;
use chronon_unwind::{FrameInfo, FrameList, FrameRef};

use super::capture::{CaptureMetadata, ProcessNames};
use super::prepared_replay::ReplayStrategy;
use super::spool::{SpoolDir, SpoolRecord, ThreadSpool, IO_BUF_CAPACITY};
use super::utils::{
    read_i32, read_u64, read_u64_opt, remove_file_quiet, sidecar_path, stream_file,
    unknown_pc_name, write_atomic, write_capture_metadata_json, write_escaped_json, Separator,
    ThreadKey,
};
use super::{Collector, FrameFilters, OpcodeLabels, PreparedStackId, ReplaySampleInfo, SampleRun};

use state::{PendingMarker as InternalPendingMarker, ThreadState, FINAL_MARKER_NAMES};
use strings::StringTable as InternalStringTable;
use thread::{MarkerData as InternalMarkerData, ThreadData as InternalThreadData};
use write::{write_display_array, write_option_display_array, write_repeated};

const GECKO_FORMAT_VERSION: u32 = 32;
const GECKO_PREPROCESSED_VERSION: u32 = 57;
const GECKO_THREAD_SPOOL_MAGIC: &[u8] = b"CHGTSPL2";

/// A single sample record, used both as in-flight pending state and as
/// deserialized spool data.
#[derive(Clone, Copy, Debug, Default)]
struct SampleRecord {
    delta_us: u64,
    stack_idx: Option<StackIdx>,
    weight: u64,
    can_merge: bool,
}

impl SpoolRecord for SampleRecord {
    const MAGIC: &'static [u8] = GECKO_THREAD_SPOOL_MAGIC;
    const INVALID_MAGIC: &'static str = "invalid gecko thread spool header";

    fn write_to<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        let stack = match self.stack_idx {
            Some(stack_idx) => i32::try_from(u32::from(stack_idx)).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "stack index exceeds i32::MAX")
            })?,
            None => -1,
        };
        writer.write_all(&self.delta_us.to_le_bytes())?;
        writer.write_all(&stack.to_le_bytes())?;
        writer.write_all(&self.weight.to_le_bytes())
    }

    fn read_from<R: Read>(reader: &mut R, record: &mut Self) -> io::Result<bool> {
        let Some(delta_us) = read_u64_opt(reader, "truncated gecko thread spool record (u64)")?
        else {
            return Ok(false);
        };
        record.delta_us = delta_us;
        record.stack_idx = match read_i32(reader)? {
            -1 => None,
            value if value >= 0 => Some(StackIdx(u32::try_from(value).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "Gecko stack index exceeds u32")
            })?)),
            value => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid Gecko stack index sentinel {value}"),
                ));
            }
        };
        record.weight = read_u64(reader)?;
        record.can_merge = false;
        Ok(true)
    }
}

struct GeckoThread {
    data: InternalThreadData,
    spool: Option<ThreadSpool<SampleRecord>>,
    state: ThreadState,
    last_timestamp_us: Option<u64>,
    has_non_default_weight: bool,
}

impl GeckoThread {
    fn new(pid: i32, tid: u64, is_main: bool) -> Self {
        Self {
            data: InternalThreadData::new(pid, tid, is_main),
            spool: None,
            state: ThreadState::default(),
            last_timestamp_us: None,
            has_non_default_weight: false,
        }
    }

    fn push_sample(
        &mut self,
        spool_dir: &SpoolDir,
        thread_key: ThreadKey,
        timestamp_us: u64,
        stack_idx: Option<StackIdx>,
        can_merge: bool,
    ) -> io::Result<bool> {
        if self.spool.is_none() {
            self.spool = Some(spool_dir.create_spool(format!("{thread_key}.samples"))?);
        }
        let delta_us = self
            .last_timestamp_us
            .map_or(timestamp_us, |prev| timestamp_us.saturating_sub(prev));
        self.last_timestamp_us = Some(timestamp_us);

        let spool = self
            .spool
            .as_mut()
            .ok_or_else(|| io::Error::other("thread spool was not initialized"))?;
        if spool.coalesce_pending_with(|pending| {
            if can_merge && pending.can_merge && pending.stack_idx == stack_idx {
                pending.delta_us = pending.delta_us.saturating_add(delta_us);
                pending.weight = pending.weight.saturating_add(1);
                true
            } else {
                false
            }
        })? {
            self.has_non_default_weight = true;
            return Ok(false);
        }

        spool.replace_pending_with(|| SampleRecord {
            delta_us,
            stack_idx,
            weight: 1,
            can_merge,
        })?;
        Ok(true)
    }

    fn extend_last_sample(&mut self, timestamp_us: u64, count: u64) -> io::Result<()> {
        let Some(previous) = self.last_timestamp_us.replace(timestamp_us) else {
            return Err(io::Error::other("Gecko run has no first sample"));
        };
        let delta_us = timestamp_us.saturating_sub(previous);
        let spool = self
            .spool
            .as_mut()
            .ok_or_else(|| io::Error::other("thread spool was not initialized"))?;
        if spool.coalesce_pending_with(|pending| {
            pending.delta_us = pending.delta_us.saturating_add(delta_us);
            pending.weight = pending.weight.saturating_add(count);
            true
        })? {
            self.has_non_default_weight = true;
            Ok(())
        } else {
            Err(io::Error::other("Gecko run was already flushed"))
        }
    }
}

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

    fn build_stack_idx<'a>(
        thread: &mut InternalThreadData,
        frame_data: impl DoubleEndedIterator<Item = &'a FrameData>,
    ) -> io::Result<Option<StackIdx>> {
        let mut prefix: Option<StackIdx> = None;
        for fd in frame_data.rev() {
            prefix = Some(match fd {
                FrameData::Python {
                    name_idx,
                    file_idx,
                    line,
                    column,
                } => thread.intern_stack_frame(
                    thread::GeckoFrameArgs {
                        name_idx: *name_idx,
                        file_idx: *file_idx,
                        resource_name_idx: *file_idx,
                        line: *line,
                        column: *column,
                        func_line: *line,
                        func_column: None,
                        address: None,
                        category: Category::Python,
                    },
                    prefix,
                )?,
                FrameData::Native {
                    name_idx,
                    file_idx,
                    resource_name_idx,
                    line,
                    column,
                    function_start_line,
                    function_start_column,
                    address,
                    category,
                } => thread.intern_stack_frame(
                    thread::GeckoFrameArgs {
                        name_idx: *name_idx,
                        file_idx: *file_idx,
                        resource_name_idx: *resource_name_idx,
                        line: *line,
                        column: *column,
                        func_line: *function_start_line,
                        func_column: *function_start_column,
                        address: *address,
                        category: *category,
                    },
                    prefix,
                )?,
            });
        }
        Ok(prefix)
    }

    fn collect_frame_data_into<'a>(
        &mut self,
        frames: impl Iterator<Item = FrameRef<'a>>,
        out: &mut Vec<FrameData>,
    ) -> io::Result<()> {
        out.clear();
        let (lower_bound, _) = frames.size_hint();
        out.reserve(lower_bound);

        for frame_ref in frames {
            if self.filters.skip_frame(&frame_ref) {
                continue;
            }
            let frame_data = match frame_ref {
                FrameRef::Python(pf) => self.python_frame_data(pf),
                FrameRef::Native(nf) => self.native_frame_data(nf),
            }?;
            out.push(frame_data);
        }
        Ok(())
    }

    fn collect_frame_list_data(
        &mut self,
        frame_list: &FrameList,
        out: &mut Vec<FrameData>,
    ) -> io::Result<()> {
        match self.opcode_labels.clone() {
            Some(labels) => {
                self.collect_frame_data_into(labels.expand_stack(frame_list.iter_all()), out)
            }
            None => self.collect_frame_data_into(frame_list.iter_all(), out),
        }
    }

    fn python_frame_data(&mut self, frame: &FrameInfo) -> io::Result<FrameData> {
        let name_idx = self.strings.intern(&frame.func_name)?;
        let file_idx = if self.options.full_filenames || frame.basename_start == 0 {
            self.strings.intern(&frame.file_name)?
        } else {
            self.strings.intern_str(frame.basename())?
        };
        Ok(FrameData::Python {
            name_idx,
            file_idx,
            line: frame.location.line(),
            column: frame.location.column(),
        })
    }

    fn native_frame_data(&mut self, frame: &NativeFrame) -> io::Result<FrameData> {
        let category = if matches!(frame.kind, chronon_unwind::NativeFrameKind::Kernel) {
            Category::Kernel
        } else {
            Category::Native
        };
        let (
            name_idx,
            file_idx,
            resource_name_idx,
            line,
            column,
            function_start_line,
            function_start_column,
            address,
        ) = if let Some(ref sym) = frame.symbol {
            let name_idx = self.strings.intern(&sym.name)?;
            let (resource_name_idx, file_idx) = if self.options.full_filenames {
                let resource_name_idx = self.strings.intern(&sym.module)?;
                let file_idx = if let Some(ref file) = sym.file {
                    self.strings.intern(file)?
                } else {
                    resource_name_idx
                };
                (resource_name_idx, file_idx)
            } else {
                let module_basename = &sym.module[sym.module_basename_start..];
                let resource_name_idx = self.strings.intern_str(module_basename)?;
                let file_idx = if let Some(ref file) = sym.file {
                    self.strings.intern_str(&file[sym.file_basename_start..])?
                } else {
                    resource_name_idx
                };
                (resource_name_idx, file_idx)
            };
            let line = sym.line.and_then(|line| i32::try_from(line).ok());
            let column = sym.column.and_then(|column| i32::try_from(column).ok());
            let function_start_line = sym
                .function_start_line
                .and_then(|line| i32::try_from(line).ok());
            let function_start_column = sym
                .function_start_column
                .and_then(|column| i32::try_from(column).ok());
            let address = Some(sym.offset);
            (
                name_idx,
                file_idx,
                resource_name_idx,
                line,
                column,
                function_start_line,
                function_start_column,
                address,
            )
        } else {
            let name = unknown_pc_name(frame.pc);
            let name_idx = self.strings.intern_str(&name)?;
            let file_idx = self.strings.intern_str("<unknown>")?;
            (name_idx, file_idx, file_idx, None, None, None, None, None)
        };

        Ok(FrameData::Native {
            name_idx,
            file_idx,
            resource_name_idx,
            line,
            column,
            function_start_line,
            function_start_column,
            address,
            category,
        })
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

        // Non-standard key preserved so the profile stays self-describing; the
        // Firefox Profiler ignores meta keys it doesn't recognize.
        if !self.capture_metadata.is_empty() {
            write!(writer, r#","chrononCapture":"#)?;
            write_capture_metadata_json(writer, &self.capture_metadata)?;
        }

        write!(writer, r"}},")?;

        Ok(())
    }

    fn write_threads(&self, writer: &mut impl Write) -> std::io::Result<()> {
        write!(writer, r#""threads":["#)?;
        let mut threads: Vec<_> = self.threads.values().collect();
        threads.sort_unstable_by_key(|thread| {
            (thread.data.pid, !thread.data.is_main, thread.data.tid)
        });

        let mut thread_sep = Separator::default();
        for thread in threads {
            thread_sep.next(writer)?;
            self.write_thread(
                writer,
                &thread.data,
                thread.spool.as_ref(),
                thread.has_non_default_weight,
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
        thread: &InternalThreadData,
        spool: Option<&ThreadSpool<SampleRecord>>,
        has_non_default_weight: bool,
    ) -> std::io::Result<()> {
        let process_name = self.process_names.get(thread.pid).unwrap_or("Process");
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

        Self::write_samples_table(writer, thread.sample_len, spool, has_non_default_weight)?;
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
        spool: Option<&ThreadSpool<SampleRecord>>,
        has_non_default_weight: bool,
    ) -> std::io::Result<()> {
        write!(writer, r#""samples":{{"stack":["#)?;
        let mut stack_sep = Separator::default();
        let delta_sidecar = spool.map(|spool| sidecar_path(spool.path(), "time_deltas.json"));
        let weight_sidecar = spool
            .filter(|_| has_non_default_weight)
            .map(|spool| sidecar_path(spool.path(), "weights.json"));
        let mut delta_writer = match delta_sidecar.as_ref() {
            Some(path) => Some(BufWriter::with_capacity(
                IO_BUF_CAPACITY,
                File::create(path)?,
            )),
            None => None,
        };
        let mut weight_writer = match weight_sidecar.as_ref() {
            Some(path) => Some(BufWriter::with_capacity(
                IO_BUF_CAPACITY,
                File::create(path)?,
            )),
            None => None,
        };
        let mut delta_sep = Separator::default();
        let mut weight_sep = Separator::default();
        let actual_len = match spool {
            Some(spool) => spool.for_each_record(|record| {
                stack_sep.next(writer)?;
                match record.stack_idx {
                    Some(v) => write!(writer, "{v}")?,
                    None => writer.write_all(b"null")?,
                }

                if let Some(delta_writer) = delta_writer.as_mut() {
                    delta_sep.next(delta_writer)?;
                    Self::write_millis_from_us(delta_writer, record.delta_us)?;
                }

                if let Some(weight_writer) = weight_writer.as_mut() {
                    weight_sep.next(weight_writer)?;
                    write!(weight_writer, "{}", record.weight)?;
                }

                Ok(())
            })?,
            None => 0,
        };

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

    fn write_stack_table(
        writer: &mut impl Write,
        thread: &InternalThreadData,
    ) -> std::io::Result<()> {
        let table = &thread.stack_table;
        write!(writer, r#""stackTable":{{"frame":["#)?;
        write_display_array(writer, table.frames())?;
        write!(writer, r#"],"category":["#)?;
        write_display_array(writer, table.categories())?;
        write!(writer, r#"],"subcategory":["#)?;
        write_repeated(writer, DEFAULT_SUBCATEGORY, table.len())?;
        write!(writer, r#"],"prefix":["#)?;
        write_option_display_array(writer, table.prefixes())?;
        write!(writer, r#"],"length":{}}},"#, table.len())?;
        Ok(())
    }

    fn write_frame_table(
        writer: &mut impl Write,
        thread: &InternalThreadData,
    ) -> std::io::Result<()> {
        let table = &thread.frame_table;
        let frame_count = table.len();
        write!(writer, r#""frameTable":{{"address":["#)?;
        write_option_display_array(writer, table.addresses())?;
        write!(writer, r#"],"inlineDepth":["#)?;
        write_repeated(writer, 0, frame_count)?;
        write!(writer, r#"],"category":["#)?;
        write_display_array(writer, table.categories())?;
        write!(writer, r#"],"subcategory":["#)?;
        write_repeated(writer, DEFAULT_SUBCATEGORY, frame_count)?;
        write!(writer, r#"],"func":["#)?;
        write_display_array(writer, table.funcs())?;
        write!(writer, r#"],"nativeSymbol":["#)?;
        write_repeated(writer, "null", frame_count)?;
        write!(writer, r#"],"innerWindowID":["#)?;
        write_repeated(writer, "null", frame_count)?;
        write!(writer, r#"],"implementation":["#)?;
        write_repeated(writer, "null", frame_count)?;
        write!(writer, r#"],"line":["#)?;
        write_option_display_array(writer, table.lines())?;
        write!(writer, r#"],"column":["#)?;
        write_option_display_array(writer, table.columns())?;
        write!(writer, r#"],"optimizations":["#)?;
        write_repeated(writer, "null", frame_count)?;
        write!(writer, r#"],"length":{frame_count}}},"#)?;
        Ok(())
    }

    fn write_func_table(
        writer: &mut impl Write,
        thread: &InternalThreadData,
    ) -> std::io::Result<()> {
        let table = &thread.func_table;
        let func_count = table.len();
        write!(writer, r#""funcTable":{{"name":["#)?;
        write_display_array(writer, table.names())?;
        write!(writer, r#"],"isJS":["#)?;
        write_display_array(writer, table.is_js())?;
        write!(writer, r#"],"relevantForJS":["#)?;
        write_display_array(writer, table.is_js())?;
        write!(writer, r#"],"resource":["#)?;
        write_option_display_array(writer, table.resources())?;
        write!(writer, r#"],"fileName":["#)?;
        write_option_display_array(writer, table.filenames())?;
        write!(writer, r#"],"lineNumber":["#)?;
        write_option_display_array(writer, table.line_numbers())?;
        write!(writer, r#"],"columnNumber":["#)?;
        write_option_display_array(writer, table.column_numbers())?;
        write!(writer, r#"],"length":{func_count}}},"#)?;
        Ok(())
    }

    fn write_resource_table(
        writer: &mut impl Write,
        thread: &InternalThreadData,
    ) -> std::io::Result<()> {
        let table = &thread.resource_table;
        let resource_count = table.len();
        write!(writer, r#""resourceTable":{{"lib":["#)?;
        write_repeated(writer, "null", resource_count)?;
        write!(writer, r#"],"name":["#)?;
        write_display_array(writer, table.names())?;
        write!(writer, r#"],"host":["#)?;
        write_repeated(writer, "null", resource_count)?;
        write!(writer, r#"],"type":["#)?;
        write_display_array(writer, table.types())?;
        write!(writer, r#"],"length":{resource_count}}},"#)?;
        Ok(())
    }

    fn write_markers_table(
        writer: &mut impl Write,
        thread: &InternalThreadData,
    ) -> std::io::Result<()> {
        let table = &thread.marker_table;
        write!(writer, r#""markers":{{"name":["#)?;
        write_display_array(writer, table.names())?;
        write!(writer, r#"],"startTime":["#)?;
        write_display_array(writer, table.start_times())?;
        write!(writer, r#"],"endTime":["#)?;
        write_display_array(writer, table.end_times())?;
        write!(writer, r#"],"phase":["#)?;
        write_display_array(writer, table.phases())?;
        write!(writer, r#"],"category":["#)?;
        write_display_array(writer, table.categories())?;
        write!(writer, r#"],"data":["#)?;
        for (i, data) in table.data().iter().enumerate() {
            if i > 0 {
                write!(writer, ",")?;
            }
            Self::write_marker_data(writer, data)?;
        }
        write!(writer, r#"],"length":{}}}}}"#, table.len())?;
        Ok(())
    }

    fn write_marker_data(
        writer: &mut impl Write,
        data: &InternalMarkerData,
    ) -> std::io::Result<()> {
        let InternalMarkerData {
            marker_type,
            duration,
            tid,
        } = data;
        write!(
            writer,
            r#"{{"type":"{marker_type}","duration":{duration},"tid":{tid}}}"#
        )?;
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum FrameData {
    Python {
        name_idx: StringIdx,
        file_idx: StringIdx,
        /// `None` when the source position is unknown.
        line: Option<i32>,
        column: Option<i32>,
    },
    Native {
        name_idx: StringIdx,
        file_idx: StringIdx,
        resource_name_idx: StringIdx,
        line: Option<i32>,
        column: Option<i32>,
        function_start_line: Option<i32>,
        function_start_column: Option<i32>,
        address: Option<u64>,
        category: Category,
    },
}

#[derive(Default)]
pub(super) struct GeckoReplayState {
    frames: Vec<FrameData>,
    frame_index: FxHashMap<FrameData, u32>,
    thread_stacks: FxHashMap<(PreparedStackId, ThreadKey), Option<StackIdx>>,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum GeckoReplayError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("prepared Gecko frame table exceeds u32::MAX")]
    FrameTableOverflow,
    #[error("Gecko thread {process_id}:{thread_id} was not prepared")]
    ThreadNotPrepared { process_id: i32, thread_id: u64 },
}

impl ReplayStrategy for GeckoCollector {
    type State = GeckoReplayState;
    type Stack = Box<[u32]>;
    type Error = GeckoReplayError;

    fn prepare_stack(
        &mut self,
        state: &mut Self::State,
        frame_list: &FrameList,
    ) -> Result<Option<Self::Stack>, Self::Error> {
        let mut frame_data = std::mem::take(&mut self.frame_data_buf);
        let result = (|| {
            self.collect_frame_list_data(frame_list, &mut frame_data)?;
            if frame_data.is_empty() {
                return Ok(None);
            }
            let mut prepared_stack = Vec::with_capacity(frame_data.len());
            for frame in &frame_data {
                let frame_idx = if let Some(&frame_idx) = state.frame_index.get(frame) {
                    frame_idx
                } else {
                    let frame_idx = u32::try_from(state.frames.len())
                        .map_err(|_| GeckoReplayError::FrameTableOverflow)?;
                    state.frames.push(*frame);
                    state.frame_index.insert(*frame, frame_idx);
                    frame_idx
                };
                prepared_stack.push(frame_idx);
            }
            Ok(Some(prepared_stack.into_boxed_slice()))
        })();
        self.frame_data_buf = frame_data;
        result
    }

    fn collect_stack(
        &mut self,
        state: &mut Self::State,
        process_id: i32,
        tid: u64,
        stack_id: PreparedStackId,
        stack: &Self::Stack,
        samples: &[ReplaySampleInfo],
    ) -> Result<(), Self::Error> {
        if samples.is_empty() {
            return Ok(());
        }
        let thread_key = ThreadKey::new(process_id, tid);
        let cache_key = (stack_id, thread_key);
        let stack_idx = if let Some(stack_idx) = state.thread_stacks.get(&cache_key) {
            *stack_idx
        } else {
            let thread =
                self.threads
                    .get_mut(&thread_key)
                    .ok_or(GeckoReplayError::ThreadNotPrepared {
                        process_id,
                        thread_id: tid,
                    })?;
            let frame_data = stack
                .iter()
                .map(|&frame_idx| &state.frames[frame_idx as usize]);
            let stack_idx = Self::build_stack_idx(&mut thread.data, frame_data)?;
            state.thread_stacks.insert(cache_key, stack_idx);
            stack_idx
        };

        for sample in samples {
            let elapsed_us = sample.timestamp_us.saturating_sub(self.start_timestamp_us);
            let time_ms = elapsed_us as f64 / 1000.0;
            self.add_sample_with_stack_idx(
                thread_key,
                elapsed_us,
                time_ms,
                stack_idx,
                sample.status,
            )?;
        }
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
mod tests {
    use super::thread::GeckoFrameArgs;
    use super::*;

    #[test]
    fn table_writers_preserve_serialized_schema() {
        let mut thread = InternalThreadData::new(1, 7, false);
        let frame_args = || GeckoFrameArgs {
            name_idx: StringIdx(1),
            file_idx: StringIdx(2),
            resource_name_idx: StringIdx(3),
            line: Some(10),
            column: None,
            func_line: Some(4),
            func_column: Some(5),
            address: Some(99),
            category: Category::Python,
        };

        assert_eq!(
            thread.intern_stack_frame(frame_args(), None).unwrap(),
            StackIdx(0)
        );
        assert_eq!(
            thread.intern_stack_frame(frame_args(), None).unwrap(),
            StackIdx(0)
        );
        thread
            .add_marker(
                StringIdx(4),
                1.5,
                2.5,
                Category::Gil,
                InternalMarkerData {
                    marker_type: "GIL",
                    duration: 1.25,
                    tid: 7,
                },
            )
            .unwrap();

        let mut output = Vec::new();
        GeckoCollector::write_stack_table(&mut output, &thread).unwrap();
        GeckoCollector::write_frame_table(&mut output, &thread).unwrap();
        GeckoCollector::write_func_table(&mut output, &thread).unwrap();
        GeckoCollector::write_resource_table(&mut output, &thread).unwrap();
        GeckoCollector::write_markers_table(&mut output, &thread).unwrap();

        assert_eq!(
            String::from_utf8(output).unwrap(),
            concat!(
                r#""stackTable":{"frame":[0],"category":[1],"subcategory":[0],"prefix":[null],"length":1},"#,
                r#""frameTable":{"address":[99],"inlineDepth":[0],"category":[1],"subcategory":[0],"func":[0],"nativeSymbol":[null],"innerWindowID":[null],"implementation":[null],"line":[10],"column":[null],"optimizations":[null],"length":1},"#,
                r#""funcTable":{"name":[1],"isJS":[true],"relevantForJS":[true],"resource":[0],"fileName":[2],"lineNumber":[4],"columnNumber":[5],"length":1},"#,
                r#""resourceTable":{"lib":[null],"name":[3],"host":[null],"type":[1],"length":1},"#,
                r#""markers":{"name":[4],"startTime":[1.5],"endTime":[2.5],"phase":[1],"category":[4],"data":[{"type":"GIL","duration":1.25,"tid":7}],"length":1}}"#,
            )
        );
    }

    #[test]
    fn finalized_markers_preserve_canonical_string_and_thread_order() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let output = std::env::temp_dir().join(format!(
            "chronon-gecko-marker-order-{}-{unique}.json",
            std::process::id()
        ));
        let mut collector = GeckoCollector::with_options(
            &output,
            0,
            std::num::NonZeroU64::new(1_000),
            GeckoOptions::default(),
        )
        .unwrap();

        collector
            .observe_thread_status(1, 7, ThreadStatus::HAS_EXCEPTION, 1.0)
            .unwrap();
        collector
            .observe_thread_status(2, 7, ThreadStatus::IN_GC, 1.0)
            .unwrap();
        collector.last_seen_time_ms = 2.0;
        collector.finalize_markers().unwrap();

        let strings: Vec<_> = collector
            .strings
            .strings
            .iter()
            .map(|string| string.as_ref())
            .collect();
        assert_eq!(
            strings,
            [
                "(root)",
                "No GIL",
                "Off CPU",
                "GC Collecting",
                "Has Exception",
                "No Exception",
            ]
        );

        let marker_names = |thread_key| {
            collector.threads[&thread_key]
                .data
                .marker_table
                .names()
                .iter()
                .map(|name| collector.strings.strings[u32::from(*name) as usize].as_ref())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            marker_names(ThreadKey::new(1, 7)),
            ["No GIL", "Off CPU", "Has Exception"]
        );
        assert_eq!(
            marker_names(ThreadKey::new(2, 7)),
            ["No GIL", "Off CPU", "GC Collecting", "No Exception"]
        );
    }
}

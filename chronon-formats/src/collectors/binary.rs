//! Binary collector for Chronon's binary sample format (`.chronon` or `.bin`).
//!
//! `--hide-importlib` and runtime filtering are applied at write time. The
//! binary frame record does not carry `is_python_runtime`, so the runtime filter
//! can't be reapplied on replay — applying it here keeps capture and replay
//! in agreement.

use std::fs::File;
use std::io::BufWriter;
use std::num::NonZeroUsize;
use std::path::Path;
use std::rc::Rc;

use chronon_process::{FrameList, FrameRef, NativeFrameKind, UnresolvedFrameIdentity};
use lru::LruCache;

use super::binary_format::{
    Error as BinaryError, FrameKind, ProfileFramePosition, ProfileProcessId, ProfileWriter,
    Result as BinaryResult, StatusFlags, WriteOptions,
};
use super::capture::CaptureMetadata;
use super::output_fs::TemporaryFileGuard;
use super::prepared_replay::ReplayStrategy;
use super::stacks::{FrameFilters, FramePreprocessor};
use super::thread_key::ThreadKey;

use super::{Collector, ReplaySampleInfo, SampleInterval, SampleRun};

const STACK_CACHE_CAPACITY: usize = 4096;
// Bound retained stack storage independently of the number of cached threads.
const STACK_CACHE_MAX_FRAME_SLOTS: usize = 65_536;

enum CachedFrameKey {
    Python {
        func: Rc<str>,
        file: Rc<str>,
    },
    NativeSymbol {
        name: Rc<str>,
        file: Rc<str>,
        kind: NativeFrameKind,
    },
    NativeUnresolved {
        identity: UnresolvedFrameIdentity<Rc<str>>,
        kind: NativeFrameKind,
    },
}

impl CachedFrameKey {
    fn from_frame(frame: &FrameRef<'_>) -> Self {
        match frame {
            FrameRef::Python(frame) => Self::Python {
                func: Rc::clone(&frame.func_name),
                file: Rc::clone(&frame.file_name),
            },
            FrameRef::Native(frame) => match frame.symbol() {
                Some(symbol) => Self::NativeSymbol {
                    name: Rc::clone(&symbol.name),
                    file: Rc::clone(symbol.file_or_module_rc()),
                    kind: frame.kind,
                },
                None => Self::NativeUnresolved {
                    identity: frame.unresolved_identity().cloned(),
                    kind: frame.kind,
                },
            },
        }
    }

    fn matches(&self, frame: &FrameRef<'_>) -> bool {
        match (self, frame) {
            (Self::Python { func, file }, FrameRef::Python(frame)) => {
                func == &frame.func_name && file == &frame.file_name
            }
            (Self::NativeSymbol { name, file, kind }, FrameRef::Native(frame)) => {
                frame.symbol().is_some_and(|symbol| {
                    name == &symbol.name && file.as_ref() == symbol.file_or_module()
                }) && kind == &frame.kind
            }
            (Self::NativeUnresolved { identity, kind }, FrameRef::Native(frame)) => {
                frame.symbol().is_none()
                    && identity.as_ref() == frame.unresolved_identity()
                    && kind == &frame.kind
            }
            _ => false,
        }
    }
}

struct CachedFrame {
    key: CachedFrameKey,
    position: ProfileFramePosition,
    index: u32,
}

fn frame_position(frame: &FrameRef<'_>) -> BinaryResult<ProfileFramePosition> {
    match frame {
        FrameRef::Python(frame) => Ok(ProfileFramePosition {
            opcode: frame.opcode,
            ..ProfileFramePosition::line_only(frame.location.lineno)
        }),
        FrameRef::Native(frame) => match frame.symbol() {
            Some(symbol) => Ok(ProfileFramePosition {
                column: symbol
                    .column()
                    .map(i32::try_from)
                    .transpose()
                    .map_err(|_| BinaryError::IntegerOverflow("frame column"))?
                    .unwrap_or(-1),
                ..ProfileFramePosition::line_only(
                    symbol
                        .line()
                        .map(i32::try_from)
                        .transpose()
                        .map_err(|_| BinaryError::IntegerOverflow("frame line"))?
                        .unwrap_or(-1),
                )
            }),
            None => Ok(ProfileFramePosition::line_only(-1)),
        },
    }
}

impl CachedFrame {
    #[inline]
    fn matches(&self, frame: &FrameRef<'_>) -> BinaryResult<bool> {
        if !self.key.matches(frame) {
            return Ok(false);
        }
        Ok(self.position == frame_position(frame)?)
    }
}

#[derive(Default)]
struct CachedStack {
    filters: FrameFilters,
    frames: Vec<CachedFrame>,
}

struct StackCache {
    entries: LruCache<ThreadKey, CachedStack>,
    retained_frame_slots: usize,
    max_frame_slots: usize,
}

impl StackCache {
    fn new() -> Self {
        Self::with_limits(
            NonZeroUsize::new(STACK_CACHE_CAPACITY).unwrap_or(NonZeroUsize::MIN),
            STACK_CACHE_MAX_FRAME_SLOTS,
        )
    }

    fn with_limits(entry_capacity: NonZeroUsize, max_frame_slots: usize) -> Self {
        Self {
            entries: LruCache::new(entry_capacity),
            retained_frame_slots: 0,
            max_frame_slots,
        }
    }

    #[cfg(test)]
    fn remove(&mut self, owner: &ThreadKey) -> Option<CachedStack> {
        let stack = self.entries.pop(owner)?;
        self.release(&stack);
        Some(stack)
    }

    fn update(
        &mut self,
        owner: ThreadKey,
        update: impl FnOnce(&mut CachedStack) -> BinaryResult<()>,
    ) -> BinaryResult<()> {
        let Some(stack) = self.entries.get_mut(&owner) else {
            let mut stack = CachedStack::default();
            update(&mut stack)?;
            self.insert(owner, stack);
            return Ok(());
        };

        let previous_slots = stack.frames.capacity();
        let result = update(stack);
        let current_slots = stack.frames.capacity();
        let should_remove =
            result.is_err() || stack.frames.is_empty() || current_slots > self.max_frame_slots;

        if should_remove {
            let removed = self.entries.pop(&owner);
            debug_assert!(removed.is_some());
            self.release_slots(previous_slots);
            return result;
        }

        self.release_slots(previous_slots);
        self.retained_frame_slots += current_slots;
        while self.retained_frame_slots > self.max_frame_slots {
            let Some((_, evicted)) = self.entries.pop_lru() else {
                self.retained_frame_slots = 0;
                break;
            };
            self.release(&evicted);
        }
        result
    }

    fn release(&mut self, stack: &CachedStack) {
        self.release_slots(stack.frames.capacity());
    }

    fn release_slots(&mut self, frame_slots: usize) {
        debug_assert!(self.retained_frame_slots >= frame_slots);
        self.retained_frame_slots -= frame_slots;
    }

    fn insert(&mut self, owner: ThreadKey, stack: CachedStack) {
        let frame_slots = stack.frames.capacity();
        if stack.frames.is_empty() || frame_slots > self.max_frame_slots {
            return;
        }

        while self.retained_frame_slots > self.max_frame_slots - frame_slots {
            let Some((_, evicted)) = self.entries.pop_lru() else {
                self.retained_frame_slots = 0;
                return;
            };
            self.release(&evicted);
        }

        self.retained_frame_slots += frame_slots;
        if let Some((_, evicted)) = self.entries.push(owner, stack) {
            self.release(&evicted);
        }
    }
}

/// Binary collector that writes stack samples to the binary format.
///
/// Samples stream to a temporary sidecar for the whole run; `finish` finalizes
/// that sidecar and renames it onto the destination, so a failed or dropped run
/// never leaves a file with an unpatched placeholder header at the destination
/// name.
pub struct BinaryCollector {
    writer: ProfileWriter<BufWriter<File>>,
    frame_indices: Vec<u32>,
    filters: FrameFilters,
    preprocessor: FramePreprocessor,
    stack_cache: StackCache,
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
            frame_indices: Vec::with_capacity(128),
            filters: FrameFilters::default(),
            preprocessor: FramePreprocessor::default(),
            stack_cache: StackCache::new(),
            guard,
        })
    }

    super::frame_filter_builders!();

    /// Empty (or fully filtered) stacks are dropped to keep the spool free of
    /// zero-frame entries.
    fn write_frame_list(
        &mut self,
        process_id: i32,
        thread_id: u64,
        timestamp_us: u64,
        frame_list: &FrameList,
        status: StatusFlags,
    ) -> BinaryResult<()> {
        self.frame_indices.clear();
        let thread_id = chronon_process::NativeThreadId::try_from(thread_id)
            .map_err(|_| BinaryError::InvalidThreadId { value: thread_id })?;
        let process_id = ProfileProcessId::try_from(process_id)?;
        let owner = ThreadKey::from_profile_ids(thread_id, process_id);
        let Self {
            writer,
            frame_indices,
            filters,
            preprocessor,
            stack_cache,
            ..
        } = self;
        stack_cache.update(owner, |cached_stack| {
            Self::update_cached_stack(
                writer,
                frame_indices,
                *filters,
                preprocessor,
                cached_stack,
                frame_list,
            )
        })?;

        if frame_indices.is_empty() {
            return Ok(());
        }

        Self::write_interned_sample(
            writer,
            thread_id,
            process_id,
            timestamp_us,
            status,
            frame_indices,
        )
    }

    fn intern_replay_frame_list(&mut self, frame_list: &FrameList) -> BinaryResult<bool> {
        self.frame_indices.clear();
        let mut cached_stack = CachedStack::default();
        Self::update_cached_stack(
            &mut self.writer,
            &mut self.frame_indices,
            self.filters,
            &mut self.preprocessor,
            &mut cached_stack,
            frame_list,
        )?;
        Ok(!self.frame_indices.is_empty())
    }

    #[inline]
    fn update_cached_stack(
        writer: &mut ProfileWriter<BufWriter<File>>,
        frame_indices: &mut Vec<u32>,
        filters: FrameFilters,
        preprocessor: &mut FramePreprocessor,
        cached_stack: &mut CachedStack,
        frame_list: &FrameList,
    ) -> BinaryResult<()> {
        let mut rebuilding = cached_stack.filters.python_runtime != filters.python_runtime
            || cached_stack.filters.importlib != filters.importlib;
        if rebuilding {
            cached_stack.frames.clear();
        }

        let mut frame_index = 0;
        for frame in frame_list.iter_all_flamegraph_order() {
            if preprocessor.skip_frame(filters, &frame) {
                continue;
            }

            if !rebuilding {
                if let Some(cached) = cached_stack.frames.get(frame_index) {
                    if cached.matches(&frame)? {
                        frame_indices.push(cached.index);
                        frame_index += 1;
                        continue;
                    }
                }
                cached_stack.frames.truncate(frame_index);
                rebuilding = true;
            }

            let (position, index) = Self::intern_frame(writer, &frame)?;
            cached_stack.frames.push(CachedFrame {
                key: CachedFrameKey::from_frame(&frame),
                position,
                index,
            });
            frame_indices.push(index);
            frame_index += 1;
        }

        cached_stack.frames.truncate(frame_index);
        cached_stack.filters = filters;
        Ok(())
    }

    #[inline]
    fn intern_frame(
        writer: &mut ProfileWriter<BufWriter<File>>,
        frame: &FrameRef<'_>,
    ) -> BinaryResult<(ProfileFramePosition, u32)> {
        let position = frame_position(frame)?;
        let index = match frame {
            FrameRef::Python(frame) => writer.intern_frame_with_opcode(
                frame.file_name.as_ref(),
                frame.func_name.as_ref(),
                frame.location.lineno,
                frame.opcode,
            )?,
            FrameRef::Native(frame) => {
                let file_name = frame.symbol().map_or_else(
                    || frame.module_name().unwrap_or("<unknown>"),
                    |symbol| symbol.file_or_module(),
                );
                let display_name = FrameRef::Native(frame).display_name();
                let kind = match frame.kind {
                    NativeFrameKind::Native => FrameKind::Native,
                    NativeFrameKind::Kernel => FrameKind::Kernel,
                };
                writer.intern_frame_with_position_and_kind(
                    file_name,
                    display_name.as_ref(),
                    position,
                    kind,
                )?
            }
        };
        Ok((position, index))
    }

    fn write_interned_sample(
        writer: &mut ProfileWriter<BufWriter<File>>,
        thread_id: chronon_process::NativeThreadId,
        process_id: ProfileProcessId,
        timestamp_us: u64,
        status: StatusFlags,
        frame_indices: &[u32],
    ) -> BinaryResult<()> {
        writer.write_sample_raw(thread_id, process_id, timestamp_us, status, frame_indices)
    }
}

impl ReplayStrategy for BinaryCollector {
    type State = ();
    type Stack = Box<[u32]>;
    type Error = BinaryError;

    fn prepare_stack(
        &mut self,
        _state: &mut Self::State,
        frame_list: &FrameList,
    ) -> BinaryResult<Option<Self::Stack>> {
        if !self.intern_replay_frame_list(frame_list)? {
            return Ok(None);
        }
        Ok(Some(self.frame_indices.clone().into_boxed_slice()))
    }

    fn collect_stack(
        &mut self,
        _state: &mut Self::State,
        process_id: i32,
        thread_id: u64,
        _stack_id: super::PreparedStackId,
        frame_indices: &Self::Stack,
        samples: &[ReplaySampleInfo],
    ) -> BinaryResult<()> {
        let thread_id = chronon_process::NativeThreadId::try_from(thread_id)
            .map_err(|_| BinaryError::InvalidThreadId { value: thread_id })?;
        let process_id = ProfileProcessId::try_from(process_id)?;
        for sample in samples {
            Self::write_interned_sample(
                &mut self.writer,
                thread_id,
                process_id,
                sample.timestamp_us,
                sample.status.into(),
                frame_indices,
            )?;
        }
        Ok(())
    }
}

impl Collector for BinaryCollector {
    fn collect(
        &mut self,
        process_id: i32,
        thread_id: u64,
        timestamp_us: u64,
        frame_list: &FrameList,
        status: chronon_process::ThreadStatus,
    ) -> std::io::Result<()> {
        self.write_frame_list(
            process_id,
            thread_id,
            timestamp_us,
            frame_list,
            status.into(),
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
        if run.count == 0 {
            return Ok(());
        }
        self.write_frame_list(
            process_id,
            thread_id,
            run.first_timestamp_us,
            frame_list,
            run.status.into(),
        )?;
        if self.frame_indices.is_empty() {
            return Ok(());
        }
        let thread_id = chronon_process::NativeThreadId::try_from(thread_id)
            .map_err(|_| BinaryError::InvalidThreadId { value: thread_id })?;
        let process_id = ProfileProcessId::try_from(process_id)?;
        for index in 1..run.count {
            self.writer.write_sample_raw(
                thread_id,
                process_id,
                run.timestamp_at(index),
                run.status.into(),
                &self.frame_indices,
            )?;
        }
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

    fn finish(self: Box<Self>, _output: &str) -> std::io::Result<()> {
        let Self { writer, guard, .. } = *self;
        writer.finish()?;
        guard.persist()
    }

    fn sample_count(&self) -> u64 {
        u64::from(self.writer.sample_count())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stack_with_capacity(frame_slots: usize) -> CachedStack {
        let mut frames = Vec::with_capacity(frame_slots);
        frames.push(CachedFrame {
            key: CachedFrameKey::NativeUnresolved {
                identity: UnresolvedFrameIdentity::Address(1),
                kind: NativeFrameKind::Native,
            },
            position: ProfileFramePosition::line_only(-1),
            index: 0,
        });
        CachedStack {
            frames,
            ..CachedStack::default()
        }
    }

    #[test]
    fn stack_cache_enforces_limits_and_accounting() {
        let entry_capacity = NonZeroUsize::new(2).unwrap_or(NonZeroUsize::MIN);
        let mut cache = StackCache::with_limits(entry_capacity, 4);
        let first = ThreadKey::new(1, 1);
        let second = ThreadKey::new(1, 2);

        cache.insert(first, stack_with_capacity(3));
        cache.insert(second, stack_with_capacity(3));

        assert!(cache.remove(&first).is_none());
        assert!(cache.remove(&second).is_some());
        assert_eq!(cache.retained_frame_slots, 0);

        cache.insert(first, stack_with_capacity(5));
        assert!(cache.remove(&first).is_none());

        let mut entry_limited = StackCache::with_limits(NonZeroUsize::MIN, 8);
        entry_limited.insert(first, stack_with_capacity(3));
        entry_limited.insert(second, stack_with_capacity(3));
        assert!(entry_limited.remove(&first).is_none());
        assert!(entry_limited.remove(&second).is_some());
        assert_eq!(entry_limited.retained_frame_slots, 0);
    }

    #[test]
    fn stack_cache_removes_grown_updates_using_tracked_capacity() {
        let owner = ThreadKey::new(1, 1);
        let mut cache = StackCache::with_limits(NonZeroUsize::MIN, 16);
        cache.insert(owner, stack_with_capacity(2));

        let error = cache
            .update(owner, |stack| {
                stack.frames.reserve_exact(8);
                Err(BinaryError::IntegerOverflow("test update"))
            })
            .expect_err("grown update should fail");
        assert!(matches!(error, BinaryError::IntegerOverflow("test update")));
        assert_eq!(cache.retained_frame_slots, 0);
        assert!(cache.remove(&owner).is_none());

        cache.insert(owner, stack_with_capacity(2));
        cache
            .update(owner, |stack| {
                stack.frames.reserve_exact(32);
                Ok(())
            })
            .expect("oversized update should be discarded without failing");
        assert_eq!(cache.retained_frame_slots, 0);
        assert!(cache.remove(&owner).is_none());
    }
}

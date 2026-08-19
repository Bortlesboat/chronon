use std::num::NonZeroU64;

use anyhow::Result;
use chronon_formats::collectors::binary_format::ProfileProcessId;
use chronon_unwind::{NativeThreadId, ThreadStatus};
use rusqlite::{params, Transaction};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::db::run_overlap_count;
use crate::types::{u64_to_i64, usize_to_i64, StackId, TopSort};

const BUCKET_FLUSH_ENTRIES: usize = 100_000;

#[derive(Clone, Debug)]
struct PendingRun {
    thread_id: NativeThreadId,
    process_id: ProfileProcessId,
    status: ThreadStatus,
    stack_id: StackId,
    start_ts_us: u64,
    start_rel_us: u64,
    last_ts_us: u64,
    last_rel_us: u64,
    interval_us: NonZeroU64,
    count: i64,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct RunSample {
    pub(super) thread_id: NativeThreadId,
    pub(super) process_id: ProfileProcessId,
    pub(super) timestamp_us: u64,
    pub(super) status: ThreadStatus,
    pub(super) stack_id: StackId,
}

#[derive(Debug)]
pub(super) struct RunState {
    pending: Option<PendingRun>,
    next_run_id: i64,
    logical_sample_count: i64,
    bucket_accumulator: BucketAccumulator,
    start_timestamp_us: u64,
    sample_interval_us: NonZeroU64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct BucketThread {
    bucket_start: u64,
    thread_id: NativeThreadId,
    process_id: ProfileProcessId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct BucketFrame {
    bucket: BucketThread,
    frame_id: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct BucketEdge {
    bucket: BucketThread,
    parent_frame_id: u32,
    child_frame_id: u32,
}

#[derive(Debug)]
struct BucketAccumulator {
    bucket_us: NonZeroU64,
    total_counts: FxHashMap<BucketThread, i64>,
    self_counts: FxHashMap<BucketFrame, i64>,
    cumulative_counts: FxHashMap<BucketFrame, i64>,
    edge_counts: FxHashMap<BucketEdge, i64>,
}

#[derive(Debug)]
struct StackShape {
    leaf_frame_id: Option<u32>,
    unique_frames: Vec<u32>,
    unique_edges: Vec<(u32, u32)>,
}

#[derive(Default)]
pub(super) struct StackInterner {
    cache: FxHashMap<Vec<u32>, StackId>,
    shapes: Vec<StackShape>,
}

impl StackShape {
    fn new(frames: &[u32]) -> Self {
        let mut seen_frames = FxHashSet::default();
        seen_frames.reserve(frames.len());
        let mut unique_frames = Vec::with_capacity(frames.len());
        for frame_id in frames.iter().copied() {
            if seen_frames.insert(frame_id) {
                unique_frames.push(frame_id);
            }
        }
        let mut seen_edges = FxHashSet::default();
        seen_edges.reserve(frames.len().saturating_sub(1));
        let mut unique_edges = Vec::with_capacity(frames.len().saturating_sub(1));
        for edge in frames.windows(2).map(|edge| (edge[0], edge[1])) {
            if seen_edges.insert(edge) {
                unique_edges.push(edge);
            }
        }
        Self {
            leaf_frame_id: frames.last().copied(),
            unique_frames,
            unique_edges,
        }
    }
}

impl BucketAccumulator {
    fn new(bucket_us: NonZeroU64) -> Self {
        Self {
            bucket_us,
            total_counts: FxHashMap::default(),
            self_counts: FxHashMap::default(),
            cumulative_counts: FxHashMap::default(),
            edge_counts: FxHashMap::default(),
        }
    }

    fn needs_flush(&self) -> bool {
        self.total_counts.len()
            + self.self_counts.len()
            + self.cumulative_counts.len()
            + self.edge_counts.len()
            >= BUCKET_FLUSH_ENTRIES
    }

    fn flush_if_needed(&mut self, tx: &Transaction<'_>) -> Result<()> {
        if self.needs_flush() {
            insert_bucket_counts(tx, self)?;
        }
        Ok(())
    }

    fn add_run(
        &mut self,
        tx: &Transaction<'_>,
        run: &PendingRun,
        shape: &StackShape,
    ) -> Result<()> {
        let bucket_us = self.bucket_us.get();
        if run.interval_us.get() >= bucket_us {
            let mut sample_rel_us = run.start_rel_us;
            self.add_bucket_count(tx, run, shape, (sample_rel_us / bucket_us) * bucket_us, 1)?;
            for _ in 1..run.count {
                sample_rel_us = sample_rel_us
                    .checked_add(run.interval_us.get())
                    .ok_or_else(|| anyhow::anyhow!("sample timestamp overflow"))?;
                self.add_bucket_count(tx, run, shape, (sample_rel_us / bucket_us) * bucket_us, 1)?;
            }
            return Ok(());
        }

        let first_bucket = (run.start_rel_us / bucket_us) * bucket_us;
        let last_bucket = (run.last_rel_us / bucket_us) * bucket_us;
        let run_start_rel_us = u64_to_i64(run.start_rel_us, "start_rel_us")?;
        let interval_us = u64_to_i64(run.interval_us.get(), "interval_us")?;
        let mut bucket_start = first_bucket;
        while bucket_start <= last_bucket {
            let count = run_overlap_count(
                run_start_rel_us,
                run.count,
                interval_us,
                Some(u64_to_i64(bucket_start, "bucket_start_us")?),
                Some(u64_to_i64(
                    bucket_start
                        .checked_add(bucket_us)
                        .ok_or_else(|| anyhow::anyhow!("bucket end overflow"))?,
                    "bucket_end_us",
                )?),
            );
            if count > 0 {
                self.add_bucket_count(tx, run, shape, bucket_start, count)?;
            }
            let Some(next_bucket) = bucket_start.checked_add(bucket_us) else {
                break;
            };
            bucket_start = next_bucket;
        }
        Ok(())
    }

    fn add_bucket_count(
        &mut self,
        tx: &Transaction<'_>,
        run: &PendingRun,
        shape: &StackShape,
        bucket_start: u64,
        count: i64,
    ) -> Result<()> {
        let bucket = BucketThread {
            bucket_start,
            thread_id: run.thread_id,
            process_id: run.process_id,
        };
        *self.total_counts.entry(bucket).or_insert(0) += count;
        self.flush_if_needed(tx)?;

        if let Some(leaf_frame) = shape.leaf_frame_id {
            *self
                .self_counts
                .entry(BucketFrame {
                    bucket,
                    frame_id: leaf_frame,
                })
                .or_insert(0) += count;
            self.flush_if_needed(tx)?;
        }

        for frame_id in shape.unique_frames.iter().copied() {
            *self
                .cumulative_counts
                .entry(BucketFrame { bucket, frame_id })
                .or_insert(0) += count;
            self.flush_if_needed(tx)?;
        }
        for (parent_frame_id, child_frame_id) in shape.unique_edges.iter().copied() {
            *self
                .edge_counts
                .entry(BucketEdge {
                    bucket,
                    parent_frame_id,
                    child_frame_id,
                })
                .or_insert(0) += count;
            self.flush_if_needed(tx)?;
        }
        Ok(())
    }
}

impl RunState {
    pub(super) fn new(
        start_timestamp_us: u64,
        sample_interval_us: NonZeroU64,
        bucket_us: NonZeroU64,
    ) -> Self {
        Self {
            pending: None,
            next_run_id: 0,
            logical_sample_count: 0,
            bucket_accumulator: BucketAccumulator::new(bucket_us),
            start_timestamp_us,
            sample_interval_us,
        }
    }

    pub(super) fn push(
        &mut self,
        tx: &Transaction<'_>,
        stmt: &mut rusqlite::Statement<'_>,
        stacks: &StackInterner,
        sample: RunSample,
    ) -> Result<()> {
        let rel_us = sample
            .timestamp_us
            .checked_sub(self.start_timestamp_us)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "sample timestamp {} precedes profile start {}",
                    sample.timestamp_us,
                    self.start_timestamp_us
                )
            })?;
        self.logical_sample_count = self
            .logical_sample_count
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("logical sample count overflow"))?;

        if let Some(run) = self.pending.as_mut() {
            let expected_next_ts = run.last_ts_us.checked_add(run.interval_us.get());
            if run.thread_id == sample.thread_id
                && run.process_id == sample.process_id
                && run.status == sample.status
                && run.stack_id == sample.stack_id
                && Some(sample.timestamp_us) == expected_next_ts
            {
                run.last_ts_us = sample.timestamp_us;
                run.last_rel_us = rel_us;
                run.count = run
                    .count
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("run sample count overflow"))?;
                return Ok(());
            }
        }

        self.flush(tx, stmt, stacks)?;
        self.pending = Some(PendingRun {
            thread_id: sample.thread_id,
            process_id: sample.process_id,
            status: sample.status,
            stack_id: sample.stack_id,
            start_ts_us: sample.timestamp_us,
            start_rel_us: rel_us,
            last_ts_us: sample.timestamp_us,
            last_rel_us: rel_us,
            interval_us: self.sample_interval_us,
            count: 1,
        });
        Ok(())
    }

    pub(super) fn finish(
        &mut self,
        tx: &Transaction<'_>,
        stmt: &mut rusqlite::Statement<'_>,
        stacks: &StackInterner,
    ) -> Result<()> {
        self.flush(tx, stmt, stacks)?;
        insert_bucket_counts(tx, &mut self.bucket_accumulator)
    }

    fn flush(
        &mut self,
        tx: &Transaction<'_>,
        stmt: &mut rusqlite::Statement<'_>,
        stacks: &StackInterner,
    ) -> Result<()> {
        let Some(run) = self.pending.take() else {
            return Ok(());
        };
        let run_id = self.next_run_id;
        self.next_run_id = self
            .next_run_id
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("run ID overflow"))?;
        let end_rel_us = run
            .last_rel_us
            .checked_add(run.interval_us.get())
            .ok_or_else(|| anyhow::anyhow!("run end timestamp overflow"))?;
        u64_to_i64(end_rel_us, "end_rel_us")?;
        stmt.execute(params![
            run_id,
            u64_to_i64(run.start_ts_us, "start_ts_us")?,
            u64_to_i64(run.start_rel_us, "start_rel_us")?,
            u64_to_i64(run.last_ts_us, "last_ts_us")?,
            u64_to_i64(run.last_rel_us, "last_rel_us")?,
            u64_to_i64(run.interval_us.get(), "interval_us")?,
            run.count,
            i64::from(run.process_id.as_u32()),
            u64_to_i64(run.thread_id.as_u64(), "thread_id")?,
            i64::from(run.status.bits()),
            run.stack_id.get(),
        ])?;
        let shape = stacks.shape(run.stack_id)?;
        self.bucket_accumulator.add_run(tx, &run, shape)
    }

    pub(super) fn next_run_id(&self) -> i64 {
        self.next_run_id
    }

    pub(super) fn logical_sample_count(&self) -> i64 {
        self.logical_sample_count
    }
}

impl StackInterner {
    pub(super) fn intern(&mut self, tx: &Transaction<'_>, frames: &[u32]) -> Result<StackId> {
        if let Some(stack_id) = self.cache.get(frames).copied() {
            return Ok(stack_id);
        }
        let stack_id = StackId::from_index(self.shapes.len())?;
        let sql_stack_id = stack_id.get();
        let root_frame_id = frames.first().copied().map(i64::from);
        let leaf_frame_id = frames.last().copied().map(i64::from);
        let shape = StackShape::new(frames);
        tx.prepare_cached(
            "INSERT INTO stack(stack_id, depth, root_frame_id, leaf_frame_id)
             VALUES (?1, ?2, ?3, ?4)",
        )?
        .execute(params![
            sql_stack_id,
            usize_to_i64(frames.len(), "stack depth")?,
            root_frame_id,
            leaf_frame_id
        ])?;
        let mut insert_stack_frame = tx.prepare_cached(
            "INSERT INTO stack_frame(stack_id, depth_from_root, frame_id)
             VALUES (?1, ?2, ?3)",
        )?;
        for (depth, frame_id) in frames.iter().enumerate() {
            insert_stack_frame.execute(params![
                sql_stack_id,
                usize_to_i64(depth, "stack depth")?,
                i64::from(*frame_id)
            ])?;
        }
        let mut insert_contains = tx.prepare_cached(
            "INSERT INTO stack_contains_frame(stack_id, frame_id)
             VALUES (?1, ?2)",
        )?;
        for frame_id in shape.unique_frames.iter().copied() {
            insert_contains.execute(params![sql_stack_id, i64::from(frame_id)])?;
        }
        let mut insert_edge = tx.prepare_cached(
            "INSERT INTO stack_edge(stack_id, parent_frame_id, child_frame_id)
             VALUES (?1, ?2, ?3)",
        )?;
        for (parent_frame_id, child_frame_id) in shape.unique_edges.iter().copied() {
            insert_edge.execute(params![
                sql_stack_id,
                i64::from(parent_frame_id),
                i64::from(child_frame_id)
            ])?;
        }
        self.cache.insert(frames.to_vec(), stack_id);
        self.shapes.push(shape);
        Ok(stack_id)
    }

    fn shape(&self, stack_id: StackId) -> Result<&StackShape> {
        let index = stack_id.index()?;
        self.shapes
            .get(index)
            .ok_or_else(|| anyhow::anyhow!("missing stack shape for stack {index}"))
    }

    pub(super) fn len(&self) -> usize {
        self.shapes.len()
    }
}

fn insert_bucket_counts(tx: &Transaction<'_>, accumulator: &mut BucketAccumulator) -> Result<()> {
    let bucket_us = u64_to_i64(accumulator.bucket_us.get(), "bucket_us")?;
    let mut insert_total = tx.prepare_cached(
        "INSERT INTO sample_bucket(bucket_us, bucket_start_us, thread_id, process_id, samples)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(bucket_us, bucket_start_us, thread_id, process_id)
         DO UPDATE SET samples = samples + excluded.samples",
    )?;
    for (key, samples) in accumulator.total_counts.drain() {
        insert_total.execute(params![
            bucket_us,
            u64_to_i64(key.bucket_start, "bucket_start_us")?,
            u64_to_i64(key.thread_id.as_u64(), "thread_id")?,
            i64::from(key.process_id.as_u32()),
            samples,
        ])?;
    }
    let mut insert_bucket = tx.prepare_cached(
        "INSERT INTO frame_bucket(
            bucket_us, bucket_start_us, thread_id, process_id, kind, frame_id, samples
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(bucket_us, bucket_start_us, thread_id, process_id, kind, frame_id)
         DO UPDATE SET samples = samples + excluded.samples",
    )?;
    for (sort, counts) in [
        (TopSort::SelfTime, &mut accumulator.self_counts),
        (TopSort::Cumulative, &mut accumulator.cumulative_counts),
    ] {
        for (key, samples) in counts.drain() {
            insert_bucket.execute(params![
                bucket_us,
                u64_to_i64(key.bucket.bucket_start, "bucket_start_us")?,
                u64_to_i64(key.bucket.thread_id.as_u64(), "thread_id")?,
                i64::from(key.bucket.process_id.as_u32()),
                sort.as_str(),
                i64::from(key.frame_id),
                samples,
            ])?;
        }
    }
    let mut insert_edge_bucket = tx.prepare_cached(
        "INSERT INTO edge_bucket(
            bucket_us, bucket_start_us, thread_id, process_id,
            parent_frame_id, child_frame_id, samples
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(
            bucket_us, bucket_start_us, thread_id, process_id,
            parent_frame_id, child_frame_id
         ) DO UPDATE SET samples = samples + excluded.samples",
    )?;
    for (key, samples) in accumulator.edge_counts.drain() {
        insert_edge_bucket.execute(params![
            bucket_us,
            u64_to_i64(key.bucket.bucket_start, "bucket_start_us")?,
            u64_to_i64(key.bucket.thread_id.as_u64(), "thread_id")?,
            i64::from(key.bucket.process_id.as_u32()),
            i64::from(key.parent_frame_id),
            i64::from(key.child_frame_id),
            samples,
        ])?;
    }
    Ok(())
}

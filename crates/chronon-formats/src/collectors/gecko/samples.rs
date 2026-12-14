//! Gecko sample spool state.

use std::io::{self, Read, Write};

use super::state::ThreadState;
use super::thread::ThreadData as InternalThreadData;
use super::{StackIdx, ThreadKey};
use crate::collectors::spool::{
    read_i32, read_u64, read_u64_opt, SpoolDir, SpoolRecord, ThreadSpool,
};

const GECKO_THREAD_SPOOL_MAGIC: &[u8] = b"CHGTSPL3";

/// A single sample record, used both as in-flight pending state and as
/// deserialized spool data.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct SampleRecord {
    // Delta from the previous run's end to this run's first observation.
    delta_us: u64,
    span_us: u64,
    pub(super) stack_idx: Option<StackIdx>,
    weight: u64,
    can_merge: bool,
}

impl SampleRecord {
    fn extend(&mut self, delta_us: u64, count: u64) {
        debug_assert!(count > 0);
        self.span_us = self.span_us.saturating_add(delta_us);
        self.weight = self.weight.saturating_add(count);
    }

    /// Yield (delta in microseconds, weight) for the first and last samples.
    /// Firefox uses neighboring timestamps to draw the activity graph.
    pub(super) fn rows(&self) -> impl Iterator<Item = (u64, u64)> {
        let first = (self.delta_us, self.weight.div_ceil(2));
        let last = (self.weight > 1).then_some((self.span_us, self.weight / 2));
        std::iter::once(first).chain(last)
    }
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
        writer.write_all(&self.weight.to_le_bytes())?;
        if self.weight > 1 {
            writer.write_all(&self.span_us.to_le_bytes())?;
        }
        Ok(())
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
        record.span_us = match record.weight {
            0 => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "empty Gecko sample run",
                ))
            }
            1 => 0,
            _ => read_u64(reader)?,
        };
        record.can_merge = false;
        Ok(true)
    }
}

/// Per-thread sample spool, interval state, and Gecko tables.
pub(super) struct GeckoThread {
    pub(super) data: InternalThreadData,
    pub(super) spool: Option<ThreadSpool<SampleRecord>>,
    pub(super) state: ThreadState,
    pub(super) last_timestamp_us: Option<u64>,
    pub(super) has_non_default_weight: bool,
}

impl GeckoThread {
    pub(super) fn new(pid: i32, tid: u64, is_main: bool) -> Self {
        Self {
            data: InternalThreadData::new(pid, tid, is_main),
            spool: None,
            state: ThreadState::default(),
            last_timestamp_us: None,
            has_non_default_weight: false,
        }
    }

    pub(super) fn push_sample(
        &mut self,
        spool_dir: &SpoolDir,
        thread_key: ThreadKey,
        timestamp_us: u64,
        stack_idx: Option<StackIdx>,
        can_merge: bool,
    ) -> io::Result<usize> {
        if self.spool.is_none() {
            self.spool = Some(spool_dir.create_spool(format!("{thread_key}.samples"))?);
        }

        // A backward timestamp records a zero delta but still becomes the base
        // for the next sample.
        let delta_us = self.last_timestamp_us.map_or(timestamp_us, |previous_us| {
            timestamp_us.saturating_sub(previous_us)
        });
        self.last_timestamp_us = Some(timestamp_us);
        Ok(usize::from(
            self.push_record(delta_us, stack_idx, can_merge)?,
        ))
    }

    fn push_record(
        &mut self,
        delta_us: u64,
        stack_idx: Option<StackIdx>,
        can_merge: bool,
    ) -> io::Result<bool> {
        let spool = self
            .spool
            .as_mut()
            .ok_or_else(|| io::Error::other("thread spool was not initialized"))?;
        if spool.coalesce_pending_with(|pending| {
            if can_merge && pending.can_merge && pending.stack_idx == stack_idx {
                pending.extend(delta_us, 1);
                self.has_non_default_weight |= pending.weight > 2;
                true
            } else {
                false
            }
        })? {
            return Ok(false);
        }

        spool.replace_pending_with(|_| SampleRecord {
            delta_us,
            span_us: 0,
            stack_idx,
            weight: 1,
            can_merge,
        })?;
        Ok(true)
    }

    /// Extend the pending run without materializing its logical samples.
    ///
    /// This fails once the first record has left the pending slot.
    pub(super) fn extend_last_sample(&mut self, timestamp_us: u64, count: u64) -> io::Result<()> {
        let Some(previous) = self.last_timestamp_us.replace(timestamp_us) else {
            return Err(io::Error::other("Gecko run has no first sample"));
        };
        let delta_us = timestamp_us.saturating_sub(previous);
        let spool = self
            .spool
            .as_mut()
            .ok_or_else(|| io::Error::other("thread spool was not initialized"))?;
        if spool.coalesce_pending_with(|pending| {
            pending.extend(delta_us, count);
            self.has_non_default_weight |= pending.weight > 2;
            true
        })? {
            Ok(())
        } else {
            Err(io::Error::other("Gecko run was already flushed"))
        }
    }
}

//! Payload decompression, scalar cursors, and status/frame byte-plane transforms.
//! This module does not interpret stream identities or maintain stack history.

use super::super::error::{Error, Result};
use super::super::varint::{self, ReadCursor};
use super::header::{BlockHeader, ColumnCodec, ColumnLayout};
use super::COLUMN_NAMES;
use std::io::Read;

/// Decoded payloads and reusable decompression scratch. Fields name each
/// column's meaning; only the frame column permits indexed historical access.
pub(super) struct DecodedColumns {
    pub(super) dictionary: Column,
    pub(super) streams: Column,
    pub(super) timestamps: Column,
    pub(super) statuses: Column,
    pub(super) edits: Column,
    pub(super) frames: FrameColumn,
    decompressor: zstd::bulk::Decompressor<'static>,
    compressed: Vec<u8>,
    status_scratch: Vec<u8>,
}

impl DecodedColumns {
    pub(super) fn new() -> Result<Self> {
        Ok(Self {
            dictionary: Column::default(),
            streams: Column::default(),
            timestamps: Column::default(),
            statuses: Column::default(),
            edits: Column::default(),
            frames: FrameColumn::default(),
            decompressor: zstd::bulk::Decompressor::new()?,
            compressed: Vec::new(),
            status_scratch: Vec::new(),
        })
    }

    /// The caller validates all descriptors before any payload controls allocation.
    /// On failure, buffers may be partially replaced; discard the decoder.
    pub(super) fn load(&mut self, input: &mut dyn Read, header: &BlockHeader) -> Result<()> {
        for (i, bytes) in [
            &mut self.dictionary.bytes,
            &mut self.streams.bytes,
            &mut self.timestamps.bytes,
            &mut self.statuses.bytes,
            &mut self.edits.bytes,
            &mut self.frames.bytes,
        ]
        .into_iter()
        .enumerate()
        {
            let ColumnLayout { raw, stored, codec } = header.columns[i];
            bytes.resize(raw, 0);
            match codec {
                ColumnCodec::Raw => input.read_exact(bytes)?,
                ColumnCodec::Constant => {
                    let mut value = [0];
                    input.read_exact(&mut value)?;
                    bytes.fill(value[0]);
                }
                ColumnCodec::Zstd => {
                    self.compressed.resize(stored, 0);
                    input.read_exact(&mut self.compressed)?;
                    let size = self
                        .decompressor
                        .decompress_to_buffer(&self.compressed, bytes.as_mut_slice())
                        .map_err(Error::Decompression)?;
                    if size != raw {
                        return Err(Error::DecompressedColumnSize {
                            column: COLUMN_NAMES[i],
                            expected: raw,
                            actual: size,
                        });
                    }
                }
            }
        }
        unpack_statuses(
            &self.statuses.bytes,
            header.count as usize,
            &mut self.status_scratch,
        )?;
        std::mem::swap(&mut self.statuses.bytes, &mut self.status_scratch);
        self.frames.reset()?;
        for column in [
            &mut self.dictionary,
            &mut self.streams,
            &mut self.timestamps,
            &mut self.statuses,
            &mut self.edits,
        ] {
            column.pos = 0;
        }
        Ok(())
    }

    pub(super) fn exhausted(&self) -> bool {
        self.dictionary.exhausted()
            && self.streams.exhausted()
            && self.timestamps.exhausted()
            && self.statuses.exhausted()
            && self.edits.exhausted()
            && self.frames.exhausted()
    }
}

#[derive(Default)]
pub(super) struct Column {
    bytes: Vec<u8>,
    pos: usize,
}

impl Column {
    pub(super) fn read_u64(&mut self) -> Result<u64> {
        let mut cursor = ReadCursor::from_offset(&self.bytes, self.pos);
        let value = varint::decode_u64(&mut cursor)?;
        self.pos = cursor.pos();
        Ok(value)
    }

    pub(super) fn read_u32(&mut self) -> Result<u32> {
        u32::try_from(self.read_u64()?).map_err(|_| Error::InvalidVarint)
    }

    pub(super) fn peek_u32(&self) -> Result<u32> {
        varint::decode_u32(&mut ReadCursor::from_offset(&self.bytes, self.pos))
    }

    pub(super) fn read_byte(&mut self) -> Result<u8> {
        let value = *self.bytes.get(self.pos).ok_or(Error::UnexpectedEof)?;
        self.pos += 1;
        Ok(value)
    }

    pub(super) fn exhausted(&self) -> bool {
        self.pos == self.bytes.len()
    }
}

/// Frame indices stored as one to four byte planes. `next` counts frames,
/// not bytes; copied ranges may refer only to indices before that position.
#[derive(Default)]
pub(super) struct FrameColumn {
    bytes: Vec<u8>,
    width: u8,
    plane_len: usize,
    next: usize,
}

impl FrameColumn {
    fn reset(&mut self) -> Result<()> {
        // Empty and width-only columns both represent zero frame indices.
        let width = self.bytes.first().copied().unwrap_or(1);
        if !(1..=4).contains(&width)
            || !self
                .bytes
                .len()
                .saturating_sub(1)
                .is_multiple_of(usize::from(width))
        {
            return Err(Error::InvalidLayout("invalid frame byte planes"));
        }
        self.width = width;
        self.plane_len = self.bytes.len().saturating_sub(1) / usize::from(width);
        self.next = 0;
        Ok(())
    }

    fn exhausted(&self) -> bool {
        self.next == self.plane_len
    }

    // Keep this bounds/advance adapter inline; outlining it regressed deep-stack replay.
    #[inline(always)]
    pub(super) fn append(
        &mut self,
        stack: &mut Vec<u32>,
        added: usize,
        frame_count: u32,
    ) -> Result<()> {
        if added == 0 {
            return Ok(());
        }
        if added > self.plane_len - self.next {
            return Err(Error::UnexpectedEof);
        }
        self.append_range(stack, self.next, added, frame_count)?;
        self.next += added;
        Ok(())
    }

    /// Validate before the caller reserves stack capacity or clears its stack.
    pub(super) fn history(&self, start: usize, len: usize) -> Result<FrameRange<'_>> {
        if self.bytes.is_empty() {
            return Err(Error::UnexpectedEof);
        }
        if start > self.next || len == 0 || len > self.next - start {
            return Err(Error::InvalidLayout("stack copy exceeds earlier frames"));
        }
        Ok(FrameRange {
            column: self,
            start,
            len,
        })
    }

    fn append_range(
        &self,
        stack: &mut Vec<u32>,
        start: usize,
        added: usize,
        frame_count: u32,
    ) -> Result<()> {
        stack
            .try_reserve(added)
            .map_err(|_| Error::ResourceLimit("stack depth"))?;
        let width = usize::from(self.width);
        let count = self.plane_len;
        let plane = |i| &self.bytes[1 + i * count + start..][..added];
        let previous_len = stack.len();
        // Extend from equal-length planes so byte conversion can run in batches.
        // Check the resulting indices in a separate pass.
        match width {
            1 => stack.extend(plane(0).iter().copied().map(u32::from)),
            2 => stack.extend(
                plane(0)
                    .iter()
                    .zip(plane(1))
                    .map(|(&a, &b)| u32::from(u16::from_le_bytes([a, b]))),
            ),
            3 => stack.extend(
                plane(0)
                    .iter()
                    .zip(plane(1))
                    .zip(plane(2))
                    .map(|((&a, &b), &c)| u32::from_le_bytes([a, b, c, 0])),
            ),
            4 => stack.extend(
                plane(0)
                    .iter()
                    .zip(plane(1))
                    .zip(plane(2))
                    .zip(plane(3))
                    .map(|(((&a, &b), &c), &d)| u32::from_le_bytes([a, b, c, d])),
            ),
            _ => unreachable!("FrameColumn::reset validated frame width"),
        }
        if let Some(&index) = stack[previous_len..]
            .iter()
            .find(|&&index| index >= frame_count)
        {
            return Err(Error::InvalidFrameIndex {
                index,
                count: frame_count,
            });
        }
        Ok(())
    }
}

/// A checked range of already-consumed frames; constructing it cannot mutate a stack.
pub(super) struct FrameRange<'a> {
    column: &'a FrameColumn,
    start: usize,
    len: usize,
}

impl FrameRange<'_> {
    pub(super) fn append_to(&self, stack: &mut Vec<u32>, frame_count: u32) -> Result<()> {
        self.column
            .append_range(stack, self.start, self.len, frame_count)
    }
}

// Keep constant flags once. Store only the varying flags as bit planes.
pub(super) fn pack_statuses(statuses: &[u8], packed: &mut Vec<u8>) {
    packed.clear();
    let first = statuses[0];
    let varying = statuses
        .iter()
        .fold(0, |mask, &status| mask | (status ^ first));
    if varying == 0 {
        packed.push(first);
        return;
    }
    packed.extend_from_slice(&[varying, first & !varying]);
    for bit in 0..8 {
        if varying & (1 << bit) != 0 {
            let (chunks, remainder) = statuses.as_chunks::<8>();
            packed.extend(chunks.iter().map(|chunk| {
                let flags = (u64::from_le_bytes(*chunk) >> bit) & 0x0101_0101_0101_0101;
                // Each flag is the low bit of one byte. Multiplication gathers
                // these bits into the high byte in sample order.
                (flags.wrapping_mul(0x0102_0408_1020_4080) >> 56) as u8
            }));
            if !remainder.is_empty() {
                packed.push(
                    remainder
                        .iter()
                        .enumerate()
                        .fold(0, |byte, (i, &status)| byte | (((status >> bit) & 1) << i)),
                );
            }
        }
    }
}

// Expand one packed flag byte to eight status bytes without a per-sample loop.
const STATUS_BITS: [u64; 256] = {
    let mut table = [0; 256];
    let mut packed = 0;
    while packed < table.len() {
        let mut bytes = [0; 8];
        let mut bit = 0;
        while bit < 8 {
            bytes[bit] = ((packed >> bit) & 1) as u8;
            bit += 1;
        }
        table[packed] = u64::from_le_bytes(bytes);
        packed += 1;
    }
    table
};

pub(super) fn unpack_statuses(packed: &[u8], count: usize, statuses: &mut Vec<u8>) -> Result<()> {
    statuses.clear();
    if packed.len() == 1 {
        statuses.resize(count, packed[0]);
        return Ok(());
    }
    let (&varying, rest) = packed.split_first().ok_or(Error::UnexpectedEof)?;
    let (&constant, planes) = rest.split_first().ok_or(Error::UnexpectedEof)?;
    let plane_len = count.div_ceil(8);
    if varying == 0
        || varying & constant != 0
        || planes.len() != varying.count_ones() as usize * plane_len
    {
        return Err(Error::InvalidLayout("invalid status bit planes"));
    }
    statuses.resize(count, constant);
    let mut planes = planes.chunks_exact(plane_len);
    for bit in 0..8 {
        if varying & (1 << bit) == 0 {
            continue;
        }
        let plane = planes.next().unwrap();
        if !count.is_multiple_of(8) && plane[plane_len - 1] >> (count % 8) != 0 {
            return Err(Error::InvalidLayout("nonzero status padding"));
        }
        let (chunks, remainder) = statuses.as_chunks_mut::<8>();
        for (chunk, &packed) in chunks.iter_mut().zip(plane) {
            let current = u64::from_le_bytes(*chunk);
            let expanded = STATUS_BITS[usize::from(packed)] << bit;
            *chunk = (current | expanded).to_le_bytes();
        }
        for (i, status) in remainder.iter_mut().enumerate() {
            *status |= ((plane[plane_len - 1] >> i) & 1) << bit;
        }
    }
    Ok(())
}

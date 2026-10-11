//! Compact headers for independently decodable sample blocks.

use std::io::Read;

use super::super::error::{Error, Result};
use super::super::varint::{self, ReadCursor};
use super::{
    COLUMN_COUNT, COLUMN_NAMES, DICTIONARY, EDITS, MAX_BLOCK_BYTES, MAX_BLOCK_SAMPLES, STATUSES,
    STREAMS, TIMESTAMPS,
};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
#[repr(u32)]
pub(super) enum ColumnCodec {
    #[default]
    Raw = 0,
    Zstd = 1,
    Constant = 2,
}
// One length byte, two u64 varints, two u32 varints, and two u32
// varints per column. The decoded block limits usually need fewer bytes.
pub(super) const MAX_HEADER_SIZE: usize = 1 + 2 * 10 + 2 * 5 + COLUMN_COUNT * 2 * 5;

#[derive(Clone, Copy, Default)]
pub(super) struct ColumnLayout {
    pub raw: usize,
    pub stored: usize,
    pub codec: ColumnCodec,
}

pub(super) struct BlockHeader {
    pub base: u64,
    pub interval: u64,
    pub count: u32,
    pub streams: u32,
    pub columns: [ColumnLayout; COLUMN_COUNT],
}

impl BlockHeader {
    pub(super) fn encode(&self, bytes: &mut Vec<u8>) {
        bytes.clear();
        bytes.push(0);
        varint::write_u64(bytes, self.base);
        varint::write_u64(bytes, self.interval);
        varint::write_u32(bytes, self.count);
        varint::write_u32(bytes, self.streams);
        for column in self.columns {
            varint::write_u32(bytes, (column.raw as u32) << 2 | column.codec as u32);
            if column.codec == ColumnCodec::Zstd {
                varint::write_u32(bytes, column.stored as u32);
            }
        }
        debug_assert!(bytes.len() <= MAX_HEADER_SIZE);
        bytes[0] = bytes.len() as u8;
    }

    pub(super) fn read(input: &mut dyn Read) -> Result<Option<Self>> {
        let mut bytes = [0; MAX_HEADER_SIZE];
        if input.read(&mut bytes[..1])? == 0 {
            return Ok(None);
        }
        let size = usize::from(bytes[0]);
        if size == 0 || size > MAX_HEADER_SIZE {
            return Err(Error::InvalidLayout("invalid block header length"));
        }
        input.read_exact(&mut bytes[1..size])?;
        let mut cursor = ReadCursor::new(&bytes[1..size]);
        let base = varint::decode_u64(&mut cursor)?;
        let interval = varint::decode_u64(&mut cursor)?;
        let count = varint::decode_u32(&mut cursor)?;
        let streams = varint::decode_u32(&mut cursor)?;
        let mut columns = [ColumnLayout::default(); COLUMN_COUNT];
        for (i, column) in columns.iter_mut().enumerate() {
            let descriptor = varint::decode_u32(&mut cursor)?;
            column.raw = (descriptor >> 2) as usize;
            column.codec = match descriptor & 3 {
                0 => ColumnCodec::Raw,
                1 => ColumnCodec::Zstd,
                2 => ColumnCodec::Constant,
                code => {
                    return Err(Error::InvalidColumnCodec {
                        column: COLUMN_NAMES[i],
                        code,
                    })
                }
            };
            column.stored = match column.codec {
                ColumnCodec::Raw => column.raw,
                ColumnCodec::Constant => 1,
                ColumnCodec::Zstd => varint::decode_u32(&mut cursor)? as usize,
            };
        }
        if cursor.remaining() != 0 {
            return Err(Error::InvalidLayout("trailing block header bytes"));
        }
        Ok(Some(Self {
            base,
            interval,
            count,
            streams,
            columns,
        }))
    }

    /// Check every descriptor before any column can allocate or read payloads.
    pub(super) fn validate(&self, remaining_samples: u32, compression: bool) -> Result<()> {
        let count = self.count;
        let stream_count = self.streams;
        if count == 0
            || count > MAX_BLOCK_SAMPLES
            || count > remaining_samples
            || stream_count == 0
            || stream_count > count
        {
            return Err(Error::InvalidLayout("invalid block sample or stream count"));
        }
        let mut raw_total = 0usize;
        for (i, &ColumnLayout { raw, stored, codec }) in self.columns.iter().enumerate() {
            raw_total = raw_total
                .checked_add(raw)
                .ok_or(Error::ResourceLimit("sample block"))?;
            let valid = match codec {
                ColumnCodec::Raw => stored == raw,
                ColumnCodec::Zstd => compression && stored < raw && stored > 0,
                ColumnCodec::Constant => stored == 1 && raw > 1,
            };
            if raw_total > MAX_BLOCK_BYTES || !valid {
                return Err(Error::InvalidColumnSize {
                    column: COLUMN_NAMES[i],
                    raw,
                    stored,
                });
            }
            if (i == DICTIONARY && raw < stream_count as usize * 2)
                || (matches!(i, STREAMS | TIMESTAMPS | EDITS) && raw < count as usize)
                || (i == STATUSES
                    && raw != 1
                    && (raw < 3 || raw > 2 + (count as usize).div_ceil(8) * 8))
            {
                return Err(Error::InvalidLayout(
                    "column size disagrees with sample count",
                ));
            }
        }
        Ok(())
    }
}

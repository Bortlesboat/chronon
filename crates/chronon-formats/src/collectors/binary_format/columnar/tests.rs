use super::super::error::{Error, Result};
use super::super::types::{DecodedSample, ReplayRecordRef};
use super::super::varint;
use super::columns::{pack_statuses, unpack_statuses};
use super::encoder::shared_prefix;
use super::header::{BlockHeader, ColumnCodec, MAX_HEADER_SIZE};
use super::*;
use chronon_model::ThreadStatus;
use std::io::Cursor;
use std::io::Write;

fn sample(stream: u64, timestamp_us: u64) -> DecodedSample {
    DecodedSample {
        thread_id: NativeThreadId::try_from(stream % 5 + 1).unwrap(),
        process_id: ProfileProcessId::from_wire((stream / 5 + 1) as u32).unwrap(),
        timestamp_us,
        status: ThreadStatus::from_bits_truncate((timestamp_us % 64) as u32),
    }
}

fn decoder(bytes: Vec<u8>, count: u32, compressed: bool) -> BlockDecoder {
    BlockDecoder::new(Box::new(Cursor::new(bytes)), count, 4096, compressed).unwrap()
}

fn read_all(
    bytes: Vec<u8>,
    count: u32,
    compressed: bool,
) -> Result<Vec<(DecodedSample, Vec<u32>)>> {
    let mut reader = decoder(bytes, count, compressed);
    let mut samples = Vec::new();
    while let Some(sample) = reader.next_sample() {
        let sample = sample?;
        samples.push((
            DecodedSample {
                thread_id: sample.thread_id,
                process_id: sample.process_id,
                timestamp_us: sample.timestamp_us,
                status: sample.status,
            },
            sample.frames.to_vec(),
        ));
    }
    Ok(samples)
}

fn blocks(bytes: &[u8]) -> Vec<(&[u8], u32)> {
    let mut result = Vec::new();
    let mut pos = 0;
    while pos < bytes.len() {
        let header = BlockHeader::read(&mut &bytes[pos..]).unwrap().unwrap();
        let size = usize::from(bytes[pos])
            + header
                .columns
                .iter()
                .map(|column| column.stored)
                .sum::<usize>();
        result.push((&bytes[pos..pos + size], header.count));
        pos += size;
    }
    result
}

#[test]
fn fixed_wire_example() {
    let mut encoder = BlockEncoder::new(false).unwrap();
    let mut bytes = Vec::new();
    let mut metadata = sample(0, 1000);
    metadata.thread_id = NativeThreadId::try_from(7).unwrap();
    metadata.process_id = ProfileProcessId::from_wire(9).unwrap();
    metadata.status = ThreadStatus::ON_CPU;
    encoder
        .write_sample(&mut bytes, metadata, &[3, 4], 100)
        .unwrap();
    encoder.flush(&mut bytes).unwrap();
    let expected = [
        12, // header length, including this byte
        232, 7,   // base timestamp: 1000
        100, // interval: 100
        1, 1, // one sample and one stream
        8, 4, 4, 4, 8, 12, // six raw column descriptors: length << 2
        7, 9, // tid, pid
        0, // stream index
        0, // timestamp residual
        2, // ON_CPU
        1, 2, // retain zero frames, add two
        1, 3, 4, // one byte plane, then frame indices
    ];
    assert_eq!(bytes, expected);
    assert_eq!(
        read_all(expected.to_vec(), 1, false).unwrap(),
        [(metadata, vec![3, 4])]
    );
}

#[test]
fn interleaved_streams_roundtrip_across_independent_blocks() {
    for compressed in [false, true] {
        let mut encoder = BlockEncoder::new(compressed).unwrap();
        let mut bytes = Vec::new();
        let mut expected = Vec::new();
        let mut random = 0x123456789abcdefu64;
        for i in 0..160 * 33 {
            if i == 160 * 16 {
                encoder.flush(&mut bytes).unwrap();
            }
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            let metadata = sample(i % 160, random);
            // Grow each stream's stack, then return it to empty.
            let stack = (0..(i / 160 % 32))
                .map(|frame| frame as u32)
                .collect::<Vec<_>>();
            encoder
                .write_sample(&mut bytes, metadata, &stack, 1000)
                .unwrap();
            expected.push((metadata, stack));
        }
        encoder.flush(&mut bytes).unwrap();
        assert_eq!(
            read_all(bytes.clone(), expected.len() as u32, compressed).unwrap(),
            expected
        );
        let blocks = blocks(&bytes);
        assert!(blocks.len() > 1);
        let mut pos = 0;
        for (block, count) in blocks {
            let end = pos + count as usize;
            assert_eq!(
                read_all(block.to_vec(), count, compressed).unwrap(),
                expected[pos..end]
            );
            pos = end;
        }
    }
}

#[test]
fn timestamp_extremes_and_interval_changes_are_lossless() {
    for interval in [0, 1, 1000, u64::MAX] {
        let mut encoder = BlockEncoder::new(true).unwrap();
        let mut bytes = Vec::new();
        let timestamps = [0, u64::MAX, 1, 1 << 63, (1 << 63) - 1, 0, 0];
        for (i, &timestamp) in timestamps.iter().enumerate() {
            encoder
                .write_sample(
                    &mut bytes,
                    sample(0, timestamp),
                    &[0],
                    if i < 3 { interval } else { 0 },
                )
                .unwrap();
        }
        encoder.flush(&mut bytes).unwrap();
        let decoded = read_all(bytes, timestamps.len() as u32, true).unwrap();
        assert_eq!(
            decoded
                .iter()
                .map(|(metadata, _)| metadata.timestamp_us)
                .collect::<Vec<_>>(),
            timestamps
        );
    }
}

#[test]
fn constant_columns_save_space_without_zstd() {
    for compressed in [false, true] {
        let mut encoder = BlockEncoder::new(compressed).unwrap();
        let mut bytes = Vec::new();
        let metadata = sample(0, 1000);
        for _ in 0..12_000 {
            encoder
                .write_sample(&mut bytes, metadata, &[1, 2], 0)
                .unwrap();
        }
        encoder.flush(&mut bytes).unwrap();
        assert!(bytes.len() < if compressed { 200 } else { 12_100 });
        let decoded = read_all(bytes, 12_000, compressed).unwrap();
        assert_eq!(decoded.len(), 12_000);
        assert!(decoded
            .iter()
            .all(|(actual, frames)| *actual == metadata && frames.as_slice() == [1, 2]));
    }
}

#[test]
fn replay_batches_bound_runs_and_strip_unknown_status_bits() {
    let mut encoder = BlockEncoder::new(true).unwrap();
    let mut bytes = Vec::new();
    for i in 0..MAX_BLOCK_SAMPLES + 3 {
        let mut metadata = sample(0, u64::from(i));
        metadata.status = ThreadStatus::from_bits_retain((i & 255) | (1 << 31));
        encoder
            .write_sample(&mut bytes, metadata, &[1, 2], 1)
            .unwrap();
    }
    encoder.flush(&mut bytes).unwrap();
    let mut reader = decoder(bytes, MAX_BLOCK_SAMPLES + 3, true);
    let mut count = 0;
    let mut check = |timestamp, status: ThreadStatus| {
        assert_eq!(timestamp, u64::from(count));
        assert_eq!(status.bits(), count & 255 & ThreadStatus::all().bits());
        count += 1;
    };
    let mut longest = 0;
    while let Some(kind) = reader.decode_next_record() {
        match reader.record(kind.unwrap()) {
            ReplayRecordRef::Sample(sample) => check(sample.timestamp_us, sample.status),
            ReplayRecordRef::Repeat(run) => {
                assert!(run.entries.len() <= MAX_REPEAT_RUN_LEN);
                longest = longest.max(run.entries.len());
                for entry in run.entries {
                    check(entry.timestamp_us, entry.status);
                }
            }
        }
    }
    assert_eq!(count, MAX_BLOCK_SAMPLES + 3);
    assert_eq!(longest, MAX_REPEAT_RUN_LEN);
}

#[test]
fn malformed_and_truncated_blocks_are_rejected() {
    for compressed in [false, true] {
        let mut encoder = BlockEncoder::new(compressed).unwrap();
        let mut bytes = Vec::new();
        for i in 0..128 {
            encoder
                .write_sample(&mut bytes, sample(i % 3, i * 1000), &[1, 2, 3], 1000)
                .unwrap();
        }
        encoder.flush(&mut bytes).unwrap();
        for end in 0..bytes.len() {
            assert!(
                read_all(bytes[..end].to_vec(), 128, compressed).is_err(),
                "accepted {end} bytes"
            );
        }
        for count in [0, 127, 129, u32::MAX] {
            assert!(read_all(bytes.clone(), count, compressed).is_err());
        }
        for size in [0, 1, MAX_HEADER_SIZE as u8 + 1] {
            let mut corrupt = bytes.clone();
            corrupt[0] = size;
            assert!(read_all(corrupt, 128, compressed).is_err());
        }
        let mut trailing = bytes.clone();
        trailing.insert(usize::from(trailing[0]), 0);
        trailing[0] += 1;
        assert!(read_all(trailing, 128, compressed).is_err());
        // Ten continuation bytes cannot encode a u64 base timestamp.
        let mut overflow = vec![11];
        overflow.extend([255; 10]);
        assert!(read_all(overflow, 128, compressed).is_err());
        for field in 0..6 {
            let mut header = BlockHeader::read(&mut bytes.as_slice()).unwrap().unwrap();
            match field {
                0 => header.count = 0,
                1 => header.count = MAX_BLOCK_SAMPLES + 1,
                2 => header.streams = 0,
                3 => header.streams = 129,
                4 => header.columns[0].raw = MAX_BLOCK_BYTES + 1,
                5 => {
                    header.columns[0].codec = ColumnCodec::Zstd;
                    header.columns[0].stored = 0;
                }
                _ => unreachable!(),
            }
            let mut corrupt = Vec::new();
            header.encode(&mut corrupt);
            corrupt.extend_from_slice(&bytes[usize::from(bytes[0])..]);
            let error = read_all(corrupt, 128, compressed).unwrap_err();
            if field >= 4 {
                assert!(matches!(
                    error,
                    Error::InvalidColumnSize {
                        column: "stream dictionary",
                        ..
                    }
                ));
            }
        }
        // Reserved codec tags cannot be constructed through ColumnCodec.
        let mut corrupt = bytes.clone();
        let mut cursor = varint::ReadCursor::new(&corrupt[1..]);
        varint::decode_u64(&mut cursor).unwrap();
        varint::decode_u64(&mut cursor).unwrap();
        varint::decode_u32(&mut cursor).unwrap();
        varint::decode_u32(&mut cursor).unwrap();
        let descriptor = 1 + cursor.pos();
        corrupt[descriptor] |= 3;
        assert!(matches!(
            read_all(corrupt, 128, compressed),
            Err(Error::InvalidColumnCodec {
                column: "stream dictionary",
                code: 3
            })
        ));
    }
}

#[test]
fn invalid_stream_stack_and_frame_references_are_rejected() {
    let mut encoder = BlockEncoder::new(false).unwrap();
    let mut bytes = Vec::new();
    encoder
        .write_sample(&mut bytes, sample(1, 1), &[1, 2], 1)
        .unwrap();
    encoder.flush(&mut bytes).unwrap();
    let header_size = usize::from(bytes[0]);
    let width_offset = bytes.len() - 3;
    for (offset, value) in [
        (header_size, 0),       // invalid tid
        (header_size + 1, 0),   // invalid pid
        (header_size + 2, 1),   // invalid stream index
        (header_size + 5, 0),   // repeat before first stack
        (header_size + 5, 2),   // nonexistent shared prefix
        (header_size + 6, 127), // more frames than the column contains
        (width_offset, 0),      // missing frame width
        (width_offset, 3),      // unequal plane lengths
        (width_offset, 5),      // excessive frame width
    ] {
        let mut corrupt = bytes.clone();
        corrupt[offset] = value;
        let error = read_all(corrupt, 1, false).unwrap_err();
        if offset == header_size + 2 {
            assert!(matches!(
                error,
                Error::InvalidStreamIndex { index: 1, count: 1 }
            ));
        }
    }
    let mut reader = BlockDecoder::new(Box::new(Cursor::new(bytes)), 1, 2, false).unwrap();
    assert!(matches!(
        reader.next_sample(),
        Some(Err(Error::InvalidFrameIndex { index: 2, count: 2 }))
    ));
}

#[test]
fn partial_block_write_cannot_be_finalized_or_retried() {
    struct FailingWriter {
        wrote_prefix: bool,
    }
    impl Write for FailingWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.wrote_prefix {
                return Err(std::io::Error::other("disk full"));
            }
            self.wrote_prefix = true;
            Ok(bytes.len().min(3))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut encoder = BlockEncoder::new(false).unwrap();
    let mut sink = Vec::new();
    encoder
        .write_sample(&mut sink, sample(0, 1), &[0], 1)
        .unwrap();
    assert!(encoder
        .flush(&mut FailingWriter {
            wrote_prefix: false
        })
        .is_err());
    assert!(encoder.flush(&mut sink).is_err());
    assert!(encoder
        .write_sample(&mut sink, sample(0, 2), &[0], 1)
        .is_err());
    assert!(sink.is_empty());
}

#[test]
fn shared_prefix_handles_changes_and_truncation_at_comparison_boundaries() {
    let base = (0..128).collect::<Vec<_>>();
    for index in 0..base.len() {
        let mut changed = base.clone();
        changed[index] = u32::MAX;
        assert_eq!(shared_prefix(&base, &changed), index);
        assert_eq!(shared_prefix(&base, &base[..index]), index);
    }
    assert_eq!(shared_prefix(&base, &base), base.len());
}

#[test]
fn frame_byte_planes_preserve_all_index_widths() {
    for compressed in [false, true] {
        for highest in [0xff, 0xffff, 0xffffff, u32::MAX - 1] {
            let stack = [0, 1, 127, 128, 255, highest];
            let mut encoder = BlockEncoder::new(compressed).unwrap();
            let mut bytes = Vec::new();
            for timestamp in 0..3 {
                encoder
                    .write_sample(
                        &mut bytes,
                        sample(0, timestamp),
                        &stack[..6 - timestamp as usize],
                        1,
                    )
                    .unwrap();
            }
            encoder.flush(&mut bytes).unwrap();
            let mut reader =
                BlockDecoder::new(Box::new(Cursor::new(bytes)), 3, u32::MAX, compressed).unwrap();
            for timestamp in 0..3 {
                assert_eq!(
                    reader.next_sample().unwrap().unwrap().frames,
                    &stack[..6 - timestamp]
                );
            }
            assert!(reader.next_sample().is_none());
        }
    }
}

#[test]
fn status_bit_planes_cover_every_flag_and_partial_byte() {
    for (status, byte) in [
        (ThreadStatus::HAS_GIL, 0x01),
        (ThreadStatus::ON_CPU, 0x02),
        (ThreadStatus::UNKNOWN, 0x04),
        (ThreadStatus::GIL_REQUESTED, 0x08),
        (ThreadStatus::HAS_EXCEPTION, 0x10),
        (ThreadStatus::IN_GC, 0x20),
    ] {
        assert_eq!(status.bits(), byte);
    }
    assert_eq!(ThreadStatus::all().bits(), 0x3f);
    let mut packed = Vec::new();
    let mut decoded = vec![255; 100];
    for mask in 0..=255u8 {
        for count in 1..=33 {
            let statuses = (0..count)
                .map(|i| ((i as u8).wrapping_mul(101) & mask) | !mask)
                .collect::<Vec<_>>();
            pack_statuses(&statuses, &mut packed);
            unpack_statuses(&packed, count, &mut decoded).unwrap();
            assert_eq!(decoded, statuses);
        }
    }
    for packed in [
        vec![],
        vec![0, 0],
        vec![1, 0],
        vec![1, 1, 1],
        vec![1, 0, 2],
        vec![1, 0, 1, 0],
    ] {
        assert!(
            unpack_statuses(&packed, 1, &mut decoded).is_err(),
            "{packed:?}"
        );
    }
}

#[test]
fn copied_stacks_preserve_colliding_fingerprints_and_later_edits() {
    for compressed in [false, true] {
        let mut encoder = BlockEncoder::new(compressed).unwrap();
        let mut bytes = Vec::new();
        let mut expected = Vec::new();
        for i in 0..16 {
            let mut frames = (0..129).collect::<Vec<_>>();
            // First, middle, and last indices stay equal. Full comparison must
            // distinguish these stacks even though their fingerprints collide.
            frames[127] = ((i % 2 + i / 4) % 2) as u32 + 200;
            let metadata = sample(i % 4, i);
            encoder
                .write_sample(&mut bytes, metadata, &frames, 1)
                .unwrap();
            expected.push((metadata, frames));
        }
        encoder.flush(&mut bytes).unwrap();
        assert_eq!(read_all(bytes, 16, compressed).unwrap(), expected);
    }
}

#[test]
fn stack_copies_reject_forward_empty_and_overflowing_ranges() {
    for (start, len) in [(0, 0), (8, 1), (1, 8), (u32::MAX, 1), (1, u32::MAX)] {
        let mut encoder = BlockEncoder::new(false).unwrap();
        let mut bytes = Vec::new();
        for stream in 0..2 {
            encoder
                .write_sample(&mut bytes, sample(stream, 0), &[0, 1, 2, 3, 4, 5, 6, 7], 1)
                .unwrap();
        }
        let edits = &mut encoder.columns[EDITS];
        edits.truncate(2); // Initial full-stack command and length.
        varint::write_u32(edits, COPY_STACK);
        varint::write_u32(edits, start);
        varint::write_u32(edits, len);
        encoder.flush(&mut bytes).unwrap();
        assert!(
            read_all(bytes, 2, false).is_err(),
            "start={start}, len={len}"
        );
    }
}

#[test]
fn alternating_full_stacks_are_reused_with_bounded_caches() {
    let mut encoder = BlockEncoder::new(true).unwrap();
    let mut bytes = Vec::new();
    for i in 0..8 {
        let frames = (0..256).map(|f| f + (i % 2) * 256).collect::<Vec<_>>();
        encoder
            .write_sample(&mut bytes, sample(0, i as u64), &frames, 1)
            .unwrap();
    }
    assert_eq!(encoder.frames.len(), 512);
    encoder.flush(&mut bytes).unwrap();
    let mut reader = decoder(bytes, 8, true);
    for i in 0..8 {
        let sample = reader.next_sample().unwrap().unwrap();
        let expected = (0..256).map(|frame| frame + (i % 2) * 256);
        assert!(sample.frames.iter().copied().eq(expected), "sample {i}");
    }
    assert!(reader.next_sample().is_none());
    assert_eq!(reader.stack_cache.len(), 2);
    assert_eq!(reader.cached_frames, 512);
}

#[test]
fn high_churn_blocks_stop_caching_and_roundtrip_with_adaptive_compression() {
    let mut encoder = BlockEncoder::new(true).unwrap();
    let mut bytes = Vec::new();
    let mut expected = Vec::new();
    let mut random = 42u64;
    for block in 0..2 {
        for i in 0..5000 {
            let frames = (0..8)
                .map(|_| {
                    random ^= random << 13;
                    random ^= random >> 7;
                    random ^= random << 17;
                    (random % 4096) as u32
                })
                .collect::<Vec<_>>();
            let metadata = sample(0, (block * 5000 + i) as u64);
            encoder
                .write_sample(&mut bytes, metadata, &frames, 1)
                .unwrap();
            expected.push((metadata, frames));
        }
        assert_eq!(encoder.full_stacks.len(), MAX_STACK_CACHE_ENTRIES);
        encoder.flush(&mut bytes).unwrap();
    }
    assert_eq!(read_all(bytes, 10_000, true).unwrap(), expected);
}

#[test]
fn decoder_stack_cache_limits_entries_and_total_frames() {
    for (depth, copies, copy_len) in [
        (1024, 300, 512),
        (MAX_CACHED_FRAMES / 2 + 1, 3, MAX_CACHED_FRAMES / 2),
    ] {
        let mut encoder = BlockEncoder::new(true).unwrap();
        let mut bytes = Vec::new();
        let frames = (0..depth).map(|i| (i % 4096) as u32).collect::<Vec<_>>();
        for i in 0..=copies {
            encoder
                .write_sample(&mut bytes, sample(0, i as u64), &frames, 1)
                .unwrap();
        }
        let edits = &mut encoder.columns[EDITS];
        edits.clear();
        varint::write_u32(edits, 1);
        varint::write_u32(edits, depth as u32);
        for i in 0..copies {
            varint::write_u32(edits, COPY_STACK);
            varint::write_u32(edits, i as u32);
            varint::write_u32(edits, (copy_len - i) as u32);
        }
        encoder.flush(&mut bytes).unwrap();
        let mut reader = decoder(bytes, copies as u32 + 1, true);
        assert_eq!(reader.next_sample().unwrap().unwrap().frames, frames);
        for i in 0..copies {
            assert_eq!(
                reader.next_sample().unwrap().unwrap().frames,
                &frames[i..copy_len]
            );
        }
        assert!(reader.next_sample().is_none());
        assert!(reader.stack_cache.len() <= MAX_STACK_CACHE_ENTRIES);
        assert!(reader.cached_frames <= MAX_CACHED_FRAMES);
        assert!(reader.stack_cache.len() < copies);
    }
}

#[test]
fn writer_flushes_before_stack_copies_exceed_the_decoded_budget() {
    let frames = vec![0; 100_000];
    let mut encoder = BlockEncoder::new(true).unwrap();
    let mut bytes = Vec::new();
    for stream in 0..25 {
        encoder
            .write_sample(&mut bytes, sample(stream, stream), &frames, 1)
            .unwrap();
        // Empty stacks retain capacity, which must still count toward the budget.
        encoder
            .write_sample(&mut bytes, sample(stream, stream), &[], 1)
            .unwrap();
        assert!(encoder.stack_frames <= MAX_STACK_FRAMES);
    }
    encoder.flush(&mut bytes).unwrap();
    assert_eq!(blocks(&bytes).len(), 2);
    let mut reader = decoder(bytes, 50, true);
    for _ in 0..25 {
        assert_eq!(reader.next_sample().unwrap().unwrap().frames, frames);
        assert!(reader.next_sample().unwrap().unwrap().frames.is_empty());
        assert!(reader.stack_frames <= MAX_STACK_FRAMES);
    }
    assert!(reader.next_sample().is_none());
}

#[test]
fn reader_rejects_stack_copy_memory_amplification() {
    let frames = vec![0; MAX_STACK_FRAMES / 3 + 1];
    let mut encoder = BlockEncoder::new(true).unwrap();
    let mut bytes = Vec::new();
    for stream in 0..3 {
        // Bypass only the writer's aggregate limit to produce a hostile block.
        encoder.stack_frames = 0;
        encoder
            .write_sample(&mut bytes, sample(stream, 0), &frames, 0)
            .unwrap();
    }
    encoder.flush(&mut bytes).unwrap();
    let mut reader = decoder(bytes, 3, true);
    assert_eq!(reader.next_sample().unwrap().unwrap().frames, frames);
    assert_eq!(reader.next_sample().unwrap().unwrap().frames, frames);
    assert!(matches!(
        reader.next_sample(),
        Some(Err(Error::ResourceLimit("decoded stack frames")))
    ));
}

#[test]
fn oversized_sample_is_rejected_before_mutating_a_block() {
    let mut encoder = BlockEncoder::new(false).unwrap();
    let mut bytes = Vec::new();
    let frames = vec![0; MAX_BLOCK_BYTES / 4];
    assert!(matches!(
        encoder.write_sample(&mut bytes, sample(0, 0), &frames, 1),
        Err(Error::ResourceLimit("sample byte length"))
    ));
    assert_eq!(encoder.count, 0);
    assert_eq!(encoder.stack_frames, 0);
    assert!(encoder.states.is_empty());
    assert!(bytes.is_empty());
}

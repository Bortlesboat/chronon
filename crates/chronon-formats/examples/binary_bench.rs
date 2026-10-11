//! Reproducible binary-format size and throughput workloads.
//! cargo run --release -p chronon-formats --example binary_bench -- /tmp/binary-bench
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::time::Instant;

use chronon_formats::collectors::binary_format::{
    ProfileFramePosition, ProfileProcessId, ProfileReader, ProfileWriter, WriteOptions,
};
use chronon_model::{NativeThreadId, ThreadStatus};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let output = PathBuf::from(std::env::args_os().nth(1).expect("output directory"));
    std::fs::create_dir_all(&output)?;
    println!("workload,compression,samples,bytes,write_ms,finish_ms,read_ms,checksum");
    for (name, streams, depth, churn) in [
        ("single-stable", 1, 32, 0),
        ("five-cpu", 5, 32, 16),
        ("merge-160", 160, 32, 16),
        ("deep-tail", 8, 256, 1),
        ("random-stacks", 8, 32, 2),
        ("independent-random", 8, 32, 2),
        ("alternating-stacks", 8, 256, 1),
        ("shared-stacks", 160, 32, 1),
    ] {
        for compressed in [false, true] {
            let path = output.join(format!("{name}-{compressed}.bin"));
            let options = if compressed {
                WriteOptions::default()
            } else {
                WriteOptions::no_compression()
            };
            let mut writer = ProfileWriter::create(&path, options)?;
            writer.set_start_timestamp(1_000_000);
            writer.set_sample_interval(NonZeroU64::new(1000));
            for n in 0..4096 {
                writer.intern_frame_with_position(
                    "workload.py",
                    &format!("function_{n}"),
                    ProfileFramePosition::line_only(n),
                )?;
            }
            let samples = 262_144u64;
            let mut frames = vec![0; depth];
            let mut rng = 42u64;
            let start = Instant::now();
            for sample in 0..samples {
                let stream = sample % streams;
                let tick = sample / streams;
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                for (i, frame) in frames.iter_mut().enumerate() {
                    *frame = if name == "random-stacks" {
                        ((rng.rotate_left(i as u32) + i as u64) % 4096) as u32
                    } else if name == "independent-random" {
                        rng ^= rng << 13;
                        rng ^= rng >> 7;
                        rng ^= rng << 17;
                        (rng % 4096) as u32
                    } else if name == "alternating-stacks" {
                        (tick % 2 * 256 + i as u64) as u32
                    } else if i + 1 == depth && name == "shared-stacks" {
                        (tick % 4096) as u32
                    } else if i + 1 == depth && churn != 0 {
                        ((tick / churn + stream) % 4096) as u32
                    } else {
                        i as u32
                    };
                }
                let jitter = if churn == 0 { 0 } else { rng % 41 };
                writer.write_sample_raw(
                    NativeThreadId::try_from(stream % 5 + 1)?,
                    ProfileProcessId::try_from((stream / 5 + 1) as i32)?,
                    1_000_000 + tick * 1000 + jitter,
                    if rng % 100 < 95 {
                        ThreadStatus::HAS_GIL
                    } else {
                        ThreadStatus::empty()
                    },
                    &frames,
                )?;
            }
            let write = start.elapsed();
            let finish = Instant::now();
            writer.finish()?;
            let finish = finish.elapsed();
            let start = Instant::now();
            let reader = ProfileReader::open(&path)?;
            let mut cursor = reader.samples()?;
            let mut checksum = 0u64;
            let mut count = 0;
            while let Some(sample) = cursor.next_sample() {
                let sample = sample?;
                checksum = checksum
                    .wrapping_add(sample.timestamp_us)
                    .wrapping_add(sample.thread_id.as_u64())
                    .wrapping_add(sample.process_id.as_u32() as u64)
                    .wrapping_add(sample.status.bits() as u64);
                for &frame in sample.frames {
                    checksum = checksum.wrapping_add(frame as u64);
                }
                count += 1;
            }
            assert_eq!(count, samples);
            println!(
                "{name},{compressed},{samples},{},{:.3},{:.3},{:.3},{checksum}",
                std::fs::metadata(&path)?.len(),
                write.as_secs_f64() * 1000.0,
                finish.as_secs_f64() * 1000.0,
                start.elapsed().as_secs_f64() * 1000.0
            );
        }
    }
    Ok(())
}

//! Re-encode v5 captures with and without compression, preserving their samples.
//! cargo run --release -p chronon-formats --example binary_repack -- OUTPUT INPUT...
use std::path::{Path, PathBuf};
use std::time::Instant;

use chronon_formats::collectors::binary_format::{
    FrameKind, ProfileReader, ProfileWriter, WriteOptions,
};

fn repack(input: &Path, output: &Path, compressed: bool) -> Result<(), Box<dyn std::error::Error>> {
    let reader = ProfileReader::open(input)?;
    let mut writer = ProfileWriter::create(
        output,
        if compressed {
            WriteOptions::default()
        } else {
            WriteOptions::no_compression()
        },
    )?;
    let (major, minor, micro) = reader.python_version();
    writer.set_python_version(major, minor, micro);
    writer.set_start_timestamp(reader.start_timestamp());
    writer.set_sample_interval(reader.sample_interval());
    if let Some(metadata) = reader.capture_metadata() {
        writer.set_capture_metadata(metadata.clone());
    }
    let mut indices = Vec::with_capacity(reader.frames().len());
    for frame in reader.frames() {
        let file = &reader.strings()[frame.file_name_idx as usize];
        let function = &reader.strings()[frame.func_name_idx as usize];
        indices.push(match frame.kind {
            FrameKind::Python => {
                writer.intern_frame_with_position(file, function, frame.position)?
            }
            FrameKind::Native => {
                writer.intern_native_frame_with_position(file, function, frame.position)?
            }
            FrameKind::Kernel => {
                return Err("this benchmark does not remap kernel frame identities".into())
            }
        });
    }
    let start = Instant::now();
    let mut cursor = reader.samples()?;
    let mut frames = Vec::new();
    while let Some(sample) = cursor.next_sample() {
        let sample = sample?;
        frames.clear();
        frames.extend(sample.frames.iter().map(|&index| indices[index as usize]));
        writer.write_sample_raw(
            sample.thread_id,
            sample.process_id,
            sample.timestamp_us,
            sample.status,
            &frames,
        )?;
    }
    writer.finish()?;
    let write = start.elapsed();
    let result = ProfileReader::open(output)?;
    assert_eq!(result.capture_metadata(), reader.capture_metadata());
    assert_eq!(result.sample_count(), reader.sample_count());
    let mut original = reader.samples()?;
    let mut encoded = result.samples()?;
    while let Some(sample) = original.next_sample() {
        let a = sample?;
        let b = encoded.next_sample().expect("missing sample")?;
        assert_eq!(
            (a.thread_id, a.process_id, a.timestamp_us, a.status),
            (b.thread_id, b.process_id, b.timestamp_us, b.status)
        );
        assert!(a
            .frames
            .iter()
            .map(|&index| indices[index as usize])
            .eq(b.frames.iter().copied()));
    }
    assert!(encoded.next_sample().is_none());
    println!(
        "{},{compressed},{},{},{},{:.3}",
        input.display(),
        reader.sample_count(),
        reader.stats().file_size,
        result.stats().file_size,
        write.as_secs_f64() * 1000.0
    );
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let output = PathBuf::from(args.next().expect("output directory"));
    std::fs::create_dir_all(&output)?;
    println!("input,compression,samples,input_bytes,output_bytes,repack_ms");
    for (index, input) in args.enumerate() {
        for compressed in [false, true] {
            repack(
                Path::new(&input),
                &output.join(format!("{index}-{compressed}.bin")),
                compressed,
            )?;
        }
    }
    Ok(())
}

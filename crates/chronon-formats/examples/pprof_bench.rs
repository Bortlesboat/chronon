//! Reproducible pprof collection, prepared replay, and snapshot workloads.
//! cargo run --release -p chronon-formats --example pprof_bench -- direct16 /tmp/pprof-bench
//! Run the built executable under perf, Samply, or Bytehound to exclude compilation.
use std::{hint::black_box, num::NonZeroU64, path::PathBuf, rc::Rc, time::Instant};

use chronon_formats::collectors::{Collector, PprofCollector, PprofProfileKind, PreparedReplay};
use chronon_model::{FrameInfo, FrameList, LocationInfo, ThreadStatus};
use serde_json::{json, Value};

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn thread_cpu_seconds() -> Option<f64> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes to a valid, initialized timespec.
    (unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) } == 0)
        .then_some(time.tv_sec as f64 + time.tv_nsec as f64 / 1e9)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn thread_cpu_seconds() -> Option<f64> {
    None
}

struct Timer {
    start: Instant,
    cpu_start: Option<f64>,
}

impl Timer {
    fn start() -> Self {
        Self {
            start: Instant::now(),
            cpu_start: thread_cpu_seconds(),
        }
    }

    fn finish(self, origin: Instant) -> Value {
        let wall_seconds = self.start.elapsed().as_secs_f64();
        let cpu_seconds = thread_cpu_seconds()
            .zip(self.cpu_start)
            .map(|(end, start)| end - start);
        json!({
            "start_seconds": self.start.duration_since(origin).as_secs_f64(),
            "wall_seconds": wall_seconds,
            "thread_cpu_seconds": cpu_seconds,
        })
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let origin = Instant::now();
    let mut args = std::env::args_os().skip(1);
    let name = args
        .next()
        .ok_or("expected workload and output directory")?;
    let name = name.to_str().ok_or("workload name must be UTF-8")?;
    let (mode, iterations, unique, depth, batch) = match name {
        "direct16" => ("direct", 5_000_000, 64, 16, 1),
        "direct256" => ("direct", 500_000, 64, 256, 1),
        "direct8192" => ("direct", 1_000_000, 8_192, 16, 1),
        "cold65536" => ("direct", 65_536, 65_536, 16, 1),
        "prepared1" => ("prepared", 100_000_000, 64, 16, 1),
        "prepared4096" => ("prepared", 100_000_000, 64, 16, 4_096),
        "prepared65536" => ("prepared", 100_000_000, 65_536, 16, 1),
        "encode65536" => ("encode", 10, 65_536, 16, 1),
        _ => return Err("workload: direct16, direct256, direct8192, cold65536, prepared1, prepared4096, prepared65536, encode65536".into()),
    };
    let directory = PathBuf::from(args.next().ok_or("expected output directory")?);
    if args.next().is_some() {
        return Err("expected only workload and output directory".into());
    }
    std::fs::create_dir_all(&directory)?;
    let output = directory.join(format!("{name}.pb.gz"));
    let output_str = output.to_str().ok_or("output path must be UTF-8")?;

    // Build the input before measuring any collector work.
    let names: Vec<Rc<str>> = (0..unique + depth)
        .map(|i| format!("function_{i}").into())
        .collect();
    let file: Rc<str> = "/srv/benchmark/work.py".into();
    let stacks: Vec<FrameList> = (0..unique)
        .map(|stack| {
            FrameList::owned(
                (0..depth)
                    .map(|frame| FrameInfo {
                        file_name: file.clone(),
                        func_name: names[stack + frame].clone(),
                        location: LocationInfo {
                            lineno: (stack + frame + 1) as i32,
                            end_lineno: (stack + frame + 1) as i32,
                            column: 0,
                            end_column: 0,
                        },
                        opcode: None,
                        entry_frame: Default::default(),
                        basename_start: 15,
                    })
                    .collect(),
            )
        })
        .collect();
    let mut collector = PprofCollector::new(
        output_str,
        1_000_000,
        NonZeroU64::new(1000),
        PprofProfileKind::Cpu,
    );
    let warm_samples = if name == "cold65536" {
        0
    } else {
        unique.max(4096)
    };
    let warmup_timer = Timer::start();
    for i in 0..warm_samples {
        collector.collect(
            1,
            1,
            1_000_000 + i as u64,
            black_box(&stacks[i % unique]),
            ThreadStatus::ON_CPU,
        )?;
    }
    let warmup = warmup_timer.finish(origin);
    let mut preparation = Value::Null;
    let mut prepared_warmup = Value::Null;
    let mut collection = Value::Null;
    let mut encoding = Value::Null;
    let accepted_samples;
    let finish = if mode == "prepared" {
        let timer = Timer::start();
        let mut replay = PreparedReplay::from(collector);
        let ids = stacks
            .iter()
            .map(|frames| {
                replay
                    .prepare_stack(black_box(frames))
                    .map(|id| id.unwrap())
            })
            .collect::<Result<Vec<_>, _>>()?;
        preparation = timer.finish(origin);
        let timer = Timer::start();
        for i in 0..4096 {
            let sample = replay
                .prepare_sample(1, 1, 2_000_000 + i, ThreadStatus::ON_CPU)?
                .unwrap();
            replay.collect_sample(black_box(ids[0]), sample)?;
        }
        replay.flush()?;
        prepared_warmup = timer.finish(origin);
        let timer = Timer::start();
        for i in 0..iterations {
            let sample = replay
                .prepare_sample(1, 1, 3_000_000 + i as u64, ThreadStatus::ON_CPU)?
                .unwrap();
            replay.collect_sample(black_box(ids[(i / batch) % unique]), sample)?;
        }
        replay.flush()?;
        collection = timer.finish(origin);
        accepted_samples = replay.sample_count();
        assert_eq!(accepted_samples, (warm_samples + 4096 + iterations) as u64);
        let timer = Timer::start();
        replay.finish()?;
        timer.finish(origin)
    } else {
        let timer = Timer::start();
        if mode == "encode" {
            for _ in 0..iterations {
                collector.snapshot(black_box(output_str))?;
            }
            encoding = timer.finish(origin);
        } else {
            for i in 0..iterations {
                collector.collect(
                    1,
                    1,
                    3_000_000 + i as u64,
                    black_box(&stacks[(i / batch) % unique]),
                    ThreadStatus::ON_CPU,
                )?;
            }
            collection = timer.finish(origin);
        }
        accepted_samples = collector.sample_count();
        assert_eq!(
            accepted_samples,
            (warm_samples + if mode == "encode" { 0 } else { iterations }) as u64
        );
        let timer = Timer::start();
        Box::new(collector).finish()?;
        timer.finish(origin)
    };
    println!(
        "{}",
        json!({
            "workload": name, "mode": mode, "iterations": iterations,
            "unique_stacks": unique, "stack_depth": depth, "batch_samples": batch,
            "warmup_samples": warm_samples, "accepted_samples": accepted_samples,
            "warmup": warmup, "preparation": preparation, "prepared_warmup": prepared_warmup,
            "collection": collection, "encoding": encoding, "finish": finish,
            "output": output, "output_bytes": std::fs::metadata(&output)?.len(),
        })
    );
    Ok(())
}

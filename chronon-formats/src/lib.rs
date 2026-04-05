//! Profile output formats and sample collectors.
//!
//! After `chronon-unwind` captures stack traces, this crate transforms them
//! into output files suitable for visualization and analysis. The CLI
//! (`chronon run`) does this automatically; use this crate directly when
//! building a custom profiler or when you need programmatic access to
//! collected profiles.
//!
//! # How do I turn stack traces into an output file?
//!
//! Pick a collector for your desired output format, feed it samples from
//! `chronon-unwind`, and call `finish()` to write the file. All collectors
//! implement the [`Collector`](collectors::Collector) trait with four key
//! methods: `collect()` to record a sample, `snapshot()` to emit an
//! incremental profile, `sample_count()` to query progress, and `finish()`
//! to write the final output.
//!
//! Here is the typical pipeline -- create an unwinder, create a collector,
//! and wire them together in a sampling loop:
//!
//! ```rust,no_run
//! use chronon_formats::collectors::{Collector, FlamegraphCollector};
//! use chronon_unwind::{Error, PythonUnwinder, ThreadSelection};
//!
//! // Set up the unwinder (see chronon-unwind docs for variants).
//! let mut unwinder = PythonUnwinder::new(12345)?
//!     .init(ThreadSelection::AllThreads)?;
//!
//! // Pick your output format.
//! let mut collector = FlamegraphCollector::new(12345);
//!
//! // Sample loop: iterate each thread stack → collect it → repeat.
//! for _ in 0..100 {
//!     let timestamp_us = std::time::SystemTime::now()
//!         .duration_since(std::time::UNIX_EPOCH).unwrap().as_micros() as u64;
//!
//!     unwinder.for_each_thread_stack(|thread_id, frame_list, status| {
//!         if !frame_list.is_empty() {
//!             collector
//!                 .collect(thread_id, timestamp_us, frame_list, status)
//!                 .map_err(|e| Error::RuntimeError(format!("collector write failed: {e}")))?;
//!         }
//!         Ok(())
//!     })?;
//!     std::thread::sleep(std::time::Duration::from_millis(10));
//! }
//!
//! println!("{} samples collected", collector.sample_count());
//! Box::new(collector).finish("flamegraph.svg")?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Which output format should I use?
//!
//! [`FlamegraphCollector`](collectors::FlamegraphCollector) writes
//! self-contained SVG flamegraphs viewable in any browser.
//! [`SpeedscopeCollector`](collectors::SpeedscopeCollector) writes JSON
//! for [speedscope.app](https://www.speedscope.app) -- good for
//! interactive timeline exploration.
//! [`GeckoCollector`](collectors::GeckoCollector) writes JSON for Firefox
//! Profiler -- good if you already use Firefox dev tools.
//! [`BinaryCollector`](collectors::BinaryCollector) writes Chronon's binary
//! profile format (`.chronon` by convention; `.bin` remains supported),
//! which you can read back programmatically with
//! `chronon_formats::binary_format`. Use this for archiving or building
//! custom analysis tools.
//!
//! Each collector's constructor takes different arguments (PID,
//! timestamps, sample interval) depending on the format's needs:
//!
//! ```rust,no_run
//! use chronon_formats::collectors::*;
//!
//! // Flamegraph: just needs the PID for the title.
//! let fg = FlamegraphCollector::new(12345);
//!
//! // Speedscope: needs output path, start timestamp and sample interval (microseconds).
//! let ss = SpeedscopeCollector::new(
//!     "profile.speedscope.json",
//!     1_700_000_000_000_000,
//!     1_000,
//! )?;
//!
//! // Gecko: needs output path, PID, start timestamp, and sample interval.
//! let gecko = GeckoCollector::new(
//!     "profile.gecko.json",
//!     12345,
//!     1_700_000_000_000_000,
//!     1_000,
//! )?;
//!
//! # let _ = (fg, ss, gecko);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Chronon binary format
//!
//! Write a profile and read it back:
//!
//! ```rust,no_run
//! use chronon_formats::binary_format::{
//!     LendingIterator, ProfileReader, ProfileWriter, StatusFlags, WriteOptions,
//! };
//!
//! let mut writer = ProfileWriter::create("run.chronon", WriteOptions::no_compression())?;
//! writer.set_python_version(3, 13, 0);
//! writer.set_start_timestamp(1_700_000_000_000_000);
//! writer.set_sample_interval(1_000);
//!
//! writer.write_sample(
//!     9001,
//!     0,
//!     1_700_000_000_000_000,
//!     StatusFlags::HAS_GIL | StatusFlags::ON_CPU,
//!     &[
//!         ("/app/worker.py", "run_job", 42),
//!         ("/app/main.py", "main", 10),
//!     ],
//! );
//! writer.finish()?;
//!
//! let reader = ProfileReader::open("run.chronon")?;
//!
//! println!("python {}.{}.{}",
//!     reader.python_version().0,
//!     reader.python_version().1,
//!     reader.python_version().2);
//! println!("{} samples", reader.sample_count());
//!
//! let mut cursor = reader.samples();
//! while let Some(Ok(sample)) = cursor.next() {
//!     let status = sample.status;
//!     println!("  tid={} ts={} gil={} cpu={}",
//!         sample.thread_id,
//!         sample.timestamp_us,
//!         status.contains(StatusFlags::HAS_GIL),
//!         status.contains(StatusFlags::ON_CPU),
//!     );
//!     for &frame_idx in sample.frames {
//!         if let Some(frame) = reader.get_frame(frame_idx) {
//!             let file_name = reader.get_string(frame.file_name_idx).unwrap_or("<?>");
//!             let func_name = reader.get_string(frame.func_name_idx).unwrap_or("<?>");
//!             println!("    {}:{} {}", file_name, frame.lineno, func_name);
//!         }
//!     }
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # In-memory collection
//!
//! [`ProfileCollector`](profiling::ProfileCollector) accumulates samples with
//! string interning and stack deduplication:
//!
//! ```rust,no_run
//! use chronon_formats::profiling::{self, StoredFrame};
//! use chronon_unwind::FrameInfo;
//!
//! let mut collector = profiling::ProfileCollector::new();
//! collector.record_sample_raw(9001, &[FrameInfo::synthetic("<idle>")], &[], 0);
//!
//! let profile = profiling::FinalizedProfile::from_collector(collector);
//!
//! for sample in &profile.samples {
//!     let frame_ids = profile
//!         .python_stacks
//!         .reconstruct_stack_flamegraph_order(sample.python_stack_id);
//!     for frame_id in frame_ids {
//!         if let Some(StoredFrame::Python {
//!             file_name_id,
//!             func_name_id,
//!             lineno,
//!             ..
//!         }) = profile.frames.get(frame_id)
//!         {
//!             let file = profile.strings.get(*file_name_id).unwrap_or("<unknown>");
//!             let func = profile.strings.get(*func_name_id).unwrap_or("<unknown>");
//!             println!("{file}:{lineno} {func}");
//!         }
//!     }
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
pub mod collectors;
pub mod output;
pub mod profiling;

pub use collectors::binary_format;
pub use output::formatting;

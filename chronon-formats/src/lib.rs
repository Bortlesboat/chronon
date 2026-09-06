#![cfg(any(target_os = "linux", target_os = "macos"))]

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
//! # #[cfg(feature = "flamegraph")]
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use chronon_formats::collectors::{Collector, StackCountCollector};
//! use chronon_unwind::{Error, PythonUnwinder, ThreadSelection, UnwinderConfig};
//!
//! // Set up the unwinder (see chronon-unwind docs for variants).
//! let mut unwinder = PythonUnwinder::with_config(12345, UnwinderConfig::default())?
//!     .init(ThreadSelection::AllThreads)?;
//!
//! // Pick your output format.
//! let mut collector = StackCountCollector::flamegraph("flamegraph.svg", 12345);
//!
//! // Sample loop: iterate each thread stack → collect it → repeat.
//! for _ in 0..100 {
//!     let timestamp_us = std::time::SystemTime::now()
//!         .duration_since(std::time::UNIX_EPOCH)?.as_micros().try_into()?;
//!
//!     unwinder.for_each_thread_sample(|sample| {
//!         collector
//!             .collect(
//!                 12345,
//!                 sample.thread_id.as_u64(),
//!                 timestamp_us,
//!                 sample.frames,
//!                 sample.status,
//!             )
//!             .map_err(Error::from)?;
//!         Ok(())
//!     })?;
//!     std::thread::sleep(std::time::Duration::from_millis(10));
//! }
//!
//! println!("{} samples collected", collector.sample_count());
//! Box::new(collector).finish()?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! # }
//! # #[cfg(not(feature = "flamegraph"))]
//! # fn main() {}
//! ```
//!
//! # Which output format should I use?
//!
//! [`StackCountCollector`](collectors::StackCountCollector) writes collapsed
//! stacks or self-contained SVG flamegraphs viewable in any browser.
//! [`SpeedscopeCollector`](collectors::SpeedscopeCollector) writes JSON
//! for [speedscope](https://www.speedscope.app/) -- good for
//! interactive timeline exploration.
//! [`GeckoCollector`](collectors::GeckoCollector) writes JSON for Firefox
//! Profiler -- good if you already use Firefox dev tools.
//! [`BinaryCollector`](collectors::BinaryCollector) writes Chronon's binary
//! profile format (`.chronon` by convention; `.bin` remains supported),
//! which you can read back programmatically with
//! `chronon_formats::collectors::binary_format`. Use this for archiving or building
//! custom analysis tools.
//!
//! Each collector's constructor takes different arguments (PID,
//! timestamps, sample interval) depending on the format's needs:
//!
//! ```rust,no_run
//! use chronon_formats::collectors::*;
//!
//! // Flamegraph: needs the PID for the title.
//! # #[cfg(feature = "flamegraph")]
//! let fg = StackCountCollector::flamegraph("flamegraph.svg", 12345);
//!
//! // Speedscope: needs output path and sample interval (microseconds).
//! let ss = SpeedscopeCollector::new(
//!     "profile.speedscope.json",
//!     std::num::NonZeroU64::new(1_000),
//! )?;
//!
//! // Gecko: needs output path, start timestamp, and sample interval.
//! let gecko = GeckoCollector::with_options(
//!     "profile.gecko.json",
//!     1_700_000_000_000_000,
//!     std::num::NonZeroU64::new(1_000),
//!     GeckoOptions::default(),
//! )?;
//!
//! # #[cfg(feature = "flamegraph")]
//! # let _ = fg;
//! # let _ = (ss, gecko);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Chronon binary format
//!
//! Write a profile and read it back:
//!
//! ```rust,no_run
//! use chronon_formats::collectors::binary_format::{
//!     ProfileFramePosition, ProfileProcessId, ProfileReader,
//!     ProfileWriter, WriteOptions,
//! };
//! use chronon_unwind::{NativeThreadId, ThreadStatus};
//!
//! let mut writer = ProfileWriter::create("run.chronon", WriteOptions::default())?;
//! writer.set_python_version(3, 13, 0);
//! writer.set_start_timestamp(1_700_000_000_000_000);
//! writer.set_sample_interval(std::num::NonZeroU64::new(1_000));
//!
//! let frames = [
//!     writer.intern_frame_with_position(
//!         "/app/worker.py",
//!         "run_job",
//!         ProfileFramePosition::line_only(42),
//!     )?,
//!     writer.intern_frame_with_position(
//!         "/app/main.py",
//!         "main",
//!         ProfileFramePosition::line_only(10),
//!     )?,
//! ];
//! writer.write_sample_raw(
//!     NativeThreadId::try_from(9001)?,
//!     ProfileProcessId::try_from(42)?,
//!     1_700_000_000_000_000,
//!     ThreadStatus::HAS_GIL | ThreadStatus::ON_CPU,
//!     &frames,
//! )?;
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
//! let mut cursor = reader.samples()?;
//! while let Some(Ok(sample)) = cursor.next_sample() {
//!     let status = sample.status;
//!     println!("  tid={} ts={} gil={} cpu={}",
//!         sample.thread_id,
//!         sample.timestamp_us,
//!         status.contains(ThreadStatus::HAS_GIL),
//!         status.contains(ThreadStatus::ON_CPU),
//!     );
//!     for &frame_idx in sample.frames {
//!         if let Ok(frame) = reader.resolve(frame_idx) {
//!             println!("    {}:{} {}", frame.file_name, frame.line, frame.func_name);
//!         }
//!     }
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
pub mod collectors;
pub mod opcodes;
pub mod output;

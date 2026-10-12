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
//! A collector accepts frame data directly. Sampling and process attachment
//! are handled by the caller:
//!
//! ```rust,no_run
//! use chronon_formats::collectors::{Collector, StackCountCollector};
//! use chronon_model::{FrameInfo, FrameList, ThreadStatus};
//!
//! let frames = FrameList::owned(vec![FrameInfo::synthetic("run_job")]);
//! let mut collector = StackCountCollector::collapsed("profile.txt");
//! collector.collect(12345, 9001, 1_700_000_000_000_000, &frames, ThreadStatus::ON_CPU)?;
//! Box::new(collector).finish()?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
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
//! [`PprofCollector`](collectors::PprofCollector) writes a gzip-compressed
//! pprof protobuf for `go tool pprof` and compatible analysis systems.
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
//! # #[cfg(feature = "pprof")]
//! let pprof = PprofCollector::new(
//!     "profile.pb.gz",
//!     1_700_000_000_000_000,
//!     std::num::NonZeroU64::new(1_000),
//!     PprofProfileKind::Wall,
//! );
//!
//! # #[cfg(feature = "flamegraph")]
//! # let _ = fg;
//! # let _ = (ss, gecko);
//! # #[cfg(feature = "pprof")]
//! # let _ = pprof;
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
//! use chronon_model::{NativeThreadId, ThreadStatus};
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

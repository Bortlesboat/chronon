use chronon_formats::collectors::{
    BinaryCollector, ChrometraceCollector, Collector, FlamegraphCollector, GeckoCollector,
    GeckoOptions, SpeedscopeCollector, StackCollapseCollector,
};

use crate::cli::commands::run::RunOptions;
use crate::cli::{OutputFormat, PythonVersion};

pub fn build_run_collector(
    format: OutputFormat,
    pid: i32,
    output: &str,
    python_version: PythonVersion,
    start_timestamp_us: u64,
    sample_interval_us: u64,
    opts: &RunOptions,
) -> Result<Box<dyn Collector>, String> {
    let filter_runtime = !opts.profiling.show_python_runtime
        && (opts.profiling.native || opts.profiling.native_only);

    match format {
        OutputFormat::Flamegraph => Ok(Box::new(
            FlamegraphCollector::new(pid).with_filter_python_runtime(filter_runtime),
        )),
        OutputFormat::Binary => Ok(Box::new(
            BinaryCollector::new(
                output,
                python_version.as_tuple(),
                start_timestamp_us,
                sample_interval_us,
                opts.binary_compression,
            )
            .map_err(|e| format!("Failed to create binary collector: {e}"))?
            .with_filter_python_runtime(filter_runtime),
        )),
        OutputFormat::Gecko => Ok(Box::new(
            GeckoCollector::with_options(
                output,
                pid,
                start_timestamp_us,
                sample_interval_us,
                GeckoOptions {
                    skip_idle: opts.gecko_skip_idle,
                },
            )
            .map_err(|e| format!("Failed to create gecko collector: {e}"))?
            .with_filter_python_runtime(filter_runtime),
        )),
        OutputFormat::Speedscope => Ok(Box::new(
            SpeedscopeCollector::new(output, start_timestamp_us, sample_interval_us)
                .map_err(|e| format!("Failed to create speedscope collector: {e}"))?
                .with_filter_python_runtime(filter_runtime),
        )),
        OutputFormat::Chrometrace => Ok(Box::new(
            ChrometraceCollector::new(output, pid, start_timestamp_us, sample_interval_us)
                .map_err(|e| format!("Failed to create chrometrace collector: {e}"))?
                .with_filter_python_runtime(filter_runtime),
        )),
        OutputFormat::Stackcollapse => Ok(Box::new(
            StackCollapseCollector::new().with_filter_python_runtime(filter_runtime),
        )),
    }
}

pub fn build_replay_collector(
    format: OutputFormat,
    output: &str,
    start_timestamp_us: u64,
    sample_interval_us: u64,
) -> Result<Box<dyn Collector>, String> {
    const REPLAY_PID: i32 = 0;

    match format {
        OutputFormat::Flamegraph => Ok(Box::new(FlamegraphCollector::new(REPLAY_PID))),
        OutputFormat::Gecko => Ok(Box::new(
            GeckoCollector::new(output, REPLAY_PID, start_timestamp_us, sample_interval_us)
                .map_err(|e| format!("Failed to create gecko collector: {e}"))?,
        )),
        OutputFormat::Speedscope => Ok(Box::new(
            SpeedscopeCollector::new(output, start_timestamp_us, sample_interval_us)
                .map_err(|e| format!("Failed to create speedscope collector: {e}"))?,
        )),
        OutputFormat::Chrometrace => Ok(Box::new(
            ChrometraceCollector::new(output, REPLAY_PID, start_timestamp_us, sample_interval_us)
                .map_err(|e| format!("Failed to create chrometrace collector: {e}"))?,
        )),
        OutputFormat::Stackcollapse => Ok(Box::new(StackCollapseCollector::new())),
        OutputFormat::Binary => Err("replay does not support --format binary".to_string()),
    }
}

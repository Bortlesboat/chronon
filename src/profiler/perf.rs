use std::num::NonZeroU64;

use chronon_formats::collectors::{
    BinaryCollector, CaptureMetadata, ChrometraceCollector, FlamegraphCollector, GeckoCollector,
    GeckoOptions, PreparedReplay, SpeedscopeCollector, StackCollapseCollector,
};
use chronon_perf::{PerfCollectorContext, PerfOutputError};

#[derive(Clone, Copy)]
pub(crate) enum PerfOutput {
    Flamegraph,
    Binary,
    Gecko,
    Speedscope,
    Chrometrace,
    Stackcollapse,
}

pub(crate) struct PerfCollectorRequest<'a> {
    pub(crate) output: &'a str,
    pub(crate) format: PerfOutput,
    pub(crate) binary_compression: bool,
    pub(crate) gecko_skip_idle: bool,
    pub(crate) full_filenames: bool,
    pub(crate) show_python_runtime: bool,
    pub(crate) hide_importlib: bool,
    pub(crate) python_version: (u8, u8, u8),
    pub(crate) capture_metadata: CaptureMetadata,
}

pub(crate) fn collector_factory(
    request: PerfCollectorRequest<'_>,
) -> impl Fn(PerfCollectorContext) -> chronon_perf::Result<PreparedReplay> + '_ {
    move |context| build_collector(&request, context)
}

fn build_collector(
    request: &PerfCollectorRequest<'_>,
    context: PerfCollectorContext,
) -> chronon_perf::Result<PreparedReplay> {
    let filter_runtime = !request.show_python_runtime;
    let sample_interval = NonZeroU64::new(context.sample_interval_us);
    let output_error = |error| -> Box<dyn std::error::Error + Send + Sync> {
        Box::new(PerfOutputError::new(request.output, Box::new(error)))
    };

    let mut collector = match request.format {
        PerfOutput::Flamegraph => PreparedReplay::from(
            FlamegraphCollector::new(context.root_pid)
                .with_filter_python_runtime(filter_runtime)
                .with_hide_importlib(request.hide_importlib)
                .with_full_filenames(request.full_filenames),
        ),
        PerfOutput::Binary => PreparedReplay::from(
            BinaryCollector::new(
                request.output,
                request.python_version,
                context.start_timestamp_us,
                sample_interval,
                request.binary_compression,
            )
            .map_err(output_error)?
            .with_filter_python_runtime(filter_runtime)
            .with_hide_importlib(request.hide_importlib),
        ),
        PerfOutput::Gecko => PreparedReplay::from(
            GeckoCollector::with_options(
                request.output,
                context.start_timestamp_us,
                sample_interval,
                GeckoOptions {
                    skip_idle: request.gecko_skip_idle,
                    full_filenames: request.full_filenames,
                },
            )
            .map_err(output_error)?
            .with_filter_python_runtime(filter_runtime)
            .with_hide_importlib(request.hide_importlib),
        ),
        PerfOutput::Speedscope => PreparedReplay::from(
            SpeedscopeCollector::new(request.output, sample_interval)
                .map_err(output_error)?
                .with_filter_python_runtime(filter_runtime)
                .with_hide_importlib(request.hide_importlib)
                .with_full_filenames(request.full_filenames),
        ),
        PerfOutput::Chrometrace => PreparedReplay::from(
            ChrometraceCollector::new(request.output, context.start_timestamp_us, sample_interval)
                .map_err(output_error)?
                .with_filter_python_runtime(filter_runtime)
                .with_hide_importlib(request.hide_importlib)
                .with_full_filenames(request.full_filenames),
        ),
        PerfOutput::Stackcollapse => PreparedReplay::from(
            StackCollapseCollector::new()
                .with_filter_python_runtime(filter_runtime)
                .with_hide_importlib(request.hide_importlib)
                .with_full_filenames(request.full_filenames),
        ),
    };
    collector.set_capture_metadata(&request.capture_metadata);
    Ok(collector)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_perf_collector_preserves_capture_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("profile.chronon");
        let output_path = output.to_string_lossy().into_owned();
        let request = PerfCollectorRequest {
            output: &output_path,
            format: PerfOutput::Binary,
            binary_compression: false,
            gecko_skip_idle: false,
            full_filenames: false,
            show_python_runtime: false,
            hide_importlib: false,
            python_version: (0, 0, 0),
            capture_metadata: CaptureMetadata {
                profiler_version: Some("test-version".to_string()),
                processes: Vec::new(),
            },
        };

        build_collector(
            &request,
            PerfCollectorContext {
                root_pid: 1,
                start_timestamp_us: 1,
                sample_interval_us: 1,
            },
        )
        .unwrap()
        .finish(request.output)
        .unwrap();
        let reader =
            chronon_formats::collectors::binary_format::ProfileReader::open(output).unwrap();

        assert_eq!(reader.capture_metadata(), Some(&request.capture_metadata));
    }
}

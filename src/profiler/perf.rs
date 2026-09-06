use std::num::NonZeroU64;

use chronon_formats::collectors::{CaptureMetadata, PreparedReplay};
use chronon_perf::{PerfCollectorContext, PerfOutputError};

use super::collector::{build_file_collector, CollectorContext, CollectorOptions, OutputFormat};
use super::PythonVersion;

pub(crate) struct PerfCollectorRequest<'a> {
    pub(crate) output: &'a str,
    pub(crate) format: OutputFormat,
    pub(crate) options: CollectorOptions,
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
    let (major, minor, micro) = request.python_version;
    let mut collector = build_file_collector(
        request.format,
        &CollectorContext {
            pid: context.root_pid,
            output: request.output,
            python_version: PythonVersion {
                major,
                minor,
                micro,
            },
            start_timestamp_us: context.start_timestamp_us,
            sample_interval_us: NonZeroU64::new(context.sample_interval_us),
        },
        &request.options,
        None,
    )
    .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> {
        Box::new(PerfOutputError::new(request.output, Box::new(error)))
    })?
    .into_prepared_replay();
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
            format: OutputFormat::Binary,
            options: CollectorOptions {
                filters: chronon_formats::collectors::FrameFilters {
                    python_runtime: true,
                    importlib: false,
                },
                ..Default::default()
            },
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
        .finish()
        .unwrap();
        let reader =
            chronon_formats::collectors::binary_format::ProfileReader::open(output).unwrap();

        assert_eq!(reader.capture_metadata(), Some(&request.capture_metadata));
    }
}

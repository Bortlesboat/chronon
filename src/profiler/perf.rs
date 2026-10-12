use std::num::NonZeroU64;

use chronon_formats::collectors::{CaptureMetadata, PreparedReplay};
use chronon_perf::{PerfCollectorContext, PerfOutputError};

use super::collector::{
    build_file_collector, build_pyroscope_collector, resolve_pyroscope_target_options,
    CollectorContext, OutputFormat, RunCollectorOptions,
};
use super::PythonVersion;

/// Output settings captured before the perf subprocess starts.
pub struct PerfCollectorRequest<'a> {
    pub output: &'a str,
    pub local_format: Option<OutputFormat>,
    pub options: RunCollectorOptions,
    pub python_version: Option<PythonVersion>,
    pub capture_metadata: CaptureMetadata,
    pub streams_pyroscope: bool,
}

/// Build the closure that turns perf replay context into configured outputs.
pub fn collector_factory(
    mut request: PerfCollectorRequest<'_>,
    pid: i32,
) -> chronon_perf::Result<impl Fn(PerfCollectorContext) -> chronon_perf::Result<PreparedReplay> + '_>
{
    if request.streams_pyroscope {
        request.options.pyroscope =
            resolve_pyroscope_target_options(request.options.pyroscope, pid)?;
    }
    Ok(move |context| build_collector(&request, context))
}

fn build_collector(
    request: &PerfCollectorRequest<'_>,
    context: PerfCollectorContext,
) -> chronon_perf::Result<PreparedReplay> {
    let collector_context = CollectorContext {
        pid: context.root_pid,
        output: request.output,
        python_version: request.python_version,
        start_timestamp_us: context.start_timestamp_us,
        sample_interval_us: NonZeroU64::new(context.sample_interval_us),
    };
    let output_error = |error| PerfOutputError::new(request.output, Box::new(error));
    // Perf decodes each stack once, then the multiplexed replay sends it to
    // the local file and remote stream selected by the caller.
    let mut replays = Vec::with_capacity(2);
    if let Some(format) = request.local_format {
        let mut collector = build_file_collector(
            format,
            &collector_context,
            &request.options.collector,
            None,
            chronon_formats::collectors::PprofProfileKind::Cpu,
        )
        .map_err(output_error)?
        .into_prepared_replay();
        collector.set_capture_metadata(&request.capture_metadata);
        replays.push(collector);
    }
    if request.streams_pyroscope {
        let collector = build_pyroscope_collector(
            &collector_context,
            &request.options,
            request.options.pyroscope.clone(),
            None,
        )
        .map_err(output_error)?;
        replays.push(PreparedReplay::from(collector));
    }
    Ok(PreparedReplay::multiplex(replays))
}

#[cfg(test)]
mod tests {
    use super::super::collector::CollectorOptions;
    use super::*;

    #[test]
    fn binary_perf_collector_preserves_capture_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("profile.chronon");
        let output_path = output.to_string_lossy().into_owned();
        let request = PerfCollectorRequest {
            output: &output_path,
            local_format: Some(OutputFormat::Binary),
            options: RunCollectorOptions {
                collector: CollectorOptions {
                    filters: chronon_formats::collectors::FrameFilters {
                        python_runtime: true,
                        importlib: false,
                    },
                    ..Default::default()
                },
                pyroscope: Default::default(),
                profiling_mode: chronon::ProfilingMode::Cpu,
                native_only: false,
            },
            streams_pyroscope: false,
            python_version: None,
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

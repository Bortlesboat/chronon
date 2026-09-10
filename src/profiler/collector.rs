//! Collector construction for live profiling and replay.
//!
//! Centralizes output-format selection so `run` and `replay` build collectors
//! with the same opcode-label and runtime-frame-filter behavior.

use std::io;
use std::num::NonZeroU64;

#[cfg(any(target_os = "linux", test))]
use chronon_formats::collectors::PreparedReplay;
use chronon_formats::collectors::{
    BinaryCollector, ChrometraceCollector, Collector, GeckoCollector, GeckoOptions,
    MultiplexCollector, OpcodeLabels, OpcodeNameTable, SpeedscopeCollector, StackCountCollector,
};

use crate::profiler::PythonVersion;
use crate::pyroscope::{
    PyroscopeCollector, PyroscopeConfig, PyroscopeProfileKind, PyroscopeRuntime,
};
use chronon_formats::collectors::FrameFilters;
use chronon_formats::opcodes;

const NUMERIC_OPCODE_NAMES: OpcodeNameTable = [None; 256];

#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum, Default)]
/// Output formats accepted by live capture and replay.
pub(crate) enum OutputFormat {
    /// Flamegraph SVG output
    #[default]
    Flamegraph,
    /// Binary profile format (for post-processing)
    Binary,
    /// Firefox Profiler JSON format (<https://profiler.firefox.com/>)
    Gecko,
    /// Speedscope JSON format (<https://www.speedscope.app/>)
    Speedscope,
    /// Perfetto protobuf trace (<https://ui.perfetto.dev/>)
    Chrometrace,
    /// Collapsed/folded stack format (for FlameGraph tools)
    Stackcollapse,
    /// Stream pprof windows to Grafana Pyroscope
    Pyroscope,
}

/// Collector settings that do not depend on one output path.
pub(crate) struct RunCollectorOptions {
    pub(crate) collector: CollectorOptions,
    pub(crate) pyroscope: crate::pyroscope::PyroscopeOptions,
    pub(crate) profiling_mode: chronon::ProfilingMode,
    pub(crate) native_only: bool,
}

/// Owned request that can build collectors on a worker thread.
pub(crate) struct OwnedRunCollectorRequest {
    pub(crate) pid: i32,
    pub(crate) output: String,
    pub(crate) formats: Vec<OutputFormat>,
    pub(crate) python_version: PythonVersion,
    pub(crate) start_timestamp_us: u64,
    pub(crate) sample_interval_us: Option<NonZeroU64>,
    pub(crate) options: RunCollectorOptions,
    pub(crate) opcodes: bool,
}

impl OwnedRunCollectorRequest {
    pub(crate) fn build(self) -> io::Result<(Box<dyn Collector>, Option<String>)> {
        let opcode_format = self
            .formats
            .iter()
            .copied()
            .find(|format| !matches!(format, OutputFormat::Binary))
            .unwrap_or(OutputFormat::Binary);
        let opcode_plan = plan_opcode_labels(opcode_format, self.python_version, self.opcodes);
        let context = CollectorContext {
            pid: self.pid,
            output: &self.output,
            python_version: Some(self.python_version),
            start_timestamp_us: self.start_timestamp_us,
            sample_interval_us: self.sample_interval_us,
        };
        let collector = build_run_collector(
            &context,
            self.formats.into_iter(),
            &self.options,
            opcode_plan.labels,
        )?;
        Ok((collector, opcode_plan.warning))
    }
}

fn pyroscope_profile_kind(mode: chronon::ProfilingMode) -> PyroscopeProfileKind {
    match mode {
        chronon::ProfilingMode::Cpu => PyroscopeProfileKind::ProcessCpu,
        chronon::ProfilingMode::Wall | chronon::ProfilingMode::All => PyroscopeProfileKind::Wall,
        chronon::ProfilingMode::Gil => PyroscopeProfileKind::Gil,
        chronon::ProfilingMode::Exception => PyroscopeProfileKind::Exception,
    }
}

pub(crate) fn pyroscope_fallback_service_name(pid: i32) -> String {
    chronon_process::process_name(pid).unwrap_or_else(|| format!("pid-{pid}"))
}

#[derive(Debug, thiserror::Error)]
/// Failure to resolve a Pyroscope label from the target environment.
enum PyroscopeLabelError {
    #[error("Failed to read target environment variables from process {pid}: {source}")]
    ReadTarget {
        pid: i32,
        #[source]
        source: chronon_process::Error,
    },
    #[error("Failed to read environment variable `{variable}` from process {pid}: {source}")]
    ReadVariable {
        pid: i32,
        variable: String,
        #[source]
        source: chronon_process::Error,
    },
    #[error(
        "Target process {pid} does not define environment variable `{variable}` requested by --pyroscope-label-from-env"
    )]
    MissingVariable { pid: i32, variable: String },
}

fn resolve_pyroscope_environment_labels(
    mut options: crate::pyroscope::PyroscopeOptions,
    pid: i32,
) -> Result<crate::pyroscope::PyroscopeOptions, PyroscopeLabelError> {
    let selectors = std::mem::take(&mut options.labels_from_env);
    if selectors.is_empty() {
        return Ok(options);
    }
    let variables = selectors
        .iter()
        .map(|(_, variable)| variable.as_str())
        .collect::<Vec<_>>();
    let values = chronon_process::environment_variables(pid, &variables)
        .map_err(|source| PyroscopeLabelError::ReadTarget { pid, source })?;
    for ((label, variable), value) in selectors.into_iter().zip(values) {
        let value = match value {
            Ok(value) => value,
            Err(source) => {
                return Err(PyroscopeLabelError::ReadVariable {
                    pid,
                    variable,
                    source,
                });
            }
        };
        let Some(value) = value else {
            return Err(PyroscopeLabelError::MissingVariable { pid, variable });
        };
        options.labels.push((label, value));
    }
    Ok(options)
}

pub(crate) fn resolve_pyroscope_target_options(
    options: crate::pyroscope::PyroscopeOptions,
    pid: i32,
) -> io::Result<crate::pyroscope::PyroscopeOptions> {
    resolve_pyroscope_environment_labels(options, pid)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
}

pub(crate) fn build_pyroscope_collector(
    ctx: &CollectorContext<'_>,
    opts: &RunCollectorOptions,
    options: crate::pyroscope::PyroscopeOptions,
    opcode_labels: Option<OpcodeLabels>,
) -> io::Result<PyroscopeCollector> {
    let sample_interval_us = ctx.sample_interval_us.ok_or_else(|| {
        io::Error::other(crate::pyroscope::PyroscopeConfigError::SampleRateOutOfRange)
    })?;
    let config = PyroscopeConfig::new(
        options,
        pyroscope_fallback_service_name(ctx.pid),
        pyroscope_profile_kind(opts.profiling_mode),
        ctx.python_version
            .filter(|_| !opts.native_only)
            .map(|version| PyroscopeRuntime::python(version.to_string())),
    )
    .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    PyroscopeCollector::new(
        config,
        sample_interval_us,
        opts.collector.filters,
        opts.collector.full_filenames,
        opcode_labels,
    )
    .map_err(io::Error::other)
}

/// Target and timing metadata passed to a file collector.
pub(crate) struct CollectorContext<'a> {
    pub(crate) pid: i32,
    pub(crate) output: &'a str,
    pub(crate) python_version: Option<PythonVersion>,
    pub(crate) start_timestamp_us: u64,
    pub(crate) sample_interval_us: Option<NonZeroU64>,
}

#[derive(Default)]
/// Output behavior shared by live capture and replay.
pub(crate) struct CollectorOptions {
    pub(crate) filters: FrameFilters,
    pub(crate) gecko_skip_idle: bool,
    pub(crate) full_filenames: bool,
    pub(crate) binary_compression: bool,
}

/// Opcode names selected for an output format, plus an optional fallback warning.
pub(crate) struct OpcodeLabelPlan {
    pub(crate) labels: Option<OpcodeLabels>,
    pub(crate) warning: Option<String>,
}

pub(crate) fn plan_opcode_labels(
    format: OutputFormat,
    version: PythonVersion,
    enabled: bool,
) -> OpcodeLabelPlan {
    if !enabled || matches!(format, OutputFormat::Binary) {
        return OpcodeLabelPlan {
            labels: None,
            warning: None,
        };
    }

    match opcodes::opcode_table(version.major, version.minor) {
        Some(table) => OpcodeLabelPlan {
            labels: Some(OpcodeLabels::new(table)),
            warning: None,
        },
        None => OpcodeLabelPlan {
            labels: Some(OpcodeLabels::new(&NUMERIC_OPCODE_NAMES)),
            warning: Some(format!(
                "Opcode names for Python {}.{} are not bundled; using numeric opcode labels instead.",
                version.major, version.minor
            )),
        },
    }
}

/// Concrete file collector before it is erased behind a collector trait object.
pub(super) enum FileCollector {
    StackCount(StackCountCollector),
    Binary(BinaryCollector),
    Gecko(GeckoCollector),
    Speedscope(SpeedscopeCollector),
    Chrometrace(ChrometraceCollector),
}

impl FileCollector {
    fn into_collector(self) -> Box<dyn Collector> {
        match self {
            Self::StackCount(collector) => Box::new(collector),
            Self::Binary(collector) => Box::new(collector),
            Self::Gecko(collector) => Box::new(collector),
            Self::Speedscope(collector) => Box::new(collector),
            Self::Chrometrace(collector) => Box::new(collector),
        }
    }

    #[cfg(any(target_os = "linux", test))]
    pub(super) fn into_prepared_replay(self) -> PreparedReplay {
        match self {
            Self::StackCount(collector) => PreparedReplay::from(collector),
            Self::Binary(collector) => PreparedReplay::from(collector),
            Self::Gecko(collector) => PreparedReplay::from(collector),
            Self::Speedscope(collector) => PreparedReplay::from(collector),
            Self::Chrometrace(collector) => PreparedReplay::from(collector),
        }
    }
}

pub(super) fn build_file_collector(
    format: OutputFormat,
    ctx: &CollectorContext<'_>,
    options: &CollectorOptions,
    labels: Option<OpcodeLabels>,
) -> io::Result<FileCollector> {
    match format {
        OutputFormat::Flamegraph => Ok(FileCollector::StackCount(
            StackCountCollector::flamegraph(ctx.output, ctx.pid)
                .with_filters(options.filters)
                .with_opcode_labels(labels)
                .with_full_filenames(options.full_filenames),
        )),
        OutputFormat::Binary => Ok(FileCollector::Binary(
            BinaryCollector::new(
                ctx.output,
                ctx.python_version.unwrap_or_default().as_tuple(),
                ctx.start_timestamp_us,
                ctx.sample_interval_us,
                options.binary_compression,
            )?
            .with_filters(options.filters),
        )),
        OutputFormat::Gecko => Ok(FileCollector::Gecko(
            GeckoCollector::with_options(
                ctx.output,
                ctx.start_timestamp_us,
                ctx.sample_interval_us,
                GeckoOptions {
                    skip_idle: options.gecko_skip_idle,
                    full_filenames: options.full_filenames,
                },
            )?
            .with_filters(options.filters)
            .with_opcode_labels(labels),
        )),
        OutputFormat::Speedscope => Ok(FileCollector::Speedscope(
            SpeedscopeCollector::new(ctx.output, ctx.sample_interval_us)?
                .with_filters(options.filters)
                .with_opcode_labels(labels)
                .with_full_filenames(options.full_filenames),
        )),
        OutputFormat::Chrometrace => Ok(FileCollector::Chrometrace(
            ChrometraceCollector::new(ctx.output, ctx.start_timestamp_us, ctx.sample_interval_us)?
                .with_filters(options.filters)
                .with_opcode_labels(labels)
                .with_full_filenames(options.full_filenames),
        )),
        OutputFormat::Stackcollapse => Ok(FileCollector::StackCount(
            StackCountCollector::collapsed(ctx.output)
                .with_filters(options.filters)
                .with_opcode_labels(labels)
                .with_full_filenames(options.full_filenames),
        )),
        OutputFormat::Pyroscope => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "pyroscope format is handled by the run collector builder",
        )),
    }
}

pub(crate) fn build_run_collector<I>(
    ctx: &CollectorContext,
    formats: I,
    opts: &RunCollectorOptions,
    opcode_labels: Option<OpcodeLabels>,
) -> io::Result<Box<dyn Collector>>
where
    I: ExactSizeIterator<Item = OutputFormat>,
{
    let mut collectors = Vec::with_capacity(formats.len());

    for format in formats {
        let collector: Box<dyn Collector> = match format {
            OutputFormat::Pyroscope => {
                let options = resolve_pyroscope_target_options(opts.pyroscope.clone(), ctx.pid)?;
                Box::new(build_pyroscope_collector(
                    ctx,
                    opts,
                    options,
                    opcode_labels.clone(),
                )?)
            }
            format => build_file_collector(format, ctx, &opts.collector, opcode_labels.clone())
                .map_err(|error| collector_io_error(format, error))?
                .into_collector(),
        };
        collectors.push(collector);
    }

    match collectors.len() {
        0 => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "at least one output format is required",
        )),
        1 => collectors.pop().ok_or_else(|| {
            io::Error::other("collector list became empty after its length was checked")
        }),
        // Multiplex preserves one sampling pass while feeding every requested
        // output format in the same order.
        _ => Ok(Box::new(MultiplexCollector::new(collectors))),
    }
}

pub(crate) fn build_replay_collector_with_options(
    format: OutputFormat,
    output: &str,
    start_timestamp_us: u64,
    sample_interval_us: Option<NonZeroU64>,
    python_version: PythonVersion,
    opcode_labels: Option<OpcodeLabels>,
    options: &CollectorOptions,
) -> io::Result<Box<dyn Collector>> {
    const REPLAY_PID: i32 = 0;

    build_file_collector(
        format,
        &CollectorContext {
            pid: REPLAY_PID,
            output,
            python_version: Some(python_version),
            start_timestamp_us,
            sample_interval_us,
        },
        options,
        opcode_labels,
    )
    .map(FileCollector::into_collector)
    .map_err(|error| collector_io_error(format, error))
}

fn collector_io_error(format: OutputFormat, error: io::Error) -> io::Error {
    let format = match format {
        OutputFormat::Binary => "binary",
        OutputFormat::Gecko => "Gecko",
        OutputFormat::Speedscope => "Speedscope",
        OutputFormat::Chrometrace => "Chrome trace",
        OutputFormat::Flamegraph | OutputFormat::Stackcollapse | OutputFormat::Pyroscope => {
            return error;
        }
    };
    io::Error::new(
        error.kind(),
        format!("failed to create {format} collector: {error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronon::{FrameInfo, FrameList, LocationInfo};

    fn python_frame(func: &str, opcode: u8) -> FrameInfo {
        FrameInfo {
            file_name: "test.py".into(),
            location: LocationInfo {
                lineno: 1,
                end_lineno: 1,
                column: 0,
                end_column: 0,
            },
            func_name: func.into(),
            opcode: Some(opcode),
            entry_frame: Default::default(),
            basename_start: 0,
        }
    }

    #[test]
    fn unsupported_versions_fall_back_to_numeric_opcode_labels() {
        let plan = plan_opcode_labels(
            OutputFormat::Stackcollapse,
            PythonVersion {
                major: 3,
                minor: 99,
                micro: 0,
            },
            true,
        );

        assert!(
            plan.warning
                .as_deref()
                .is_some_and(|msg| msg.contains("using numeric opcode labels instead")),
            "unsupported versions should produce a numeric-fallback warning"
        );

        let labels = plan.labels.expect("numeric labels should be available");
        let frames = FrameList::owned(vec![python_frame("target", 250)]);
        let output = tempfile::NamedTempFile::new().expect("create collector output");
        let output_path = output.path().to_string_lossy().into_owned();
        let mut collector = StackCountCollector::collapsed(&output_path);
        collector.set_opcode_labels(Some(labels));
        collector
            .collect(1, 1, 1, &frames, chronon_unwind::ThreadStatus::empty())
            .expect("collect frame");
        Box::new(collector).finish().expect("finish collector");
        let collapsed = std::fs::read_to_string(output_path).expect("read collector output");
        assert_eq!(collapsed, "target (test.py:1);opcode:250 1\n");
    }

    #[test]
    fn binary_output_skips_opcode_label_planning() {
        let plan = plan_opcode_labels(
            OutputFormat::Binary,
            PythonVersion {
                major: 3,
                minor: 99,
                micro: 0,
            },
            true,
        );

        assert!(plan.labels.is_none());
        assert!(plan.warning.is_none());
    }

    #[test]
    fn file_collector_options_match_for_direct_and_prepared_collection() {
        let temp = tempfile::tempdir().unwrap();
        let options = CollectorOptions {
            filters: FrameFilters {
                importlib: true,
                ..Default::default()
            },
            full_filenames: true,
            ..Default::default()
        };
        let mut target = python_frame("target", 250);
        target.file_name = "/src/worker.py".into();
        let mut import = python_frame("bootstrap", 251);
        import.file_name = "<frozen importlib._bootstrap>".into();
        import.opcode = None;
        let frames = FrameList::owned(vec![target, import]);

        for prepared in [false, true] {
            let output = temp.path().join(format!("{prepared}.collapsed"));
            let collector = build_file_collector(
                OutputFormat::Stackcollapse,
                &CollectorContext {
                    pid: 1,
                    output: output.to_str().unwrap(),
                    python_version: Some(PythonVersion::default()),
                    start_timestamp_us: 0,
                    sample_interval_us: NonZeroU64::new(10),
                },
                &options,
                Some(OpcodeLabels::new(&NUMERIC_OPCODE_NAMES)),
            )
            .unwrap();
            if prepared {
                let mut collector = collector.into_prepared_replay();
                let stack = collector.prepare_stack(&frames).unwrap().unwrap();
                for timestamp in [10, 20] {
                    let sample = collector
                        .prepare_sample(1, 2, timestamp, chronon::ThreadStatus::empty())
                        .unwrap()
                        .unwrap();
                    collector.collect_sample(stack, sample).unwrap();
                }
                collector.finish().unwrap();
            } else {
                let mut collector = collector.into_collector();
                for timestamp in [10, 20] {
                    collector
                        .collect(1, 2, timestamp, &frames, chronon::ThreadStatus::empty())
                        .unwrap();
                }
                collector.finish().unwrap();
            }
            assert_eq!(
                std::fs::read_to_string(output).unwrap(),
                "target (/src/worker.py:1);opcode:250 2\n",
            );
        }
    }

    #[test]
    fn resolves_label_from_target_environment() {
        let Ok(expected) = std::env::var("PATH") else {
            return;
        };
        let options = crate::pyroscope::PyroscopeOptions {
            labels_from_env: vec![("target.path".to_string(), "PATH".to_string())],
            ..crate::pyroscope::PyroscopeOptions::default()
        };

        let resolved = resolve_pyroscope_environment_labels(
            options,
            i32::try_from(std::process::id()).unwrap(),
        )
        .unwrap();

        assert_eq!(resolved.labels, vec![("target.path".to_string(), expected)]);
        assert_eq!(resolved.labels_from_env, Vec::new());
    }
}

//! Collector construction for live profiling and replay.
//!
//! Centralizes output-format selection so `run` and `replay` build collectors
//! with the same opcode-label and runtime-frame-filter behavior.

use std::io;
use std::num::NonZeroU64;

use chronon_formats::collectors::{
    BinaryCollector, Collector, GeckoCollector, GeckoOptions, MultiplexCollector, OpcodeLabels,
    OpcodeNameTable, PprofProfileKind, PreparedReplay, SpeedscopeCollector, StackCountCollector,
};

#[cfg(feature = "pprof")]
use chronon_formats::collectors::PprofCollector;

use crate::profiler::PythonVersion;
#[cfg(feature = "pyroscope")]
use crate::pyroscope::{
    PyroscopeCollector, PyroscopeConfig, PyroscopeProfileKind, PyroscopeRuntime,
};
#[cfg(feature = "chrometrace")]
use chronon_formats::collectors::ChrometraceCollector;
use chronon_formats::collectors::FrameFilters;
use chronon_formats::opcodes;

const NUMERIC_OPCODE_NAMES: OpcodeNameTable = [None; 256];

#[derive(Clone, Copy, Debug, Eq, PartialEq, Default)]
/// Output formats accepted by live capture and replay.
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
pub enum OutputFormat {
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
    /// Gzip-compressed pprof protobuf.
    Pprof,
    /// Stream pprof windows to Grafana Pyroscope
    Pyroscope,
}

/// Collector settings that do not depend on one output path.
pub struct RunCollectorOptions {
    pub collector: CollectorOptions,
    #[cfg(feature = "pyroscope")]
    pub pyroscope: crate::pyroscope::PyroscopeOptions,
    pub profiling_mode: chronon::ProfilingMode,
    pub native_only: bool,
}

/// Owned request that can build collectors on a worker thread.
pub struct OwnedRunCollectorRequest {
    pub pid: i32,
    pub output: String,
    pub formats: Vec<OutputFormat>,
    pub python_version: PythonVersion,
    pub start_timestamp_us: u64,
    pub sample_interval_us: Option<NonZeroU64>,
    pub options: RunCollectorOptions,
    pub opcodes: bool,
}

impl OwnedRunCollectorRequest {
    pub fn build(self) -> io::Result<(Box<dyn Collector>, Option<String>)> {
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

#[cfg(feature = "pyroscope")]
fn pyroscope_profile_kind(mode: chronon::ProfilingMode) -> PyroscopeProfileKind {
    match mode {
        chronon::ProfilingMode::Cpu => PyroscopeProfileKind::ProcessCpu,
        chronon::ProfilingMode::Wall | chronon::ProfilingMode::All => PyroscopeProfileKind::Wall,
        chronon::ProfilingMode::Gil => PyroscopeProfileKind::Gil,
        chronon::ProfilingMode::Exception => PyroscopeProfileKind::Exception,
    }
}

/// Map capture filtering to the matching pprof sample-type name.
pub fn pprof_profile_kind(mode: chronon::ProfilingMode) -> PprofProfileKind {
    match mode {
        chronon::ProfilingMode::Cpu => PprofProfileKind::Cpu,
        chronon::ProfilingMode::Wall | chronon::ProfilingMode::All => PprofProfileKind::Wall,
        chronon::ProfilingMode::Gil => PprofProfileKind::Gil,
        chronon::ProfilingMode::Exception => PprofProfileKind::Exception,
    }
}

#[cfg(feature = "pyroscope")]
pub fn pyroscope_fallback_service_name(pid: i32) -> String {
    chronon_process::process_name(pid).unwrap_or_else(|| format!("pid-{pid}"))
}

#[derive(Debug, thiserror::Error)]
/// Failure to resolve a Pyroscope label from the target environment.
#[cfg(feature = "pyroscope")]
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

#[cfg(feature = "pyroscope")]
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

#[cfg(feature = "pyroscope")]
pub fn resolve_pyroscope_target_options(
    options: crate::pyroscope::PyroscopeOptions,
    pid: i32,
) -> io::Result<crate::pyroscope::PyroscopeOptions> {
    resolve_pyroscope_environment_labels(options, pid)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
}

#[cfg(feature = "pyroscope")]
pub fn build_pyroscope_collector(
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
pub struct CollectorContext<'a> {
    pub pid: i32,
    pub output: &'a str,
    pub python_version: Option<PythonVersion>,
    pub start_timestamp_us: u64,
    pub sample_interval_us: Option<NonZeroU64>,
}

#[derive(Default)]
/// Output behavior shared by live capture and replay.
pub struct CollectorOptions {
    pub filters: FrameFilters,
    pub gecko_skip_idle: bool,
    pub full_filenames: bool,
    pub binary_compression: bool,
}

/// Opcode names selected for an output format, plus an optional fallback warning.
pub struct OpcodeLabelPlan {
    pub labels: Option<OpcodeLabels>,
    pub warning: Option<String>,
}

pub fn plan_opcode_labels(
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
    Binary(Box<BinaryCollector>),
    Gecko(GeckoCollector),
    Speedscope(SpeedscopeCollector),
    #[cfg(feature = "chrometrace")]
    Chrometrace(Box<ChrometraceCollector>),
    #[cfg(feature = "pprof")]
    Pprof(PprofCollector),
}

impl FileCollector {
    fn into_collector(self) -> Box<dyn Collector> {
        match self {
            Self::StackCount(collector) => Box::new(collector),
            Self::Binary(collector) => collector,
            Self::Gecko(collector) => Box::new(collector),
            Self::Speedscope(collector) => Box::new(collector),
            #[cfg(feature = "chrometrace")]
            Self::Chrometrace(collector) => collector,
            #[cfg(feature = "pprof")]
            Self::Pprof(collector) => Box::new(collector),
        }
    }

    pub(super) fn into_prepared_replay(self) -> PreparedReplay {
        match self {
            Self::StackCount(collector) => PreparedReplay::from(collector),
            Self::Binary(collector) => PreparedReplay::from(*collector),
            Self::Gecko(collector) => PreparedReplay::from(collector),
            Self::Speedscope(collector) => PreparedReplay::from(collector),
            #[cfg(feature = "chrometrace")]
            Self::Chrometrace(collector) => PreparedReplay::from(*collector),
            #[cfg(feature = "pprof")]
            Self::Pprof(collector) => PreparedReplay::from(collector),
        }
    }
}

/// Build one local collector; `pprof_kind` is ignored by other formats.
pub(super) fn build_file_collector(
    format: OutputFormat,
    ctx: &CollectorContext<'_>,
    options: &CollectorOptions,
    labels: Option<OpcodeLabels>,
    _pprof_kind: PprofProfileKind,
) -> io::Result<FileCollector> {
    match format {
        #[cfg(feature = "flamegraph")]
        OutputFormat::Flamegraph => Ok(FileCollector::StackCount(
            StackCountCollector::flamegraph(ctx.output, ctx.pid)
                .with_filters(options.filters)
                .with_opcode_labels(labels)
                .with_full_filenames(options.full_filenames),
        )),
        OutputFormat::Binary => Ok(FileCollector::Binary(Box::new(
            BinaryCollector::new(
                ctx.output,
                ctx.python_version.unwrap_or_default().as_tuple(),
                ctx.start_timestamp_us,
                ctx.sample_interval_us,
                options.binary_compression,
            )?
            .with_filters(options.filters),
        ))),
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
        #[cfg(feature = "chrometrace")]
        OutputFormat::Chrometrace => Ok(FileCollector::Chrometrace(Box::new(
            ChrometraceCollector::new(ctx.output, ctx.start_timestamp_us, ctx.sample_interval_us)?
                .with_filters(options.filters)
                .with_opcode_labels(labels)
                .with_full_filenames(options.full_filenames),
        ))),
        OutputFormat::Stackcollapse => Ok(FileCollector::StackCount(
            StackCountCollector::collapsed(ctx.output)
                .with_filters(options.filters)
                .with_opcode_labels(labels)
                .with_full_filenames(options.full_filenames),
        )),
        #[cfg(not(feature = "flamegraph"))]
        OutputFormat::Flamegraph => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "flamegraph feature is disabled",
        )),
        #[cfg(not(feature = "chrometrace"))]
        OutputFormat::Chrometrace => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "chrometrace feature is disabled",
        )),
        #[cfg(feature = "pprof")]
        OutputFormat::Pprof => Ok(FileCollector::Pprof(
            PprofCollector::new(
                ctx.output,
                ctx.start_timestamp_us,
                ctx.sample_interval_us,
                _pprof_kind,
            )
            .with_filters(options.filters)
            .with_opcode_labels(labels)
            .with_full_filenames(options.full_filenames),
        )),
        #[cfg(not(feature = "pprof"))]
        OutputFormat::Pprof => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "pprof feature is disabled",
        )),
        OutputFormat::Pyroscope => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "pyroscope format is handled by the run collector builder",
        )),
    }
}

pub fn build_run_collector<I>(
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
            #[cfg(feature = "pyroscope")]
            OutputFormat::Pyroscope => {
                let options = resolve_pyroscope_target_options(opts.pyroscope.clone(), ctx.pid)?;
                Box::new(build_pyroscope_collector(
                    ctx,
                    opts,
                    options,
                    opcode_labels.clone(),
                )?)
            }
            format => build_file_collector(
                format,
                ctx,
                &opts.collector,
                opcode_labels.clone(),
                pprof_profile_kind(opts.profiling_mode),
            )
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

/// Build one prepared replay collector; `pprof_kind` is ignored by other formats.
#[allow(clippy::too_many_arguments)]
pub fn build_prepared_replay(
    format: OutputFormat,
    output: &str,
    start_timestamp_us: u64,
    sample_interval_us: Option<NonZeroU64>,
    python_version: PythonVersion,
    opcode_labels: Option<OpcodeLabels>,
    options: &CollectorOptions,
    pprof_kind: PprofProfileKind,
) -> io::Result<PreparedReplay> {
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
        pprof_kind,
    )
    .map(|collector| match collector {
        // Replay output must match feeding every record through `collect`.
        #[cfg(feature = "chrometrace")]
        FileCollector::Chrometrace(collector) => {
            PreparedReplay::from(collector.with_replay_interning_like_collect())
        }
        collector => collector.into_prepared_replay(),
    })
    .map_err(|error| collector_io_error(format, error))
}

fn collector_io_error(format: OutputFormat, error: io::Error) -> io::Error {
    let format = match format {
        OutputFormat::Binary => "binary",
        OutputFormat::Gecko => "Gecko",
        OutputFormat::Speedscope => "Speedscope",
        OutputFormat::Chrometrace => "Chrome trace",
        OutputFormat::Pprof => "pprof",
        OutputFormat::Flamegraph | OutputFormat::Stackcollapse | OutputFormat::Pyroscope => {
            return error;
        }
    };
    io::Error::new(
        error.kind(),
        format!("failed to create {format} collector: {error}"),
    )
}

/// CLI presentation and capability data for one output format.
struct FormatMeta {
    default_filename: &'static str,
    cli_name: &'static str,
    label: &'static str,
    viewer_url: Option<&'static str>,
    supports_merge: bool,
}

impl OutputFormat {
    fn meta(self) -> FormatMeta {
        match self {
            Self::Flamegraph => FormatMeta {
                default_filename: "profile.svg",
                cli_name: "flamegraph",
                label: "flamegraph SVG",
                viewer_url: None,
                supports_merge: false,
            },
            Self::Binary => FormatMeta {
                default_filename: "profile.bin",
                cli_name: "binary",
                label: "binary profile",
                viewer_url: None,
                supports_merge: true,
            },
            Self::Gecko => FormatMeta {
                default_filename: "profile.gecko.json",
                cli_name: "gecko",
                label: "Firefox Profiler JSON",
                viewer_url: Some("https://profiler.firefox.com/"),
                supports_merge: true,
            },
            Self::Speedscope => FormatMeta {
                default_filename: "profile.speedscope.json",
                cli_name: "speedscope",
                label: "speedscope JSON",
                viewer_url: Some("https://www.speedscope.app/"),
                supports_merge: true,
            },
            Self::Chrometrace => FormatMeta {
                default_filename: "profile.chrometrace.json",
                cli_name: "chrometrace",
                label: "Perfetto protobuf trace",
                viewer_url: Some("https://ui.perfetto.dev/"),
                supports_merge: true,
            },
            Self::Stackcollapse => FormatMeta {
                default_filename: "profile.folded",
                cli_name: "stackcollapse",
                label: "collapsed stacks",
                viewer_url: None,
                supports_merge: false,
            },
            Self::Pprof => FormatMeta {
                default_filename: "profile.pb.gz",
                cli_name: "pprof",
                label: "pprof profile",
                viewer_url: None,
                supports_merge: true,
            },
            Self::Pyroscope => FormatMeta {
                default_filename: "pyroscope",
                cli_name: "pyroscope",
                label: "Pyroscope remote stream",
                viewer_url: None,
                supports_merge: false,
            },
        }
    }

    /// Returns the default output filename for this format.
    pub fn default_filename(self) -> &'static str {
        self.meta().default_filename
    }

    /// Returns the CLI value name used with `--format`.
    pub fn cli_name(self) -> &'static str {
        self.meta().cli_name
    }

    /// Returns a human-readable description of the format.
    pub fn label(self) -> &'static str {
        self.meta().label
    }

    /// Returns the URL of an interactive viewer for this format, if any.
    #[must_use]
    pub fn viewer_url(self) -> Option<&'static str> {
        self.meta().viewer_url
    }

    /// Whether this format can be produced by replaying a merged bundle.
    #[must_use]
    pub fn supports_merge(self) -> bool {
        self.meta().supports_merge
    }

    #[must_use]
    pub fn writes_local_file(self) -> bool {
        !matches!(self, Self::Pyroscope)
    }

    /// The first requested format that writes a local file, falling back to the
    /// first format when every requested format streams remotely.
    ///
    /// Panics if `formats` is empty; callers always pass a non-empty list.
    #[must_use]
    pub fn primary(formats: &[OutputFormat]) -> OutputFormat {
        formats
            .iter()
            .copied()
            .find(|format| format.writes_local_file())
            .unwrap_or(formats[0])
    }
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
                PprofProfileKind::Wall,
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

    #[cfg(feature = "pyroscope")]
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

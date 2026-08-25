//! Collector construction for live profiling and replay.
//!
//! Centralizes output-format selection so `run` and `replay` build collectors
//! with the same opcode-label and runtime-frame-filter behavior.

use std::io;
use std::num::NonZeroU64;

use chronon_formats::collectors::{
    BinaryCollector, ChrometraceCollector, Collector, FlamegraphCollector, GeckoCollector,
    GeckoOptions, MultiplexCollector, OpcodeLabels, OpcodeNameTable, SpeedscopeCollector,
    StackCollapseCollector,
};

use crate::profiler::{opcode_names, PythonVersion};
use crate::pyroscope::{
    PyroscopeCollector, PyroscopeConfig, PyroscopeProfileKind, PyroscopeRuntime,
};
use chronon_formats::collectors::FrameFilters;

const NUMERIC_OPCODE_NAMES: OpcodeNameTable = [None; 256];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CollectorFormat {
    Flamegraph,
    Binary,
    Gecko,
    Speedscope,
    Chrometrace,
    Stackcollapse,
    Pyroscope,
}

pub(crate) struct RunCollectorOptions {
    pub(crate) filters: FrameFilters,
    pub(crate) binary_compression: bool,
    pub(crate) gecko_skip_idle: bool,
    pub(crate) full_filenames: bool,
    pub(crate) pyroscope: crate::pyroscope::PyroscopeOptions,
    pub(crate) profiling_mode: chronon::ProfilingMode,
    pub(crate) native_only: bool,
}

pub(crate) struct OwnedRunCollectorRequest {
    pub(crate) pid: i32,
    pub(crate) output: String,
    pub(crate) formats: Vec<CollectorFormat>,
    pub(crate) python_version: PythonVersion,
    pub(crate) start_timestamp_us: u64,
    pub(crate) sample_interval_us: Option<NonZeroU64>,
    pub(crate) options: RunCollectorOptions,
    pub(crate) opcode_format: CollectorFormat,
    pub(crate) opcodes: bool,
}

impl OwnedRunCollectorRequest {
    pub(crate) fn build(self) -> io::Result<(Box<dyn Collector>, Option<String>)> {
        let opcode_plan = plan_opcode_labels(self.opcode_format, self.python_version, self.opcodes);
        let context = CollectorContext {
            pid: self.pid,
            output: &self.output,
            python_version: self.python_version,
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
    chronon_process::executable_path(pid)
        .ok()
        .flatten()
        .map(|path| {
            let executable = path.to_string_lossy();
            let name = std::path::Path::new(executable.as_ref())
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| !name.is_empty())
                .unwrap_or(executable.as_ref())
                .to_owned();
            name.strip_suffix(" (deleted)").unwrap_or(&name).to_owned()
        })
        .unwrap_or_else(|| format!("pid-{pid}"))
}

#[derive(Debug, thiserror::Error)]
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

pub(crate) struct CollectorContext<'a> {
    pub(crate) pid: i32,
    pub(crate) output: &'a str,
    pub(crate) python_version: PythonVersion,
    pub(crate) start_timestamp_us: u64,
    pub(crate) sample_interval_us: Option<NonZeroU64>,
}

#[derive(Default)]
pub(crate) struct ReplayOptions {
    pub(crate) filters: FrameFilters,
    pub(crate) gecko_skip_idle: bool,
    pub(crate) full_filenames: bool,
    pub(crate) binary_compression: bool,
}

pub(crate) struct OpcodeLabelPlan {
    pub(crate) labels: Option<OpcodeLabels>,
    pub(crate) warning: Option<String>,
}

pub(crate) fn plan_opcode_labels(
    format: CollectorFormat,
    version: PythonVersion,
    enabled: bool,
) -> OpcodeLabelPlan {
    if !enabled || matches!(format, CollectorFormat::Binary) {
        return OpcodeLabelPlan {
            labels: None,
            warning: None,
        };
    }

    match opcode_names::opcode_table(version.major, version.minor) {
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

/// Resolved per-format flags shared by the run and replay collector builders.
struct FormatCollectorParams<'a> {
    pid: i32,
    output: &'a str,
    start_timestamp_us: u64,
    sample_interval_us: Option<NonZeroU64>,
    filters: FrameFilters,
    full_filenames: bool,
    gecko_skip_idle: bool,
    opcode_labels: Option<OpcodeLabels>,
}

/// Frame filters and opcode labels every non-binary collector takes the same
/// way. The setters are inherent methods on each collector type, so the macro
/// below implements this per type, like `frame_filter_builders!` generates the
/// setters themselves. `with_full_filenames` stays out: Gecko takes that
/// setting through `GeckoOptions`.
trait SharedSetup: Sized {
    fn shared(self, filters: FrameFilters, opcode_labels: Option<OpcodeLabels>) -> Self;
}

macro_rules! shared_setup {
    ($($collector:ty),+ $(,)?) => {
        $(
            impl SharedSetup for $collector {
                fn shared(
                    self,
                    filters: FrameFilters,
                    opcode_labels: Option<OpcodeLabels>,
                ) -> Self {
                    let FrameFilters {
                        python_runtime,
                        importlib,
                    } = filters;
                    let collector = self
                        .with_filter_python_runtime(python_runtime)
                        .with_hide_importlib(importlib);
                    match opcode_labels {
                        Some(labels) => collector.with_opcode_names(labels),
                        None => collector,
                    }
                }
            }
        )+
    };
}

shared_setup!(
    FlamegraphCollector,
    GeckoCollector,
    SpeedscopeCollector,
    ChrometraceCollector,
    StackCollapseCollector,
);

/// Build any non-binary collector. The run and replay entry points resolve
/// their flags from different option structs, then share this builder.
fn build_format_collector(
    format: CollectorFormat,
    mut p: FormatCollectorParams,
) -> io::Result<Box<dyn Collector>> {
    // Labels are owned and only one arm runs, so take them once here.
    let labels = p.opcode_labels.take();

    match format {
        CollectorFormat::Flamegraph => Ok(Box::new(
            FlamegraphCollector::new(p.pid)
                .shared(p.filters, labels)
                .with_full_filenames(p.full_filenames),
        )),
        CollectorFormat::Gecko => Ok(Box::new(
            GeckoCollector::with_options(
                p.output,
                p.start_timestamp_us,
                p.sample_interval_us,
                GeckoOptions {
                    skip_idle: p.gecko_skip_idle,
                    full_filenames: p.full_filenames,
                },
            )
            .map_err(|error| collector_io_error("Gecko", error))?
            .shared(p.filters, labels),
        )),
        CollectorFormat::Speedscope => Ok(Box::new(
            SpeedscopeCollector::new(p.output, p.sample_interval_us)
                .map_err(|error| collector_io_error("Speedscope", error))?
                .shared(p.filters, labels)
                .with_full_filenames(p.full_filenames),
        )),
        CollectorFormat::Chrometrace => Ok(Box::new(
            ChrometraceCollector::new(p.output, p.start_timestamp_us, p.sample_interval_us)
                .map_err(|error| collector_io_error("Chrome trace", error))?
                .shared(p.filters, labels)
                .with_full_filenames(p.full_filenames),
        )),
        CollectorFormat::Stackcollapse => Ok(Box::new(
            StackCollapseCollector::new()
                .shared(p.filters, labels)
                .with_full_filenames(p.full_filenames),
        )),
        CollectorFormat::Pyroscope => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "pyroscope format is handled by the run collector builder",
        )),
        CollectorFormat::Binary => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "binary format is not handled by the streaming collector builder",
        )),
    }
}

struct BinaryCollectorParams<'a> {
    output: &'a str,
    python_version: PythonVersion,
    start_timestamp_us: u64,
    sample_interval_us: Option<NonZeroU64>,
    compression: bool,
    filters: FrameFilters,
}

fn build_binary_collector(p: BinaryCollectorParams<'_>) -> io::Result<Box<dyn Collector>> {
    let FrameFilters {
        python_runtime,
        importlib,
    } = p.filters;
    let collector = BinaryCollector::new(
        p.output,
        p.python_version.as_tuple(),
        p.start_timestamp_us,
        p.sample_interval_us,
        p.compression,
    )
    .map_err(|error| collector_io_error("binary", error))?
    .with_filter_python_runtime(python_runtime)
    .with_hide_importlib(importlib);
    Ok(Box::new(collector))
}

pub(crate) fn build_run_collector<I>(
    ctx: &CollectorContext,
    formats: I,
    opts: &RunCollectorOptions,
    opcode_labels: Option<OpcodeLabels>,
) -> io::Result<Box<dyn Collector>>
where
    I: ExactSizeIterator<Item = CollectorFormat>,
{
    let filters = opts.filters;
    let mut collectors = Vec::with_capacity(formats.len());

    for format in formats {
        let collector: Box<dyn Collector> = match format {
            CollectorFormat::Binary => build_binary_collector(BinaryCollectorParams {
                output: ctx.output,
                python_version: ctx.python_version,
                start_timestamp_us: ctx.start_timestamp_us,
                sample_interval_us: ctx.sample_interval_us,
                compression: opts.binary_compression,
                filters,
            })?,
            CollectorFormat::Pyroscope => {
                let sample_interval_us = ctx.sample_interval_us.ok_or_else(|| {
                    io::Error::other(crate::pyroscope::PyroscopeConfigError::SampleRateOutOfRange)
                })?;
                let options = resolve_pyroscope_environment_labels(opts.pyroscope.clone(), ctx.pid)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
                let config = PyroscopeConfig::new(
                    options,
                    pyroscope_fallback_service_name(ctx.pid),
                    pyroscope_profile_kind(opts.profiling_mode),
                    (!opts.native_only)
                        .then(|| PyroscopeRuntime::python(ctx.python_version.to_string())),
                )
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
                let c = PyroscopeCollector::new(
                    config,
                    sample_interval_us,
                    filters,
                    opts.full_filenames,
                    opcode_labels.clone(),
                )
                .map_err(io::Error::other)?;
                Box::new(c)
            }
            format => build_format_collector(
                format,
                FormatCollectorParams {
                    pid: ctx.pid,
                    output: ctx.output,
                    start_timestamp_us: ctx.start_timestamp_us,
                    sample_interval_us: ctx.sample_interval_us,
                    filters,
                    full_filenames: opts.full_filenames,
                    gecko_skip_idle: opts.gecko_skip_idle,
                    opcode_labels: opcode_labels.clone(),
                },
            )?,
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
        _ => Ok(Box::new(MultiplexCollector::new(collectors))),
    }
}

pub(crate) fn build_replay_collector_with_options(
    format: CollectorFormat,
    output: &str,
    start_timestamp_us: u64,
    sample_interval_us: Option<NonZeroU64>,
    python_version: PythonVersion,
    opcode_labels: Option<OpcodeLabels>,
    options: &ReplayOptions,
) -> io::Result<Box<dyn Collector>> {
    const REPLAY_PID: i32 = 0;

    match format {
        CollectorFormat::Binary => build_binary_collector(BinaryCollectorParams {
            output,
            python_version,
            start_timestamp_us,
            sample_interval_us,
            compression: options.binary_compression,
            filters: options.filters,
        }),
        format => build_format_collector(
            format,
            FormatCollectorParams {
                pid: REPLAY_PID,
                output,
                start_timestamp_us,
                sample_interval_us,
                filters: options.filters,
                full_filenames: options.full_filenames,
                gecko_skip_idle: options.gecko_skip_idle,
                opcode_labels,
            },
        ),
    }
}

fn collector_io_error(format: &str, error: io::Error) -> io::Error {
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
            CollectorFormat::Stackcollapse,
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
        let mut collector = StackCollapseCollector::new();
        collector.set_opcode_labels(Some(labels));
        collector
            .collect(1, 1, 1, &frames, chronon_unwind::ThreadStatus::empty())
            .expect("collect frame");
        Box::new(collector)
            .finish(&output_path)
            .expect("finish collector");
        let collapsed = std::fs::read_to_string(output_path).expect("read collector output");
        assert_eq!(collapsed, "target (test.py:1);opcode:250 1\n");
    }

    #[test]
    fn binary_output_skips_opcode_label_planning() {
        let plan = plan_opcode_labels(
            CollectorFormat::Binary,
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

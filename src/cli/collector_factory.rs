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

use super::opcode_names;
use crate::cli::commands::run::RunOptions;
use crate::cli::{OutputFormat, ProfileMode, PythonVersion};
use crate::pyroscope::{
    PyroscopeCollector, PyroscopeConfig, PyroscopeProfileKind, PyroscopeRuntime,
};
use chronon_formats::collectors::FrameFilters;

const NUMERIC_OPCODE_NAMES: OpcodeNameTable = [None; 256];

fn pyroscope_profile_kind(mode: ProfileMode) -> PyroscopeProfileKind {
    match mode {
        ProfileMode::Cpu => PyroscopeProfileKind::ProcessCpu,
        ProfileMode::Wall | ProfileMode::All => PyroscopeProfileKind::Wall,
        ProfileMode::Gil => PyroscopeProfileKind::Gil,
        ProfileMode::Exception => PyroscopeProfileKind::Exception,
    }
}

pub(crate) fn pyroscope_fallback_service_name(pid: i32) -> String {
    chronon::process_name(pid).unwrap_or_else(|| format!("pid-{pid}"))
}

fn resolve_pyroscope_environment_labels(
    mut options: crate::pyroscope::PyroscopeOptions,
    pid: i32,
) -> Result<crate::pyroscope::PyroscopeOptions, String> {
    let selectors = std::mem::take(&mut options.labels_from_env);
    let variables = selectors
        .iter()
        .map(|(_, variable)| variable.as_str())
        .collect::<Vec<_>>();
    let values = chronon_process::environment_variables(pid, &variables).map_err(|err| {
        format!("Failed to read target environment variables from process {pid}: {err}")
    })?;
    for ((label, variable), value) in selectors.into_iter().zip(values) {
        let value = value.map_err(|err| {
            format!("Failed to read environment variable `{variable}` from process {pid}: {err}")
        })?;
        let Some(value) = value else {
            return Err(format!(
                "Target process {pid} does not define environment variable `{variable}` requested by --pyroscope-label-from-env"
            ));
        };
        options.labels.push((label, value));
    }
    Ok(options)
}

pub struct CollectorContext<'a> {
    pub formats: &'a [OutputFormat],
    pub pid: i32,
    pub output: &'a str,
    pub python_version: PythonVersion,
    pub start_timestamp_us: u64,
    pub sample_interval_us: Option<NonZeroU64>,
}

#[derive(Clone, Debug, Default)]
pub struct ReplayOptions {
    pub filter_python_runtime: bool,
    pub gecko_skip_idle: bool,
    pub full_filenames: bool,
    pub hide_importlib: bool,
    pub binary_compression: bool,
}

pub(crate) struct OpcodeLabelPlan {
    pub labels: Option<OpcodeLabels>,
    pub warning: Option<String>,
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
    filter_python_runtime: bool,
    hide_importlib: bool,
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
                    let collector = self
                        .with_filter_python_runtime(filters.python_runtime)
                        .with_hide_importlib(filters.importlib);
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
    format: OutputFormat,
    mut p: FormatCollectorParams,
) -> io::Result<Box<dyn Collector>> {
    let filters = FrameFilters {
        python_runtime: p.filter_python_runtime,
        importlib: p.hide_importlib,
    };
    // Labels are owned and only one arm runs, so take them once here.
    let labels = p.opcode_labels.take();

    match format {
        OutputFormat::Flamegraph => Ok(Box::new(
            FlamegraphCollector::new(p.pid)
                .shared(filters, labels)
                .with_full_filenames(p.full_filenames),
        )),
        OutputFormat::Gecko => Ok(Box::new(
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
            .shared(filters, labels),
        )),
        OutputFormat::Speedscope => Ok(Box::new(
            SpeedscopeCollector::new(p.output, p.start_timestamp_us, p.sample_interval_us)
                .map_err(|error| collector_io_error("Speedscope", error))?
                .shared(filters, labels)
                .with_full_filenames(p.full_filenames),
        )),
        OutputFormat::Chrometrace => Ok(Box::new(
            ChrometraceCollector::new(p.output, p.start_timestamp_us, p.sample_interval_us)
                .map_err(|error| collector_io_error("Chrome trace", error))?
                .shared(filters, labels)
                .with_full_filenames(p.full_filenames),
        )),
        OutputFormat::Stackcollapse => Ok(Box::new(
            StackCollapseCollector::new()
                .shared(filters, labels)
                .with_full_filenames(p.full_filenames),
        )),
        OutputFormat::Pyroscope => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "pyroscope format is handled by the run collector builder",
        )),
        OutputFormat::Binary => Err(io::Error::new(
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
    filter_python_runtime: bool,
    hide_importlib: bool,
}

fn build_binary_collector(p: BinaryCollectorParams<'_>) -> io::Result<Box<dyn Collector>> {
    let collector = BinaryCollector::new(
        p.output,
        p.python_version.as_tuple(),
        p.start_timestamp_us,
        p.sample_interval_us,
        p.compression,
    )
    .map_err(|error| collector_io_error("binary", error))?
    .with_filter_python_runtime(p.filter_python_runtime)
    .with_hide_importlib(p.hide_importlib);
    Ok(Box::new(collector))
}

pub fn build_run_collector(
    ctx: &CollectorContext,
    opts: &RunOptions,
    opcode_labels: Option<OpcodeLabels>,
) -> io::Result<Box<dyn Collector>> {
    let filter_runtime = opts.capture.filters_python_runtime();
    let hide_importlib = opts.capture.hide_importlib();
    let mut collectors = Vec::with_capacity(ctx.formats.len());

    for &format in ctx.formats {
        let collector: Box<dyn Collector> = match format {
            OutputFormat::Binary => build_binary_collector(BinaryCollectorParams {
                output: ctx.output,
                python_version: ctx.python_version,
                start_timestamp_us: ctx.start_timestamp_us,
                sample_interval_us: ctx.sample_interval_us,
                compression: opts.binary_compression,
                filter_python_runtime: filter_runtime,
                hide_importlib,
            })?,
            OutputFormat::Pyroscope => {
                let options = resolve_pyroscope_environment_labels(opts.pyroscope.clone(), ctx.pid)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
                let config = PyroscopeConfig::new(
                    options,
                    pyroscope_fallback_service_name(ctx.pid),
                    pyroscope_profile_kind(opts.capture.mode()),
                    (!opts.capture.native_only())
                        .then(|| PyroscopeRuntime::python(ctx.python_version.to_string())),
                )
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
                let c = PyroscopeCollector::new(
                    config,
                    ctx.sample_interval_us.map_or(0, NonZeroU64::get),
                    FrameFilters {
                        python_runtime: filter_runtime,
                        importlib: hide_importlib,
                    },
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
                    filter_python_runtime: filter_runtime,
                    hide_importlib,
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

pub fn build_replay_collector_with_options(
    format: OutputFormat,
    output: &str,
    start_timestamp_us: u64,
    sample_interval_us: Option<NonZeroU64>,
    python_version: PythonVersion,
    opcode_labels: Option<OpcodeLabels>,
    options: &ReplayOptions,
) -> io::Result<Box<dyn Collector>> {
    const REPLAY_PID: i32 = 0;

    match format {
        OutputFormat::Binary => build_binary_collector(BinaryCollectorParams {
            output,
            python_version,
            start_timestamp_us,
            sample_interval_us,
            compression: options.binary_compression,
            filter_python_runtime: options.filter_python_runtime,
            hide_importlib: options.hide_importlib,
        }),
        format => build_format_collector(
            format,
            FormatCollectorParams {
                pid: REPLAY_PID,
                output,
                start_timestamp_us,
                sample_interval_us,
                filter_python_runtime: options.filter_python_runtime,
                hide_importlib: options.hide_importlib,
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
    use chronon::types::{FrameInfo, FrameList, LocationInfo};

    fn python_frame(func: &str, opcode: u8) -> FrameInfo {
        FrameInfo::new(
            "test.py",
            LocationInfo {
                lineno: 1,
                end_lineno: 1,
                column: 0,
                end_column: 0,
            },
            func,
            Some(opcode),
            false,
        )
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

        let labels = plan.labels.expect("opcode labels should still be created");
        let frames = FrameList::owned(vec![python_frame("target", 250)]);
        let names: Vec<_> = labels
            .expand_stack(frames.iter_all())
            .map(|frame| frame.func_name().to_string())
            .collect();

        assert_eq!(names, vec!["opcode:250", "target"]);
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

//! Collector construction for live profiling and replay.
//!
//! Centralizes output-format selection so `run` and `replay` build collectors
//! with the same opcode-label and runtime-frame-filter behavior.

use chronon_formats::collectors::{
    BinaryCollector, ChrometraceCollector, Collector, FlamegraphCollector, GeckoCollector,
    GeckoOptions, OpcodeLabels, OpcodeNameTable, SpeedscopeCollector, StackCollapseCollector,
};

use super::opcode_names;
use crate::cli::commands::run::RunOptions;
use crate::cli::{OutputFormat, PythonVersion};

const NUMERIC_OPCODE_NAMES: OpcodeNameTable = [None; 256];

pub struct CollectorContext<'a> {
    pub format: OutputFormat,
    pub pid: i32,
    pub output: &'a str,
    pub python_version: PythonVersion,
    pub start_timestamp_us: u64,
    pub sample_interval_us: u64,
}

#[derive(Clone, Debug, Default)]
pub struct ReplayOptions {
    pub filter_python_runtime: bool,
    pub gecko_skip_idle: bool,
    pub full_filenames: bool,
    pub hide_importlib: bool,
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

pub fn build_run_collector(
    ctx: &CollectorContext,
    opts: &RunOptions,
    opcode_labels: Option<OpcodeLabels>,
) -> Result<Box<dyn Collector>, String> {
    let filter_runtime = !opts.capture.show_python_runtime && opts.capture.native;

    let hide_importlib = opts.hide_importlib;

    match ctx.format {
        OutputFormat::Flamegraph => {
            let mut c = FlamegraphCollector::new(ctx.pid)
                .with_filter_python_runtime(filter_runtime)
                .with_hide_importlib(hide_importlib)
                .with_full_filenames(opts.full_filenames);
            if let Some(l) = opcode_labels {
                c = c.with_opcode_names(l);
            }
            Ok(Box::new(c))
        }
        OutputFormat::Binary => {
            let c = BinaryCollector::new(
                ctx.output,
                ctx.python_version.as_tuple(),
                ctx.start_timestamp_us,
                ctx.sample_interval_us,
                opts.binary_compression,
            )
            .map_err(|e| format!("Failed to create binary collector: {e}"))?
            .with_filter_python_runtime(filter_runtime)
            .with_hide_importlib(hide_importlib);
            Ok(Box::new(c))
        }
        OutputFormat::Gecko => {
            let mut c = GeckoCollector::with_options(
                ctx.output,
                ctx.start_timestamp_us,
                ctx.sample_interval_us,
                GeckoOptions {
                    skip_idle: opts.gecko_skip_idle,
                    full_filenames: opts.full_filenames,
                },
            )
            .map_err(|e| format!("Failed to create gecko collector: {e}"))?
            .with_filter_python_runtime(filter_runtime)
            .with_hide_importlib(hide_importlib);
            if let Some(l) = opcode_labels {
                c = c.with_opcode_names(l);
            }
            Ok(Box::new(c))
        }
        OutputFormat::Speedscope => {
            let mut c = SpeedscopeCollector::new(
                ctx.output,
                ctx.start_timestamp_us,
                ctx.sample_interval_us,
            )
            .map_err(|e| format!("Failed to create speedscope collector: {e}"))?
            .with_filter_python_runtime(filter_runtime)
            .with_hide_importlib(hide_importlib)
            .with_full_filenames(opts.full_filenames);
            if let Some(l) = opcode_labels {
                c = c.with_opcode_names(l);
            }
            Ok(Box::new(c))
        }
        OutputFormat::Chrometrace => {
            let mut c = ChrometraceCollector::new(
                ctx.output,
                ctx.start_timestamp_us,
                ctx.sample_interval_us,
            )
            .map_err(|e| format!("Failed to create chrometrace collector: {e}"))?
            .with_filter_python_runtime(filter_runtime)
            .with_hide_importlib(hide_importlib)
            .with_full_filenames(opts.full_filenames);
            if let Some(l) = opcode_labels {
                c = c.with_opcode_names(l);
            }
            Ok(Box::new(c))
        }
        OutputFormat::Stackcollapse => {
            let mut c = StackCollapseCollector::new()
                .with_filter_python_runtime(filter_runtime)
                .with_hide_importlib(hide_importlib)
                .with_full_filenames(opts.full_filenames);
            if let Some(l) = opcode_labels {
                c = c.with_opcode_names(l);
            }
            Ok(Box::new(c))
        }
    }
}

pub fn build_replay_collector_with_options(
    format: OutputFormat,
    output: &str,
    start_timestamp_us: u64,
    sample_interval_us: u64,
    opcode_labels: Option<OpcodeLabels>,
    options: &ReplayOptions,
) -> Result<Box<dyn Collector>, String> {
    const REPLAY_PID: i32 = 0;

    match format {
        OutputFormat::Flamegraph => {
            let mut c = FlamegraphCollector::new(REPLAY_PID)
                .with_filter_python_runtime(options.filter_python_runtime)
                .with_hide_importlib(options.hide_importlib)
                .with_full_filenames(options.full_filenames);
            if let Some(l) = opcode_labels {
                c = c.with_opcode_names(l);
            }
            Ok(Box::new(c))
        }
        OutputFormat::Gecko => {
            let mut c = GeckoCollector::with_options(
                output,
                start_timestamp_us,
                sample_interval_us,
                GeckoOptions {
                    skip_idle: options.gecko_skip_idle,
                    full_filenames: options.full_filenames,
                },
            )
            .map_err(|e| format!("Failed to create gecko collector: {e}"))?
            .with_filter_python_runtime(options.filter_python_runtime)
            .with_hide_importlib(options.hide_importlib);
            if let Some(l) = opcode_labels {
                c = c.with_opcode_names(l);
            }
            Ok(Box::new(c))
        }
        OutputFormat::Speedscope => {
            let mut c = SpeedscopeCollector::new(output, start_timestamp_us, sample_interval_us)
                .map_err(|e| format!("Failed to create speedscope collector: {e}"))?
                .with_filter_python_runtime(options.filter_python_runtime)
                .with_hide_importlib(options.hide_importlib)
                .with_full_filenames(options.full_filenames);
            if let Some(l) = opcode_labels {
                c = c.with_opcode_names(l);
            }
            Ok(Box::new(c))
        }
        OutputFormat::Chrometrace => {
            let mut c = ChrometraceCollector::new(output, start_timestamp_us, sample_interval_us)
                .map_err(|e| format!("Failed to create chrometrace collector: {e}"))?
                .with_filter_python_runtime(options.filter_python_runtime)
                .with_hide_importlib(options.hide_importlib)
                .with_full_filenames(options.full_filenames);
            if let Some(l) = opcode_labels {
                c = c.with_opcode_names(l);
            }
            Ok(Box::new(c))
        }
        OutputFormat::Stackcollapse => {
            let mut c = StackCollapseCollector::new()
                .with_filter_python_runtime(options.filter_python_runtime)
                .with_hide_importlib(options.hide_importlib)
                .with_full_filenames(options.full_filenames);
            if let Some(l) = opcode_labels {
                c = c.with_opcode_names(l);
            }
            Ok(Box::new(c))
        }
        OutputFormat::Binary => Err("replay does not support --format binary".to_string()),
    }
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
}

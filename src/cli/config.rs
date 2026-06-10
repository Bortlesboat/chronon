//! Post-parse runtime config built from clap arg structs.
//!
//! [`CaptureOptions`] is the consolidated form of every profiling flag that
//! `run`, `dump`, and `benchmark` need; each command builds its own via the
//! `for_*` constructors.

use super::args::{BaseProfileArgs, NativeTuningArgs, PythonAwareArgs, RunCaptureArgs};
use super::enums::{OutputFormat, ProfileMode};

/// Python version with named fields for clarity.
#[derive(Clone, Copy, Debug, Default)]
pub struct PythonVersion {
    pub major: u8,
    pub minor: u8,
    pub micro: u8,
}

impl PythonVersion {
    pub fn as_tuple(self) -> (u8, u8, u8) {
        (self.major, self.minor, self.micro)
    }
}

impl From<(u8, u8, u8)> for PythonVersion {
    fn from((major, minor, micro): (u8, u8, u8)) -> Self {
        Self {
            major,
            minor,
            micro,
        }
    }
}

impl std::fmt::Display for PythonVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.micro)
    }
}

/// Shared capture options reused across CLI commands and subprocess replay.
#[derive(Debug, Clone, Copy)]
pub struct CaptureOptions {
    pub mode: ProfileMode,
    pub native: bool,
    pub native_only: bool,
    pub native_stack_size: Option<usize>,
    pub native_max_frames: Option<usize>,
    pub show_python_runtime: bool,
    pub no_gc: bool,
    pub blocking: bool,
    pub native_all_threads: bool,
    pub opcodes: bool,
    pub cache_frames: bool,
    pub locals_mode: Option<chronon::LocalRenderMode>,
    pub collect_stats: bool,
    pub track_imports: bool,
    pub hide_importlib: bool,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            mode: ProfileMode::Wall,
            native: false,
            native_only: false,
            native_stack_size: None,
            native_max_frames: None,
            show_python_runtime: false,
            no_gc: false,
            blocking: false,
            native_all_threads: false,
            opcodes: false,
            cache_frames: true,
            locals_mode: None,
            collect_stats: false,
            track_imports: true,
            hide_importlib: true,
        }
    }
}

impl CaptureOptions {
    #[must_use]
    pub(crate) fn native_enabled(self) -> bool {
        self.native || self.native_only
    }

    #[must_use]
    pub(crate) fn filters_python_runtime(self) -> bool {
        self.native && !self.show_python_runtime
    }

    #[must_use]
    pub(crate) fn for_run(mode: ProfileMode, args: RunCaptureArgs, collect_stats: bool) -> Self {
        Self {
            mode,
            native: args.base.native,
            native_only: args.python.native_only,
            native_stack_size: args.tuning.native_stack_size,
            native_max_frames: args.tuning.native_max_frames,
            show_python_runtime: args.python.show_python_runtime,
            no_gc: args.python.no_gc,
            blocking: args.base.blocking,
            native_all_threads: args.native_all_threads,
            opcodes: args.opcodes,
            cache_frames: !args.python.no_cache,
            locals_mode: None,
            collect_stats,
            // Tracking and hiding move together: synthetics replace the
            // bootstrap tower (rather than sit on top of it), and
            // --show-importlib opts out of both at once for a raw view.
            track_imports: !args.python.show_importlib,
            hide_importlib: !args.python.show_importlib,
        }
    }

    #[must_use]
    pub(crate) fn for_dump(
        base: BaseProfileArgs,
        python: PythonAwareArgs,
        tuning: NativeTuningArgs,
        native_all_threads: bool,
        locals_mode: Option<chronon::LocalRenderMode>,
        opcodes: bool,
    ) -> Self {
        Self {
            mode: ProfileMode::All,
            native: base.native,
            native_only: python.native_only,
            native_stack_size: tuning.native_stack_size,
            native_max_frames: tuning.native_max_frames,
            show_python_runtime: python.show_python_runtime,
            no_gc: python.no_gc,
            blocking: base.blocking,
            native_all_threads,
            opcodes,
            cache_frames: !python.no_cache,
            locals_mode,
            collect_stats: false,
            track_imports: !python.show_importlib,
            hide_importlib: !python.show_importlib,
        }
    }

    #[must_use]
    pub(crate) fn for_benchmark(
        base: BaseProfileArgs,
        cache_frames: bool,
        collect_stats: bool,
    ) -> Self {
        Self {
            mode: ProfileMode::Wall,
            native: base.native,
            blocking: base.blocking,
            cache_frames,
            collect_stats,
            // Benchmark measures raw sampling throughput — keep the
            // unwinder lean and skip the import-tracking machinery even
            // though the run/dump defaults turn it on.
            track_imports: false,
            hide_importlib: false,
            ..Self::default()
        }
    }

    #[must_use]
    pub(crate) fn to_profiling_mode(self) -> chronon::ProfilingMode {
        self.mode.to_profiling_mode()
    }

    #[must_use]
    pub(crate) fn thread_selection(self) -> chronon::ThreadSelection {
        self.mode.thread_selection()
    }

    #[must_use]
    pub(crate) fn profiling_mode_for_output(self, format: OutputFormat) -> chronon::ProfilingMode {
        match format {
            OutputFormat::Gecko => chronon::ProfilingMode::All,
            _ => self.to_profiling_mode(),
        }
    }

    #[must_use]
    pub(crate) fn to_unwinder_config(
        self,
        mode: chronon::ProfilingMode,
    ) -> chronon::UnwinderConfig {
        use chronon::{DebugConfig, NativeUnwindConfig, ProfilingConfig, PythonUnwindConfig};

        let mut native = NativeUnwindConfig {
            enabled: self.native_enabled(),
            hide_python_runtime: self.filters_python_runtime(),
            include_native_threads: self.native_all_threads,
            ..Default::default()
        };
        if let Some(stack_size) = self.native_stack_size {
            native.stack_size = stack_size;
        }
        if let Some(max_frames) = self.native_max_frames {
            native.max_frames = max_frames;
        }

        chronon::UnwinderConfig {
            profiling: ProfilingConfig {
                mode,
                blocking: self.blocking,
                skip_non_matching_threads: !matches!(mode, chronon::ProfilingMode::All),
                ..Default::default()
            },
            native,
            python: PythonUnwindConfig {
                gc: !self.no_gc,
                opcodes: self.opcodes,
                cache_frames: self.cache_frames,
                locals: self.locals_mode.is_some(),
                track_imports: self.track_imports,
                locals_mode: self.locals_mode.unwrap_or_default(),
            },
            debug: DebugConfig {
                collect_stats: self.collect_stats,
                ..Default::default()
            },
        }
    }

    pub(crate) fn validate_native_only(self) -> Result<(), String> {
        if self.native_only && self.mode.requires_python() {
            return Err(format!(
                "--native-only cannot be used with --mode {}. \
                 GIL and exception modes require a Python process.",
                self.mode.name()
            ));
        }
        Ok(())
    }

    pub(crate) fn append_run_flags(self, cmd: &mut std::process::Command) {
        cmd.arg("--mode").arg(self.mode.name());

        if self.native_only {
            cmd.arg("--native-only");
        } else if self.native {
            cmd.arg("--native");
        }

        if self.native_all_threads {
            cmd.arg("--native-all-threads");
        }
        if self.show_python_runtime {
            cmd.arg("--show-python-runtime");
        }
        if self.no_gc {
            cmd.arg("--no-gc");
        }
        if !self.cache_frames {
            cmd.arg("--no-cache");
        }
        if self.blocking {
            cmd.arg("--blocking");
        }
        if let Some(stack_size) = self.native_stack_size {
            cmd.arg("--native-stack-size").arg(stack_size.to_string());
        }
        if let Some(max_frames) = self.native_max_frames {
            cmd.arg("--native-max-frames").arg(max_frames.to_string());
        }
        if self.opcodes {
            cmd.arg("--opcodes");
        }
        // Tracking and hiding move together on the run/dump side; one
        // --show-importlib flag opts out of both for a raw bootstrap view.
        if !self.track_imports {
            cmd.arg("--show-importlib");
        }
    }
}

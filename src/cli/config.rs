//! Post-parse runtime config built from clap arg structs.
//!
//! [`CaptureOptions`] is the consolidated form of every profiling flag that
//! `run`, `dump`, and `benchmark` need; each command builds its own via the
//! `for_*` constructors.

use super::args::{BaseProfileArgs, NativeTuningArgs, PythonAwareArgs, RunCaptureArgs};
use super::enums::{OutputFormat, ProfileMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "--native-only cannot be used with --mode {}. GIL and exception modes require a Python process.",
    .mode.name()
)]
pub(crate) struct NativeOnlyModeError {
    mode: ProfileMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "`--mode {}` retains only on-CPU threads, but syscall inspection describes blocked off-CPU threads",
    mode.name()
)]
pub(crate) struct SyscallModeError {
    mode: ProfileMode,
}

/// Python version with named fields for clarity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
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

impl TryFrom<(u32, u32, u32)> for PythonVersion {
    type Error = chronon::Error;

    fn try_from((major, minor, micro): (u32, u32, u32)) -> Result<Self, Self::Error> {
        Ok(Self {
            major: u8::try_from(major).map_err(|_| {
                chronon::Error::PythonVersionComponentOutOfRange {
                    component: "major",
                    value: major,
                }
            })?,
            minor: u8::try_from(minor).map_err(|_| {
                chronon::Error::PythonVersionComponentOutOfRange {
                    component: "minor",
                    value: minor,
                }
            })?,
            micro: u8::try_from(micro).map_err(|_| {
                chronon::Error::PythonVersionComponentOutOfRange {
                    component: "micro",
                    value: micro,
                }
            })?,
        })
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
    native_only: bool,
    native_stack_size: Option<chronon::NativeStackSize>,
    native_max_frames: Option<std::num::NonZeroUsize>,
    syscalls: bool,
    unwinder: chronon::UnwinderConfig,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        let mut unwinder = chronon::UnwinderConfig::default();
        unwinder.profiling.mode = chronon::ProfilingMode::Wall;
        unwinder.profiling.skip_non_matching_threads = true;
        unwinder.python.gc = true;
        unwinder.python.cache_frames = true;
        unwinder.python.track_imports = true;
        Self {
            native_only: false,
            native_stack_size: None,
            native_max_frames: None,
            syscalls: false,
            unwinder,
        }
    }
}

impl CaptureOptions {
    #[must_use]
    pub(crate) fn native_enabled(self) -> bool {
        self.unwinder.native.enabled
    }

    #[must_use]
    pub(crate) fn native(self) -> bool {
        self.unwinder.native.enabled && !self.native_only
    }

    #[must_use]
    pub(crate) fn native_only(self) -> bool {
        self.native_only
    }

    #[cfg(test)]
    pub(crate) fn enable_native(&mut self) {
        self.native_only = false;
        self.unwinder.native.enabled = true;
        self.unwinder.native.hide_python_runtime = true;
    }

    #[cfg(test)]
    pub(crate) fn unwinder_mut(&mut self) -> &mut chronon::UnwinderConfig {
        &mut self.unwinder
    }

    #[cfg(test)]
    pub(crate) fn set_native_stack_size(&mut self, value: usize) {
        let Ok(value) = chronon::NativeStackSize::try_from(value) else {
            panic!("test native stack size must be valid");
        };
        self.native_stack_size = Some(value);
    }

    #[cfg(test)]
    pub(crate) fn set_native_max_frames(&mut self, value: usize) {
        let Some(value) = std::num::NonZeroUsize::new(value) else {
            panic!("test native max frames must be nonzero");
        };
        self.native_max_frames = Some(value);
    }

    pub(crate) fn enable_native_only(&mut self) {
        self.native_only = true;
        self.unwinder.native.enabled = true;
        self.unwinder.native.hide_python_runtime = false;
    }

    #[must_use]
    pub(crate) fn mode(self) -> ProfileMode {
        self.unwinder.profiling.mode.into()
    }

    pub(crate) fn set_mode(&mut self, mode: ProfileMode) {
        self.unwinder.profiling.mode = mode.to_profiling_mode();
        self.unwinder.profiling.skip_non_matching_threads =
            !matches!(self.unwinder.profiling.mode, chronon::ProfilingMode::All);
    }

    #[must_use]
    pub(crate) fn native_stack_size(self) -> Option<chronon::NativeStackSize> {
        self.native_stack_size
    }

    #[must_use]
    pub(crate) fn native_max_frames(self) -> Option<std::num::NonZeroUsize> {
        self.native_max_frames
    }

    #[must_use]
    pub(crate) fn show_python_runtime(self) -> bool {
        self.native() && !self.unwinder.native.hide_python_runtime
    }

    #[must_use]
    pub(crate) fn no_gc(self) -> bool {
        !self.unwinder.python.gc
    }

    #[must_use]
    pub(crate) fn blocking(self) -> bool {
        self.unwinder.profiling.blocking
    }

    #[must_use]
    pub(crate) fn native_all_threads(self) -> bool {
        self.unwinder.native.include_native_threads
    }

    #[must_use]
    pub(crate) fn opcodes(self) -> bool {
        self.unwinder.python.opcodes
    }

    #[must_use]
    pub(crate) fn syscalls(self) -> bool {
        self.syscalls
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn enable_syscalls(&mut self) {
        self.syscalls = true;
    }

    #[must_use]
    pub(crate) fn cache_frames(self) -> bool {
        self.unwinder.python.cache_frames
    }

    #[must_use]
    pub(crate) fn locals_mode(self) -> Option<chronon::LocalRenderMode> {
        self.unwinder.python.locals
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn collect_stats(self) -> bool {
        self.unwinder.debug.collect_stats
    }

    #[must_use]
    pub(crate) fn track_imports(self) -> bool {
        self.unwinder.python.track_imports
    }

    #[must_use]
    pub(crate) fn hide_importlib(self) -> bool {
        self.unwinder.python.track_imports
    }

    #[must_use]
    pub(crate) fn filters_python_runtime(self) -> bool {
        self.unwinder.native.hide_python_runtime
    }

    #[must_use]
    pub(crate) fn for_run(mode: ProfileMode, args: RunCaptureArgs, collect_stats: bool) -> Self {
        let native_enabled = args.base.native || args.python.native_only;
        let native = chronon::NativeUnwindConfig {
            enabled: native_enabled,
            hide_python_runtime: args.base.native && !args.python.show_python_runtime,
            include_native_threads: args.native_all_threads,
            ..Default::default()
        };

        Self {
            native_only: args.python.native_only,
            native_stack_size: args.tuning.native_stack_size,
            native_max_frames: args.tuning.native_max_frames,
            syscalls: args.syscalls,
            unwinder: chronon::UnwinderConfig {
                profiling: chronon::ProfilingConfig {
                    mode: mode.to_profiling_mode(),
                    blocking: args.base.blocking,
                    skip_non_matching_threads: !matches!(mode, ProfileMode::All),
                    ..Default::default()
                },
                native,
                python: chronon::PythonUnwindConfig {
                    gc: !args.python.no_gc,
                    opcodes: args.opcodes,
                    cache_frames: !args.python.no_cache,
                    // Tracking and hiding move together: synthetics replace the
                    // bootstrap tower (rather than sit on top of it), and
                    // --show-importlib opts out of both at once for a raw view.
                    track_imports: !args.python.show_importlib,
                    ..Default::default()
                },
                debug: chronon::DebugConfig { collect_stats },
            },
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
        let mut capture = Self::for_run(
            ProfileMode::All,
            RunCaptureArgs {
                base,
                python,
                tuning,
                native_all_threads,
                opcodes,
                syscalls: false,
            },
            false,
        );
        capture.unwinder.python.locals = locals_mode;
        capture
    }

    #[must_use]
    pub(crate) fn for_benchmark(
        base: BaseProfileArgs,
        cache_frames: bool,
        collect_stats: bool,
    ) -> Self {
        let mut capture = Self::default();
        capture.unwinder.native.enabled = base.native;
        capture.unwinder.native.hide_python_runtime = base.native;
        capture.unwinder.profiling.blocking = base.blocking;
        capture.unwinder.python.cache_frames = cache_frames;
        // Benchmark measures raw sampling throughput, so skip import tracking
        // even though run and dump enable it by default.
        capture.unwinder.python.track_imports = false;
        capture.unwinder.debug.collect_stats = collect_stats;
        capture
    }

    #[must_use]
    pub(crate) fn to_profiling_mode(self) -> chronon::ProfilingMode {
        self.unwinder.profiling.mode
    }

    #[must_use]
    pub(crate) fn thread_selection(self) -> chronon::ThreadSelection {
        self.mode().thread_selection()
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
        let mut unwinder = self.unwinder;
        unwinder.profiling.mode = mode;
        unwinder.profiling.skip_non_matching_threads = !matches!(mode, chronon::ProfilingMode::All);
        if let Some(stack_size) = self.native_stack_size {
            unwinder.native.stack_size = stack_size;
        }
        if let Some(max_frames) = self.native_max_frames {
            unwinder.native.max_frames = max_frames;
        }
        unwinder
    }

    pub(crate) fn validate_native_only(self) -> Result<(), NativeOnlyModeError> {
        if self.native_only() && self.mode().requires_python() {
            return Err(NativeOnlyModeError { mode: self.mode() });
        }
        Ok(())
    }

    pub(crate) fn validate_syscall_mode(self) -> Result<(), SyscallModeError> {
        if self.syscalls() && matches!(self.mode(), ProfileMode::Cpu) {
            return Err(SyscallModeError { mode: self.mode() });
        }
        Ok(())
    }

    pub(crate) fn append_run_flags(self, cmd: &mut std::process::Command) {
        cmd.arg("--mode").arg(self.mode().name());

        if self.native_only() {
            cmd.arg("--native-only");
        } else if self.native() {
            cmd.arg("--native");
        }

        if self.native_all_threads() {
            cmd.arg("--native-all-threads");
        }
        if self.show_python_runtime() {
            cmd.arg("--show-python-runtime");
        }
        if self.no_gc() {
            cmd.arg("--no-gc");
        }
        if !self.cache_frames() {
            cmd.arg("--no-cache");
        }
        if self.blocking() {
            cmd.arg("--blocking");
        }
        if let Some(stack_size) = self.native_stack_size() {
            cmd.arg("--native-stack-size")
                .arg(stack_size.get().to_string());
        }
        if let Some(max_frames) = self.native_max_frames() {
            cmd.arg("--native-max-frames").arg(max_frames.to_string());
        }
        if self.opcodes() {
            cmd.arg("--opcodes");
        }
        #[cfg(target_os = "linux")]
        if self.syscalls() {
            cmd.arg("--syscalls");
        }
        // Tracking and hiding move together on the run/dump side; one
        // --show-importlib flag opts out of both for a raw bootstrap view.
        if !self.track_imports() {
            cmd.arg("--show-importlib");
        }
    }
}

//! Post-parse runtime config built from clap arg structs.
//!
//! [`CaptureOptions`] is the consolidated form of every profiling flag that
//! `run`, `dump`, and `benchmark` need; each command builds its own via the
//! `for_*` constructors.

use super::args::{BaseProfileArgs, NativeTuningArgs, PythonAwareArgs, RunCaptureArgs};
use super::enums::{OutputFormat, ProfileMode};
#[cfg(target_os = "linux")]
use super::output::{fatal_with, CliDiagnostic};

#[cfg(target_os = "linux")]
pub(crate) const MEMORY_READER_ENV: &str = "CHRONON_MEMORY_READER";

#[cfg(target_os = "linux")]
fn memory_reader_from_env() -> chronon::LinuxMemoryReader {
    let invalid = |cause: String| {
        fatal_with(
            CliDiagnostic::error(format!("{MEMORY_READER_ENV} has an invalid value."))
                .cause(cause)
                .fix(format!(
                    "Unset {MEMORY_READER_ENV} or pick a listed reader."
                )),
        )
    };
    match std::env::var(MEMORY_READER_ENV) {
        Ok(value) => value
            .parse()
            .unwrap_or_else(|error: chronon::UnknownMemoryReader| invalid(error.to_string())),
        Err(std::env::VarError::NotPresent) => chronon::LinuxMemoryReader::default(),
        Err(std::env::VarError::NotUnicode(_)) => invalid("The value is not valid UTF-8.".into()),
    }
}

pub(crate) fn attach_options_from_env() -> chronon_process::ProcessAttachOptions {
    let options = chronon_process::ProcessAttachOptions::default();
    #[cfg(target_os = "linux")]
    let options = options.with_memory_reader(memory_reader_from_env());
    options
}

fn unwinder_config_from_env() -> chronon::UnwinderConfig {
    chronon::UnwinderConfig {
        attach: attach_options_from_env(),
        ..Default::default()
    }
}

const fn skip_non_matching_threads(mode: chronon::ProfilingMode) -> bool {
    !matches!(
        mode,
        chronon::ProfilingMode::Wall | chronon::ProfilingMode::All
    )
}

#[derive(Debug, thiserror::Error)]
#[error(
    "--native-only cannot be used with --mode {}. GIL and exception modes require a Python process.",
    .mode.name()
)]
pub(super) struct NativeOnlyModeError {
    mode: ProfileMode,
}

#[derive(Debug, thiserror::Error)]
#[error(
    "`--mode {}` retains only on-CPU threads, but syscall inspection describes blocked off-CPU threads",
    mode.name()
)]
pub(crate) struct SyscallModeError {
    mode: ProfileMode,
}

/// Python version with named fields for clarity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct PythonVersion {
    pub(super) major: u8,
    pub(super) minor: u8,
    pub(super) micro: u8,
}

impl PythonVersion {
    pub(super) fn as_tuple(self) -> (u8, u8, u8) {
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
#[derive(Clone, Copy)]
pub(crate) struct CaptureOptions {
    native_only: bool,
    explicit_native_tuning: ExplicitNativeTuning,
    syscalls: bool,
    perf: bool,
    kernel: bool,
    unwinder: chronon::UnwinderConfig,
}

#[derive(Clone, Copy, Default)]
struct ExplicitNativeTuning {
    stack_size: bool,
    max_frames: bool,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        let mut unwinder = unwinder_config_from_env();
        unwinder.python.gc = true;
        unwinder.python.frame_cache = Some(chronon::FrameCacheConfig::default());
        unwinder.python.track_imports = true;
        Self {
            native_only: false,
            explicit_native_tuning: ExplicitNativeTuning::default(),
            syscalls: false,
            perf: false,
            kernel: true,
            unwinder,
        }
    }
}

impl CaptureOptions {
    #[must_use]
    pub(super) fn native_enabled(self) -> bool {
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

    #[must_use]
    pub(crate) fn perf(self) -> bool {
        self.perf
    }

    #[must_use]
    #[cfg(target_os = "linux")]
    pub(crate) fn kernel(self) -> bool {
        self.kernel
    }

    #[cfg(test)]
    pub(super) fn enable_native(&mut self) {
        self.native_only = false;
        self.unwinder.native.enabled = true;
        self.unwinder.native.hide_python_runtime = true;
    }

    #[cfg(test)]
    pub(super) fn enable_perf(&mut self, kernel: bool) {
        self.perf = true;
        self.kernel = kernel;
        self.unwinder.native.hide_python_runtime = true;
    }

    #[cfg(test)]
    pub(super) fn unwinder_mut(&mut self) -> &mut chronon::UnwinderConfig {
        &mut self.unwinder
    }

    #[cfg(test)]
    pub(crate) fn set_native_stack_size(&mut self, value: usize) {
        let Ok(value) = chronon::NativeStackSize::try_from(value) else {
            panic!("test native stack size must be valid");
        };
        self.unwinder.native.stack_size = value;
        self.explicit_native_tuning.stack_size = true;
    }

    #[cfg(test)]
    pub(crate) fn set_native_max_frames(&mut self, value: usize) {
        let Some(value) = std::num::NonZeroUsize::new(value) else {
            panic!("test native max frames must be nonzero");
        };
        self.unwinder.native.max_frames = value;
        self.explicit_native_tuning.max_frames = true;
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
            skip_non_matching_threads(self.unwinder.profiling.mode);
    }

    #[must_use]
    pub(crate) fn native_stack_size(self) -> Option<chronon::NativeStackSize> {
        self.explicit_native_tuning
            .stack_size
            .then_some(self.unwinder.native.stack_size)
    }

    #[must_use]
    pub(crate) fn native_max_frames(self) -> Option<std::num::NonZeroUsize> {
        self.explicit_native_tuning
            .max_frames
            .then_some(self.unwinder.native.max_frames)
    }

    #[must_use]
    pub(super) fn show_python_runtime(self) -> bool {
        (self.native() || self.perf) && !self.unwinder.native.hide_python_runtime
    }

    #[must_use]
    pub(super) fn no_gc(self) -> bool {
        !self.unwinder.python.gc
    }

    #[must_use]
    pub(super) fn blocking(self) -> bool {
        self.unwinder.profiling.blocking
    }

    #[cfg(target_os = "linux")]
    #[must_use]
    pub(crate) fn memory_reader(self) -> chronon::LinuxMemoryReader {
        self.unwinder.attach.memory_reader()
    }

    #[must_use]
    pub(crate) fn attach_options(self) -> chronon_process::ProcessAttachOptions {
        self.unwinder.attach
    }

    #[must_use]
    pub(super) fn native_all_threads(self) -> bool {
        self.unwinder.native.include_native_threads
    }

    #[must_use]
    pub(super) fn opcodes(self) -> bool {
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
        self.unwinder.python.frame_cache.is_some()
    }

    #[must_use]
    pub(crate) fn locals_mode(self) -> Option<chronon::LocalRenderMode> {
        self.unwinder.python.locals
    }

    #[must_use]
    pub(super) fn collect_stats(self) -> bool {
        self.unwinder.collect_stats
    }

    #[must_use]
    pub(super) fn hide_importlib(self) -> bool {
        self.unwinder.python.track_imports
    }

    #[must_use]
    pub(super) fn filters_python_runtime(self) -> bool {
        self.unwinder.native.hide_python_runtime
    }

    #[must_use]
    pub(super) fn for_run(mode: ProfileMode, args: RunCaptureArgs) -> Self {
        let profiling_mode = mode.to_profiling_mode();
        #[cfg(target_os = "linux")]
        let (perf, kernel) = (args.perf, args.kernel.unwrap_or(true));
        #[cfg(not(target_os = "linux"))]
        let (perf, kernel) = (false, true);
        let native_enabled = args.base.native || args.python.native_only;
        let mut native = chronon::NativeUnwindConfig {
            enabled: native_enabled,
            hide_python_runtime: (args.base.native || perf) && !args.python.show_python_runtime,
            include_native_threads: args.native_all_threads,
            ..Default::default()
        };
        let explicit_native_tuning = ExplicitNativeTuning {
            stack_size: args.tuning.native_stack_size.is_some(),
            max_frames: args.tuning.native_max_frames.is_some(),
        };
        if let Some(stack_size) = args.tuning.native_stack_size {
            native.stack_size = stack_size;
        }
        if let Some(max_frames) = args.tuning.native_max_frames {
            native.max_frames = max_frames;
        }

        Self {
            native_only: args.python.native_only,
            explicit_native_tuning,
            syscalls: args.syscalls,
            perf,
            kernel,
            unwinder: chronon::UnwinderConfig {
                profiling: chronon::ProfilingConfig {
                    mode: profiling_mode,
                    blocking: args.base.blocking,
                    capture_syscalls: args.syscalls,
                    skip_non_matching_threads: skip_non_matching_threads(profiling_mode),
                },
                native,
                python: chronon::PythonUnwindConfig {
                    gc: !args.python.no_gc,
                    opcodes: args.opcodes,
                    frame_cache: (!args.python.no_cache).then(chronon::FrameCacheConfig::default),
                    // Tracking and hiding move together: synthetics replace the
                    // bootstrap tower (rather than sit on top of it), and
                    // --show-importlib opts out of both at once for a raw view.
                    track_imports: !args.python.show_importlib,
                    ..Default::default()
                },
                attach: attach_options_from_env(),
                collect_stats: false,
            },
        }
    }

    #[must_use]
    pub(super) fn for_dump(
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
                #[cfg(target_os = "linux")]
                perf: false,
                #[cfg(target_os = "linux")]
                kernel: None,
                opcodes,
                syscalls: false,
            },
        );
        capture.unwinder.python.locals = locals_mode;
        capture
    }

    #[must_use]
    pub(super) fn for_benchmark(
        base: BaseProfileArgs,
        cache_frames: bool,
        collect_stats: bool,
    ) -> Self {
        let mut capture = Self::default();
        capture.unwinder.native.enabled = base.native;
        capture.unwinder.native.hide_python_runtime = base.native;
        capture.unwinder.profiling.blocking = base.blocking;
        capture.unwinder.python.frame_cache = cache_frames.then(chronon::FrameCacheConfig::default);
        // Benchmark measures raw sampling throughput, so skip import tracking
        // even though run and dump enable it by default.
        capture.unwinder.python.track_imports = false;
        capture.unwinder.collect_stats = collect_stats;
        capture
    }

    #[must_use]
    pub(super) fn thread_selection(self) -> chronon::ThreadSelection {
        self.unwinder.profiling.mode.into()
    }

    #[must_use]
    pub(super) fn profiling_mode_for_output(self, format: OutputFormat) -> chronon::ProfilingMode {
        match format {
            OutputFormat::Gecko => chronon::ProfilingMode::All,
            _ => self.unwinder.profiling.mode,
        }
    }

    #[must_use]
    pub(super) fn to_unwinder_config(
        self,
        mode: chronon::ProfilingMode,
    ) -> chronon::UnwinderConfig {
        let mut unwinder = self.unwinder;
        unwinder.profiling.mode = mode;
        unwinder.profiling.skip_non_matching_threads = skip_non_matching_threads(mode);
        unwinder
    }

    pub(super) fn validate_native_only(self) -> Result<(), NativeOnlyModeError> {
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
        if self.perf {
            cmd.arg("--perf");
            if !self.kernel {
                cmd.arg("--kernel").arg("false");
            }
        } else {
            cmd.arg("--mode").arg(self.mode().name());
        }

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
        if !self.hide_importlib() {
            cmd.arg("--show-importlib");
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use chronon::LinuxMemoryReader;

    #[test]
    fn every_reader_parses_from_its_own_name() {
        for reader in LinuxMemoryReader::ALL {
            assert_eq!(reader.name().parse(), Ok(reader));
        }
    }

    #[test]
    fn unknown_reader_names_are_rejected() {
        let error = "pread".parse::<LinuxMemoryReader>().unwrap_err();

        assert_eq!(error.value, "pread");
        assert_eq!(
            error.to_string(),
            "unknown memory reader `pread`, expected one of: process-vm-readv, proc-mem"
        );
    }
}

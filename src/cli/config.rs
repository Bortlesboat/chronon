//! Post-parse runtime config built from clap arg structs.
//!
//! [`CaptureOptions`] is the consolidated form of every profiling flag that
//! `run`, `dump`, and `benchmark` need; each command builds its own via the
//! `for_*` constructors.

use super::args::{BaseProfileArgs, NativeTuningArgs, PythonAwareArgs, RunCaptureArgs};
use super::enums::{OutputFormat, ProfileMode};
#[cfg(target_os = "linux")]
use super::output::{fatal_with, CliDiagnostic};
use crate::profiler::{CaptureEngine, StackMode};

#[cfg(target_os = "linux")]
pub(crate) const MEMORY_READER_ENV: &str = "CHRONON_MEMORY_READER";
#[cfg(target_os = "linux")]
const WITH_GSYM_ENV: &str = "CHRONON_WITH_GSYM";

#[cfg(target_os = "linux")]
fn parse_env_switch(value: &str) -> Option<bool> {
    match value {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn gsym_generation_from_env() -> bool {
    let invalid = |cause: String| {
        fatal_with(
            CliDiagnostic::error(format!("{WITH_GSYM_ENV} has an invalid value."))
                .cause(cause)
                .fix(format!("Unset {WITH_GSYM_ENV} or set it to true or false.")),
        )
    };
    match std::env::var(WITH_GSYM_ENV) {
        Ok(value) => parse_env_switch(&value)
            .unwrap_or_else(|| invalid("Expected true, false, 1, 0, yes, no, on, or off.".into())),
        Err(std::env::VarError::NotPresent) => false,
        Err(std::env::VarError::NotUnicode(_)) => invalid("The value is not valid UTF-8.".into()),
    }
}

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

/// Shared capture options reused across CLI commands and subprocess replay.
#[derive(Clone, Copy)]
pub(crate) struct CaptureOptions {
    engine: CaptureEngine,
    stack_mode: StackMode,
    explicit_native_tuning: ExplicitNativeTuning,
    #[cfg(target_os = "linux")]
    generate_gsym: bool,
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
            engine: CaptureEngine::Direct,
            stack_mode: StackMode::Python,
            explicit_native_tuning: ExplicitNativeTuning::default(),
            #[cfg(target_os = "linux")]
            generate_gsym: false,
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
        self.stack_mode == StackMode::Hybrid
    }

    #[must_use]
    pub(crate) fn native_only(self) -> bool {
        self.stack_mode == StackMode::NativeOnly
    }

    #[must_use]
    pub(crate) fn stack_mode(self) -> StackMode {
        self.stack_mode
    }

    #[must_use]
    pub(crate) fn perf(self) -> bool {
        matches!(self.engine, CaptureEngine::Perf { .. })
    }

    #[must_use]
    #[cfg(target_os = "linux")]
    pub(crate) fn kernel(self) -> bool {
        match self.engine {
            CaptureEngine::Perf { include_kernel } => include_kernel,
            CaptureEngine::Direct => true,
        }
    }

    #[cfg(test)]
    pub(super) fn enable_native(&mut self) {
        self.stack_mode = StackMode::Hybrid;
        self.unwinder.native.enabled = true;
        self.unwinder.native.hide_python_runtime = true;
    }

    #[cfg(test)]
    pub(super) fn enable_perf(&mut self, kernel: bool) {
        self.engine = CaptureEngine::Perf {
            include_kernel: kernel,
        };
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
        self.stack_mode = StackMode::NativeOnly;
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
    pub(crate) fn native_symbols(self) -> chronon::NativeSymbolizationMode {
        self.unwinder.native.symbolization_mode
    }

    #[cfg(target_os = "linux")]
    #[must_use]
    pub(crate) fn generates_gsym(self) -> bool {
        self.generate_gsym
    }

    #[must_use]
    pub(super) fn show_python_runtime(self) -> bool {
        (self.native() || self.perf()) && !self.unwinder.native.hide_python_runtime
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
        self.unwinder.profiling.capture_syscalls
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn enable_syscalls(&mut self) {
        self.unwinder.profiling.capture_syscalls = true;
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
        let engine = if args.perf {
            CaptureEngine::Perf {
                include_kernel: args.kernel.unwrap_or(true),
            }
        } else {
            CaptureEngine::Direct
        };
        #[cfg(not(target_os = "linux"))]
        let engine = CaptureEngine::Direct;
        let native_enabled = args.base.native || args.python.native_only;
        let stack_mode = if args.python.native_only {
            StackMode::NativeOnly
        } else if native_enabled {
            StackMode::Hybrid
        } else {
            StackMode::Python
        };
        let mut native = chronon::NativeUnwindConfig {
            enabled: native_enabled,
            hide_python_runtime: (args.base.native || matches!(engine, CaptureEngine::Perf { .. }))
                && !args.python.show_python_runtime,
            include_native_threads: args.native_all_threads,
            ..Default::default()
        };
        native.symbolization_mode = args.tuning.native_symbols;
        #[cfg(target_os = "linux")]
        if args.tuning.with_gsym {
            native.symbolization_mode = chronon::NativeSymbolizationMode::Full;
        }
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

        #[cfg(target_os = "linux")]
        let generate_gsym = (args.tuning.with_gsym || gsym_generation_from_env())
            && (native_enabled || matches!(engine, CaptureEngine::Perf { .. }))
            && native.symbolization_mode == chronon::NativeSymbolizationMode::Full;

        Self {
            engine,
            stack_mode,
            explicit_native_tuning,
            #[cfg(target_os = "linux")]
            generate_gsym,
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
        let mut capture = Self {
            stack_mode: if base.native {
                StackMode::Hybrid
            } else {
                StackMode::Python
            },
            ..Self::default()
        };
        capture.unwinder.native.enabled = base.native;
        capture.unwinder.native.hide_python_runtime = base.native;
        #[cfg(target_os = "linux")]
        {
            capture.generate_gsym = base.native && gsym_generation_from_env();
        }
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
        #[cfg(target_os = "linux")]
        if self.native_enabled() {
            crate::profiler::gsym_cache::start_for(self.native_symbols(), self.generate_gsym);
        }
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
        if let CaptureEngine::Perf { include_kernel } = self.engine {
            cmd.arg("--perf");
            if !include_kernel {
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
        if self.native_enabled() {
            cmd.arg("--native-symbols")
                .arg(self.native_symbols().as_str());
        }
        #[cfg(target_os = "linux")]
        if self.generate_gsym {
            cmd.arg("--with-gsym");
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
    use super::parse_env_switch;
    use chronon::LinuxMemoryReader;

    #[test]
    fn gsym_environment_switch_accepts_common_boolean_values() {
        for value in ["1", "true", "yes", "on"] {
            assert_eq!(parse_env_switch(value), Some(true));
        }
        for value in ["0", "false", "no", "off"] {
            assert_eq!(parse_env_switch(value), Some(false));
        }
        assert_eq!(parse_env_switch(""), None);
        assert_eq!(parse_env_switch("enabled"), None);
    }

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

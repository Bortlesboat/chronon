use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::collections::HashSet;
use std::fmt::{Display, Write as _};
use std::thread;
use std::time::{Duration, Instant};

use chronon_process::children::ProcessTree;
use chronon_process::Pid;

use crate::profiler::unwinder::{AnyUnwinder, InitUnwinder};
use crate::profiler::{PythonVersion, StackMode};

/// Maximum time for live dump attempts, including retries.
pub(crate) const DUMP_RETRY_TIMEOUT: Duration = Duration::from_millis(500);
pub(crate) const MAX_LINEAGE_RELATIONSHIPS: usize = 4;

/// Sleep before the second retry. The first retry yields without sleeping.
const INITIAL_RETRY_DELAY: Duration = Duration::from_micros(50);
/// Maximum sleep between retries.
const MAX_RETRY_DELAY: Duration = Duration::from_millis(5);

/// Stack payload returned by a process or core-file dump.
pub(crate) enum DumpStacks<N> {
    /// Python interpreter stacks and version.
    Python {
        /// Thread stacks and stop issues grouped by interpreter.
        interpreters: Vec<chronon_unwind::DumpInterpreterResult>,
        /// Python version, or `None` if no Python runtime was found.
        version: Option<PythonVersion>,
    },
    /// Collector-defined output from a native-only unwinder.
    Native(N),
}

/// Dump payload plus the stability and optional syscall metadata around it.
pub(crate) struct DumpReport<N> {
    pub(crate) stacks: DumpStacks<N>,
    pub(crate) syscalls: Option<HashMap<chronon::NativeThreadId, String>>,
    /// Collection attempts made before the returned value was produced.
    pub(crate) attempts: u32,
    /// True if the result has usable frames and no stop needs a retry.
    /// Threads in Linux `D` state can still have no native stack.
    pub(crate) complete: bool,
}

/// Dump report with an attached unwinder.
pub(crate) struct LiveDump<N> {
    /// Collected stacks and metadata.
    pub(crate) report: DumpReport<N>,
    /// Keeps the target attached until the output is rendered and flushed.
    pub(crate) unwinder: crate::profiler::unwinder::InitializedAnyUnwinder,
}

#[derive(Clone, Copy)]
/// Milestones emitted while a dump attaches and collects stacks.
pub(crate) enum DumpLifecycleEvent {
    /// The unwinder is initialized and stack collection is about to start.
    ReadyToCollect,
    /// Python version found before the first collection attempt.
    PythonVersion(PythonVersion),
    /// A stop is pending. The duration is the maximum time for retries.
    WaitingForThreadStops(Duration),
}

#[derive(Debug, thiserror::Error)]
/// Failure after a dump unwinder has been initialized.
pub(crate) enum DumpCollectionError {
    #[error("could not determine the target Python version: {0}")]
    PythonVersion(#[source] chronon::Error),
    /// Every stack collection attempt returned an error.
    #[error("could not collect a stable stack trace: {0}")]
    Stack(#[source] chronon::Error),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum LiveDumpError {
    #[error("target process exited before it could be dumped")]
    ProcessGone,
    #[error("could not inspect target process liveness: {0}")]
    Inspect(#[source] chronon_process::Error),
    #[error("target process is not running Python")]
    NotPython,
    #[error("could not determine whether the target is running Python: {0}")]
    Probe(#[source] chronon_python_engine::Error),
    #[error("could not attach the native-only unwinder: {0}")]
    NativeAttach(#[source] chronon::Error),
    #[error("could not initialize the native-only unwinder: {0}")]
    NativeInitialize(#[source] chronon::Error),
    #[error("could not attach the Python-aware unwinder: {0}")]
    PythonAttach(#[source] chronon::Error),
    #[error("could not initialize the Python-aware unwinder: {0}")]
    PythonInitialize(#[source] chronon::Error),
    #[error(transparent)]
    Collect(#[from] DumpCollectionError),
}

/// Collects the concrete native-only payload used by a dump frontend.
pub(crate) trait NativeDumpCollector {
    /// Native-only payload stored in the final dump report.
    type Output: CollectedDump;

    /// Collect one native-only stack snapshot.
    fn collect<U: InitUnwinder>(&mut self, unwinder: &mut U) -> chronon::Result<Self::Output>;
}

/// Attach the unwinder required by `stack_mode` and collect a live dump.
///
/// Hybrid mode falls back to a native-only unwinder when no Python runtime is
/// present. Python mode reports the missing runtime as an error.
pub(crate) fn dump_live_process<C: NativeDumpCollector>(
    pid: i32,
    stack_mode: StackMode,
    config: chronon::UnwinderConfig,
    include_syscalls: bool,
    collect_native: &mut C,
    lifecycle: &mut impl FnMut(DumpLifecycleEvent),
    on_syscall_issue: &mut impl FnMut(SyscallIssue),
) -> Result<LiveDump<C::Output>, LiveDumpError> {
    use chronon_process::state::{process_liveness, ProcessLiveness};

    match process_liveness(Pid::from_raw(pid)) {
        Ok(ProcessLiveness::Alive) => {}
        Ok(ProcessLiveness::Gone) => return Err(LiveDumpError::ProcessGone),
        Err(error) => return Err(LiveDumpError::Inspect(error)),
    }

    tracing::debug!(
        target: "chronon::dump",
        pid,
        native = stack_mode == StackMode::Hybrid,
        native_only = stack_mode == StackMode::NativeOnly,
        "live process dump requested"
    );

    let use_native = if stack_mode == StackMode::NativeOnly {
        true
    } else {
        tracing::debug!(target: "chronon::dump", pid, "probing for Python runtime");
        let is_python = chronon::is_python_process_with_options(pid, config.attach)
            .map_err(LiveDumpError::Probe)?;
        if is_python {
            tracing::debug!(target: "chronon::dump", pid, "target confirmed as Python process");
        } else if stack_mode != StackMode::Hybrid {
            return Err(LiveDumpError::NotPython);
        }
        !is_python
    };

    if use_native {
        let unwinder =
            AnyUnwinder::create_native_only(pid, config).map_err(LiveDumpError::NativeAttach)?;
        let unwinder = unwinder
            .init(chronon::ThreadSelection::AllThreads)
            .map_err(LiveDumpError::NativeInitialize)?;
        let mut unwinder = unwinder;
        lifecycle(DumpLifecycleEvent::ReadyToCollect);
        let report = collect_native_dump(
            &mut unwinder,
            include_syscalls,
            &mut |unwinder| collect_native.collect(unwinder),
            DUMP_RETRY_TIMEOUT,
            lifecycle,
            on_syscall_issue,
        )?;
        return Ok(LiveDump { report, unwinder });
    }

    tracing::debug!(target: "chronon::dump", pid, native = config.native.enabled, "attaching to process for dump");
    let unwinder = AnyUnwinder::create(pid, config).map_err(LiveDumpError::PythonAttach)?;
    tracing::debug!(target: "chronon::dump", pid, "process attached, initializing unwinder");
    let unwinder = unwinder
        .init(chronon::ThreadSelection::AllThreads)
        .map_err(LiveDumpError::PythonInitialize)?;
    let mut unwinder = unwinder;
    lifecycle(DumpLifecycleEvent::ReadyToCollect);
    let report = collect_python_dump(
        &mut unwinder,
        include_syscalls,
        DUMP_RETRY_TIMEOUT,
        lifecycle,
        on_syscall_issue,
    )?;
    Ok(LiveDump { report, unwinder })
}

#[cfg(target_os = "linux")]
#[derive(Debug, thiserror::Error)]
pub(crate) enum CoreDumpError {
    #[error("could not open the core file for Python analysis: {0}")]
    PythonOpen(#[source] chronon::Error),
    #[error("could not open the core file for hybrid analysis: {0}")]
    HybridOpen(#[source] chronon::Error),
    #[error("could not open the core file for native-only analysis: {0}")]
    NativeOpen(#[source] chronon::Error),
    #[error("could not initialize core-file analysis: {0}")]
    Initialize(#[source] chronon::Error),
    #[error(transparent)]
    Collect(#[from] DumpCollectionError),
}

#[cfg(target_os = "linux")]
#[allow(
    clippy::too_many_arguments,
    reason = "callbacks must run at exact lifecycle points"
)]
/// Open a core file with the unwinder selected by `stack_mode` and collect a dump.
///
/// Native-only mode first tries the Python-aware core unwinder. If opening or
/// initialization fails, it retries with the pure-native reader. Failures other
/// than a missing Python runtime are passed to `on_native_fallback` first.
pub(crate) fn dump_core_file<C: NativeDumpCollector>(
    path: &std::path::Path,
    lib_method: chronon::LibDiscoveryMethod,
    stack_mode: StackMode,
    config: chronon::UnwinderConfig,
    include_syscalls: bool,
    collect_native: &mut C,
    on_native_fallback: &mut impl FnMut(chronon::Error),
    lifecycle: &mut impl FnMut(DumpLifecycleEvent),
    on_syscall_issue: &mut impl FnMut(SyscallIssue),
) -> Result<DumpReport<C::Output>, CoreDumpError> {
    use chronon::{CoreFileUnwinder, PythonUnwinder};
    use chronon_unwind::CoreNativeOnlyUnwinder;

    let report = match stack_mode {
        StackMode::Python => {
            let unwinder = PythonUnwinder::from_core_file_with_config(path, lib_method, config)
                .map_err(CoreDumpError::PythonOpen)?;
            let unwinder = unwinder
                .init(chronon::ThreadSelection::AllThreads)
                .map_err(CoreDumpError::Initialize)?;
            let mut unwinder = unwinder;
            lifecycle(DumpLifecycleEvent::ReadyToCollect);
            collect_python_dump(
                &mut unwinder,
                include_syscalls,
                Duration::ZERO,
                lifecycle,
                on_syscall_issue,
            )?
        }
        StackMode::Hybrid => {
            let mut config = config;
            config.native.enabled = true;
            let unwinder = CoreFileUnwinder::from_core_file_with_config(path, lib_method, config)
                .and_then(|unwinder| unwinder.init(chronon::ThreadSelection::AllThreads))
                .map_err(CoreDumpError::HybridOpen)?;
            let mut unwinder = unwinder;
            lifecycle(DumpLifecycleEvent::ReadyToCollect);
            collect_python_dump(
                &mut unwinder,
                include_syscalls,
                Duration::ZERO,
                lifecycle,
                on_syscall_issue,
            )?
        }
        StackMode::NativeOnly => {
            let mut python_aware_config = config;
            python_aware_config.native.enabled = true;
            match CoreFileUnwinder::from_core_file_with_config(
                path,
                lib_method,
                python_aware_config,
            )
            .and_then(|unwinder| unwinder.init(chronon::ThreadSelection::AllThreads))
            {
                Ok(unwinder) => {
                    let mut unwinder = unwinder;
                    lifecycle(DumpLifecycleEvent::ReadyToCollect);
                    collect_native_dump(
                        &mut unwinder,
                        include_syscalls,
                        &mut |unwinder| collect_native.collect(unwinder),
                        Duration::ZERO,
                        lifecycle,
                        on_syscall_issue,
                    )?
                }
                Err(error) => {
                    if !error.is_not_python() {
                        on_native_fallback(error);
                    }
                    let unwinder = CoreNativeOnlyUnwinder::from_core_file(
                        path,
                        lib_method,
                        config.native,
                        false,
                    )
                    .map_err(CoreDumpError::NativeOpen)?;
                    let mut unwinder = unwinder;
                    lifecycle(DumpLifecycleEvent::ReadyToCollect);
                    collect_native_dump(
                        &mut unwinder,
                        include_syscalls,
                        &mut |unwinder| collect_native.collect(unwinder),
                        Duration::ZERO,
                        lifecycle,
                        on_syscall_issue,
                    )?
                }
            }
        }
    };
    Ok(report)
}

#[derive(Debug)]
/// Nonfatal problem encountered while adding syscall descriptions to a dump.
pub(crate) enum SyscallIssue {
    #[cfg(target_os = "linux")]
    Initialize(chronon_process::syscall::InspectorInitError),
    #[cfg(target_os = "linux")]
    Read(chronon_process::syscall::SyscallReadError),
    #[cfg(target_os = "linux")]
    Arguments(chronon_process::syscall::ArgumentResolutionError),
}

#[cfg(target_os = "linux")]
pub(crate) const ACCESS_FAILURE_LIMIT: u8 = 3;

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq)]
/// Policy applied after one syscall inspection failure.
pub(crate) enum ReadErrorAction {
    /// Ignore a transient failure and keep inspection enabled.
    Ignore,
    /// Report one unexpected failure, then disable on repetition.
    Report,
    /// Delay the first permission warning and disable after the access limit.
    AccessDenied,
    /// Report the failure and disable inspection at once.
    Disable,
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
/// Error suppression and disable state for one syscall inspection pass.
pub(crate) struct InspectionState {
    pub(crate) last_error: Option<ReadErrorAction>,
    pub(crate) consecutive_errors: u8,
    pub(crate) unexpected_warning_emitted: bool,
    pub(crate) access_warning_emitted: bool,
    pub(crate) disabled: bool,
}

#[cfg(target_os = "linux")]
impl InspectionState {
    pub(crate) fn after_success(mut self) -> Self {
        self.last_error = None;
        self.consecutive_errors = 0;
        self
    }

    pub(crate) fn after_error(
        mut self,
        action: ReadErrorAction,
        access_report_threshold: u8,
    ) -> (Self, bool) {
        if self.disabled || action == ReadErrorAction::Ignore {
            return (self, false);
        }
        // Only repeated actions extend one failure run. Each warning is sent
        // once, and each action has its own disable threshold.
        self.consecutive_errors = if self.last_error == Some(action) {
            self.consecutive_errors.saturating_add(1)
        } else {
            1
        };
        self.last_error = Some(action);
        let report = match action {
            ReadErrorAction::Ignore => false,
            ReadErrorAction::Report => {
                self.disabled = self.consecutive_errors >= 2;
                let report = !self.unexpected_warning_emitted;
                self.unexpected_warning_emitted = true;
                report
            }
            ReadErrorAction::AccessDenied => {
                self.disabled = self.consecutive_errors >= ACCESS_FAILURE_LIMIT;
                let report = self.consecutive_errors >= access_report_threshold
                    && !self.access_warning_emitted;
                self.access_warning_emitted |= report;
                report
            }
            ReadErrorAction::Disable => {
                self.disabled = true;
                true
            }
        };
        (self, report)
    }
}

/// Queries for frames, pending stops, and thread states in a dump.
pub(crate) trait CollectedDump {
    /// Return whether the dump has usable frames.
    /// Python-aware dumps require at least one Python frame.
    fn has_usable_frames(&self) -> bool;
    /// Return whether any pending thread stop can be retried.
    fn has_retryable_stop_issues(&self) -> bool {
        false
    }

    /// Iterate thread IDs and scheduler states used for syscall inspection.
    fn thread_states(
        &self,
    ) -> impl Iterator<Item = (chronon::NativeThreadId, chronon::ThreadStatus)> + '_;
}

impl CollectedDump for Vec<chronon_unwind::DumpInterpreterResult> {
    fn has_usable_frames(&self) -> bool {
        self.iter().any(|interpreter| {
            interpreter.threads.iter().any(|thread| {
                thread
                    .thread_info
                    .stack
                    .iter_all()
                    .any(|frame| frame.as_python().is_some())
            })
        })
    }

    fn has_retryable_stop_issues(&self) -> bool {
        self.iter()
            .flat_map(|interpreter| &interpreter.threads)
            .any(|thread| thread.stop_issue == Some(chronon_unwind::DumpThreadStopIssue::Pending))
    }

    fn thread_states(
        &self,
    ) -> impl Iterator<Item = (chronon::NativeThreadId, chronon::ThreadStatus)> + '_ {
        self.iter()
            .flat_map(|interpreter| &interpreter.threads)
            .map(|thread| (thread.thread_info.thread_id, thread.thread_info.status))
    }
}

/// Collect a Python-aware report within `retry_timeout`.
///
/// Retries after errors, results with no Python frames, or stops that can be
/// retried. A zero timeout makes one attempt.
pub(crate) fn collect_python_dump<U: InitUnwinder, N>(
    unwinder: &mut U,
    include_syscalls: bool,
    retry_timeout: Duration,
    lifecycle: &mut impl FnMut(DumpLifecycleEvent),
    on_syscall_issue: &mut impl FnMut(SyscallIssue),
) -> Result<DumpReport<N>, DumpCollectionError> {
    let version = unwinder
        .python_version()
        .map_err(DumpCollectionError::PythonVersion)?;
    if version.major > 0 {
        lifecycle(DumpLifecycleEvent::PythonVersion(version));
    }
    let version = (version.major > 0).then_some(version);
    collect_dump(
        unwinder,
        include_syscalls,
        |unwinder| unwinder.get_dump_stack_trace(),
        |interpreters| DumpStacks::Python {
            interpreters,
            version,
        },
        retry_timeout,
        lifecycle,
        on_syscall_issue,
    )
}

/// Collect a native-only report within `retry_timeout`.
///
/// Retries after errors or results with no usable native frames.
/// A zero timeout makes one attempt.
pub(crate) fn collect_native_dump<U: InitUnwinder, N: CollectedDump>(
    unwinder: &mut U,
    include_syscalls: bool,
    collect: &mut impl FnMut(&mut U) -> chronon::Result<N>,
    retry_timeout: Duration,
    lifecycle: &mut impl FnMut(DumpLifecycleEvent),
    on_syscall_issue: &mut impl FnMut(SyscallIssue),
) -> Result<DumpReport<N>, DumpCollectionError> {
    collect_dump(
        unwinder,
        include_syscalls,
        collect,
        DumpStacks::Native,
        retry_timeout,
        lifecycle,
        on_syscall_issue,
    )
}

/// Collect stacks with retries, then inspect their threads for syscalls.
/// Syscall data may reflect a later instant than the stacks.
fn collect_dump<U, T, N>(
    unwinder: &mut U,
    include_syscalls: bool,
    mut collect: impl FnMut(&mut U) -> chronon::Result<T>,
    into_stacks: impl FnOnce(T) -> DumpStacks<N>,
    retry_timeout: Duration,
    lifecycle: &mut impl FnMut(DumpLifecycleEvent),
    on_syscall_issue: &mut impl FnMut(SyscallIssue),
) -> Result<DumpReport<N>, DumpCollectionError>
where
    U: InitUnwinder,
    T: CollectedDump,
{
    let (collected, attempts, complete) =
        run_with_retries(|| collect(unwinder), retry_timeout, lifecycle)
            .map_err(DumpCollectionError::Stack)?;
    let syscalls = include_syscalls
        .then(|| capture_syscalls(unwinder.pid(), collected.thread_states(), on_syscall_issue));
    Ok(DumpReport {
        stacks: into_stacks(collected),
        syscalls,
        attempts,
        complete,
    })
}

#[cfg(target_os = "linux")]
fn capture_syscalls(
    pid: i32,
    thread_states: impl Iterator<Item = (chronon::NativeThreadId, chronon::ThreadStatus)>,
    on_issue: &mut impl FnMut(SyscallIssue),
) -> HashMap<chronon::NativeThreadId, String> {
    use chronon_process::syscall::{Inspector, ReadErrorClass};

    let inspector = match Inspector::new(pid) {
        Ok(inspector) => inspector,
        Err(error) if error.is_target_gone() => return HashMap::new(),
        Err(error) => {
            on_issue(SyscallIssue::Initialize(error));
            return HashMap::new();
        }
    };
    let mut descriptions = HashMap::new();
    let mut seen = HashSet::new();
    let mut state = InspectionState::default();
    for (thread_id, status) in thread_states {
        // A native thread can appear in several interpreter results. Running
        // threads are not blocked in a syscall. After inspection is disabled,
        // skip later reads to avoid repeated failures.
        if !seen.insert(thread_id)
            || status.contains(chronon::ThreadStatus::ON_CPU)
            || state.disabled
        {
            continue;
        }
        match inspector.inspect(thread_id) {
            Ok(inspection) => {
                state = state.after_success();
                if let Some(error) = inspection.argument_error {
                    on_issue(SyscallIssue::Arguments(error));
                }
                if let Some(description) = inspection.description {
                    descriptions.insert(thread_id, description);
                }
            }
            Err(error) => {
                let action = match error.class() {
                    ReadErrorClass::Transient => ReadErrorAction::Ignore,
                    ReadErrorClass::PermissionDenied => ReadErrorAction::AccessDenied,
                    ReadErrorClass::Internal | ReadErrorClass::InvalidThreadId => {
                        ReadErrorAction::Disable
                    }
                    ReadErrorClass::Unexpected => ReadErrorAction::Report,
                };
                let (next_state, report) = state.after_error(action, 1);
                state = next_state;
                if report {
                    on_issue(SyscallIssue::Read(error));
                }
            }
        }
    }
    descriptions
}

#[cfg(target_os = "macos")]
fn capture_syscalls(
    _pid: i32,
    _thread_states: impl Iterator<Item = (chronon::NativeThreadId, chronon::ThreadStatus)>,
    _on_issue: &mut impl FnMut(SyscallIssue),
) -> HashMap<chronon::NativeThreadId, String> {
    HashMap::new()
}

/// Retry until the dump is complete or the deadline expires.
///
/// Makes at least one attempt, even with a zero timeout. The first retry yields
/// without sleeping. Later retries sleep for 50 microseconds, then double the
/// delay up to 5 milliseconds.
///
/// Returns the latest result with usable frames. If no result has usable frames,
/// returns the latest result. Returns the last error only if every attempt fails.
/// The attempt count includes the first attempt.
///
/// Sends `WaitingForThreadStops` once if a result has a stop that can be retried
/// and the timeout is not zero.
fn run_with_retries<T, E>(
    attempt_dump: impl FnMut() -> Result<T, E>,
    timeout: Duration,
    lifecycle: &mut impl FnMut(DumpLifecycleEvent),
) -> Result<(T, u32, bool), E>
where
    T: CollectedDump,
    E: Display,
{
    run_with_retry_timing(
        attempt_dump,
        timeout,
        lifecycle,
        Instant::now,
        |delay| match delay {
            Some(delay) => thread::sleep(delay),
            None => thread::yield_now(),
        },
    )
}

fn run_with_retry_timing<T, E>(
    mut attempt_dump: impl FnMut() -> Result<T, E>,
    timeout: Duration,
    lifecycle: &mut impl FnMut(DumpLifecycleEvent),
    now: impl Fn() -> Instant,
    mut wait: impl FnMut(Option<Duration>),
) -> Result<(T, u32, bool), E>
where
    T: CollectedDump,
    E: Display,
{
    let deadline = now() + timeout;
    let mut attempt = |number| {
        attempt_dump().inspect_err(|error| {
            tracing::trace!(
                target: "chronon::dump",
                attempt = number,
                error = %error,
                "dump attempt failed, retrying"
            );
        })
    };
    let mut attempts = 1;
    let mut fallback = attempt(attempts);
    let mut delay: Option<Duration> = None;
    let mut announced_wait = false;

    loop {
        if let Ok(value) = &fallback {
            let retryable = value.has_retryable_stop_issues();
            if value.has_usable_frames() && !retryable {
                return fallback.map(|value| (value, attempts, true));
            }
            if retryable && !announced_wait && !timeout.is_zero() {
                lifecycle(DumpLifecycleEvent::WaitingForThreadStops(timeout));
                announced_wait = true;
            }
        }

        let remaining = deadline.saturating_duration_since(now());
        if remaining.is_zero() {
            break;
        }
        if let Some(current) = delay {
            wait(Some(current.min(remaining)));
            delay = Some((current * 2).min(MAX_RETRY_DELAY));
        } else {
            wait(None);
            delay = Some(INITIAL_RETRY_DELAY);
        }
        if now() >= deadline {
            break;
        }

        attempts += 1;
        let result = attempt(attempts);
        let keep_fallback = match (&fallback, &result) {
            (Ok(previous), Ok(value)) => previous.has_usable_frames() && !value.has_usable_frames(),
            (Ok(_), Err(_)) => true,
            _ => false,
        };
        if !keep_fallback {
            fallback = result;
        }
    }

    fallback.map(|value| (value, attempts, false))
}

#[cfg(test)]
mod retry_tests {
    use super::*;
    use chronon::{FrameInfo, FrameList, ThreadInfo};
    use chronon_unwind::{DumpInterpreterResult, DumpThreadResult, DumpThreadStopIssue};

    use std::cell::{Cell, RefCell};

    struct TestClock {
        now: Cell<Instant>,
        waits: RefCell<Vec<Option<Duration>>>,
        wait_overrun: Duration,
    }

    impl TestClock {
        fn new() -> Self {
            Self {
                now: Cell::new(Instant::now()),
                waits: RefCell::new(Vec::new()),
                wait_overrun: Duration::ZERO,
            }
        }

        fn advance(&self, elapsed: Duration) {
            self.now.set(self.now.get() + elapsed);
        }

        fn run<T: CollectedDump, E: Display>(
            &self,
            attempt_dump: impl FnMut() -> Result<T, E>,
            timeout: Duration,
            lifecycle: &mut impl FnMut(DumpLifecycleEvent),
        ) -> Result<(T, u32, bool), E> {
            run_with_retry_timing(
                attempt_dump,
                timeout,
                lifecycle,
                || self.now.get(),
                |delay| {
                    self.waits.borrow_mut().push(delay);
                    self.advance(delay.unwrap_or_default() + self.wait_overrun);
                },
            )
        }
    }

    fn python_dump(stop_issue: Option<DumpThreadStopIssue>) -> Vec<DumpInterpreterResult> {
        vec![DumpInterpreterResult {
            interpreter_id: 0,
            threads: vec![DumpThreadResult {
                thread_info: ThreadInfo {
                    thread_id: chronon::NativeThreadId::try_from(1).unwrap(),
                    status: chronon::ThreadStatus::empty(),
                    stack: FrameList::owned(vec![FrameInfo::synthetic("python")]),
                    incomplete_reason: None,
                    python_frame_locals: None,
                    #[cfg(target_os = "linux")]
                    syscall: None,
                },
                stop_issue,
            }],
        }]
    }

    #[test]
    fn zero_timeout_returns_the_first_error() {
        let error = run_with_retries::<Vec<DumpInterpreterResult>, _>(
            || Err("attach failed"),
            Duration::ZERO,
            &mut |_| {},
        )
        .unwrap_err();
        assert_eq!(error, "attach failed");
    }

    #[test]
    fn retries_keep_usable_frames_after_empty_results_and_errors() {
        let clock = TestClock::new();
        let mut attempts = 0;
        let (dump, count, complete) = clock
            .run(
                || {
                    attempts += 1;
                    match attempts {
                        1 => Ok(python_dump(Some(DumpThreadStopIssue::Pending))),
                        2 => Ok(Vec::new()),
                        _ => Err("read failed"),
                    }
                },
                INITIAL_RETRY_DELAY * 2,
                &mut |_| {},
            )
            .unwrap();
        assert_eq!((attempts, count), (3, 3));
        assert!(!complete);
        assert!(dump.has_usable_frames());
    }

    #[test]
    fn retries_return_the_last_error_when_no_attempt_succeeds() {
        let clock = TestClock::new();
        let mut attempts = 0_u32;
        let error = clock
            .run::<Vec<DumpInterpreterResult>, _>(
                || {
                    attempts += 1;
                    Err(attempts)
                },
                INITIAL_RETRY_DELAY * 2,
                &mut |_| {},
            )
            .unwrap_err();
        assert_eq!(error, attempts);
        assert_eq!(attempts, 3);
    }

    #[test]
    fn deadline_expiring_during_first_attempt_returns_its_error() {
        let clock = TestClock::new();
        let mut attempts = 0;
        let error = clock
            .run::<Vec<DumpInterpreterResult>, _>(
                || {
                    attempts += 1;
                    clock.advance(Duration::from_millis(20));
                    Err("read failed")
                },
                Duration::from_millis(10),
                &mut |_| {},
            )
            .unwrap_err();
        assert_eq!(error, "read failed");
        assert_eq!(attempts, 1);
        assert!(clock.waits.borrow().is_empty());
    }

    #[test]
    fn deadline_expiring_during_yield_does_not_start_another_attempt() {
        let clock = TestClock {
            wait_overrun: Duration::from_millis(20),
            ..TestClock::new()
        };
        let mut attempts = 0;
        let error = clock
            .run::<Vec<DumpInterpreterResult>, _>(
                || {
                    attempts += 1;
                    Err(attempts)
                },
                Duration::from_millis(10),
                &mut |_| {},
            )
            .unwrap_err();
        assert_eq!((error, attempts), (1, 1));
        assert_eq!(*clock.waits.borrow(), [None]);
    }

    #[test]
    fn retry_backoff_is_capped_and_waits_only_until_the_deadline() {
        let clock = TestClock::new();
        let mut attempts = 0;
        let error = clock
            .run::<Vec<DumpInterpreterResult>, _>(
                || {
                    attempts += 1;
                    Err(attempts)
                },
                Duration::from_millis(20),
                &mut |_| {},
            )
            .unwrap_err();
        let expected = std::iter::once(None)
            .chain(
                [50, 100, 200, 400, 800, 1600, 3200, 5000, 5000, 3650]
                    .map(|micros| Some(Duration::from_micros(micros))),
            )
            .collect::<Vec<_>>();
        assert_eq!(*clock.waits.borrow(), expected);
        assert_eq!((error, attempts), (11, 11));
    }

    #[test]
    fn native_frames_do_not_complete_a_python_dump() {
        // GIVEN
        let native = chronon::NativeFrame {
            pc: 0x1234,
            resolution: chronon::NativeFrameResolution::Unknown,
            is_python_runtime: false,
            kind: chronon::NativeFrameKind::Native,
        };
        let mut dump = python_dump(None);
        dump[0].threads[0].thread_info.stack = FrameList::from_native(vec![native]);

        // WHEN
        let has_usable_frames = dump.has_usable_frames();

        // THEN
        assert!(!has_usable_frames);
    }

    #[test]
    fn zero_retry_timeout_still_collects_once() {
        // GIVEN
        let mut attempts = 0;

        // WHEN
        let (_, count, complete) = run_with_retries(
            || {
                attempts += 1;
                Ok::<_, &'static str>(python_dump(Some(DumpThreadStopIssue::Pending)))
            },
            Duration::ZERO,
            &mut |_| unreachable!("zero timeout must not announce a retry"),
        )
        .unwrap();

        // THEN
        assert_eq!((attempts, count, complete), (1, 1, false));
    }

    #[test]
    fn retries_pending_stops_but_not_uninterruptible_threads() {
        // GIVEN
        let clock = TestClock::new();
        let mut attempts = 0;
        let mut waits = 0;

        // WHEN
        let (_, count, complete) = clock
            .run(
                || {
                    attempts += 1;
                    Ok::<_, &'static str>(python_dump(
                        (attempts == 1).then_some(DumpThreadStopIssue::Pending),
                    ))
                },
                DUMP_RETRY_TIMEOUT,
                &mut |_| waits += 1,
            )
            .unwrap();

        // THEN
        assert_eq!((count, complete, waits), (2, true, 1));

        // GIVEN
        let mut attempts = 0;

        // WHEN
        let (_, count, complete) = clock
            .run(
                || {
                    attempts += 1;
                    Ok::<_, &'static str>(python_dump(Some(
                        DumpThreadStopIssue::UninterruptibleSleep,
                    )))
                },
                DUMP_RETRY_TIMEOUT,
                &mut |_| {},
            )
            .unwrap();

        // THEN
        assert_eq!((attempts, count, complete), (1, 1, true));
    }
}

#[derive(Debug, Eq, PartialEq)]
/// Descendant process selected for a dump, with its formatted ancestry.
pub(crate) struct DescendantDump {
    pub(crate) pid: i32,
    pub(crate) lineage: String,
}

#[derive(Debug, thiserror::Error)]
/// Failure while discovering descendants for a multi-process dump.
pub(crate) enum DescendantDiscoveryError {
    #[error("could not inspect the target process tree: {0}")]
    ProcessTree(#[source] chronon_process::Error),
    #[error("could not represent the profiler process ID: {0}")]
    ProfilerPid(#[source] chronon_process::Error),
}

#[derive(Clone, Copy)]
/// One child-to-parent step used to format process ancestry.
pub(crate) struct SiblingRelation {
    pub(crate) index: usize,
    pub(crate) count: usize,
    pub(crate) parent_pid: i32,
}

fn write_relation(output: &mut String, relation: SiblingRelation) {
    let _ = write!(
        output,
        "{}/{} of {}",
        relation.index, relation.count, relation.parent_pid
    );
}

pub(crate) fn format_lineage(lineage: &[SiblingRelation]) -> String {
    let mut output = String::from("(child ");
    if lineage.len() > MAX_LINEAGE_RELATIONSHIPS {
        write_relation(&mut output, lineage[lineage.len() - 1]);
        output.push_str("; ");
        write_relation(&mut output, lineage[lineage.len() - 2]);
        output.push_str("; …; ");
        write_relation(&mut output, lineage[0]);
    } else {
        for (index, &relation) in lineage.iter().rev().enumerate() {
            if index > 0 {
                output.push_str("; ");
            }
            write_relation(&mut output, relation);
        }
    }
    output.push(')');
    output
}

#[must_use]
fn plan_descendant_dumps(process_tree: &ProcessTree) -> Vec<DescendantDump> {
    plan_descendant_dumps_with(process_tree.root().as_raw(), |parent| {
        process_tree.children(parent)
    })
}

pub(crate) fn discover_descendant_dumps(
    root: i32,
) -> Result<Vec<DescendantDump>, DescendantDiscoveryError> {
    let process_tree = chronon_process::children::discover_process_tree(Pid::from_raw(root))
        .map_err(DescendantDiscoveryError::ProcessTree)?;
    let mut descendants = plan_descendant_dumps(&process_tree);
    let profiler_pid = chronon_process::process_id_from_u32(std::process::id())
        .map_err(DescendantDiscoveryError::ProfilerPid)?;
    descendants.retain(|descendant| descendant.pid != profiler_pid);
    Ok(descendants)
}

pub(crate) fn plan_descendant_dumps_with<'a>(
    root: i32,
    children_of: impl Fn(Pid) -> &'a [Pid],
) -> Vec<DescendantDump> {
    struct Frame<'a> {
        parent: Pid,
        children: &'a [Pid],
        next_child: usize,
    }

    // Re-push each parent before its child. This preserves sibling order and
    // avoids recursion on deep process trees.
    let mut dumps = Vec::new();
    let mut lineage = Vec::new();
    let root = Pid::from_raw(root);
    let mut pending = vec![Frame {
        parent: root,
        children: children_of(root),
        next_child: 0,
    }];
    while let Some(mut frame) = pending.pop() {
        lineage.truncate(pending.len());
        let Some(&child) = frame.children.get(frame.next_child) else {
            continue;
        };
        lineage.push(SiblingRelation {
            index: frame.next_child + 1,
            count: frame.children.len(),
            parent_pid: frame.parent.as_raw(),
        });
        frame.next_child += 1;
        pending.push(frame);
        dumps.push(DescendantDump {
            pid: child.as_raw(),
            lineage: format_lineage(&lineage),
        });
        pending.push(Frame {
            parent: child,
            children: children_of(child),
            next_child: 0,
        });
    }
    dumps
}

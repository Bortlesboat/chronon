use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::collections::HashSet;
use std::fmt::{Display, Write as _};

use chronon_process::children::ProcessTree;
use chronon_process::Pid;

use crate::profiler::unwinder::{AnyUnwinder, InitUnwinder};
use crate::profiler::{PythonVersion, StackMode};

pub(crate) const MAX_ITERATIONS: u32 = 1024;
pub(crate) const MAX_LINEAGE_RELATIONSHIPS: usize = 4;

/// Stack payload returned by a process or core-file dump.
pub(crate) enum DumpStacks<N> {
    /// Interpreter and thread results from a Python-aware unwinder.
    Python(Vec<chronon::InterpreterResult>),
    /// Collector-defined output from a native-only unwinder.
    Native(N),
}

/// Dump payload plus the stability and optional syscall metadata around it.
pub(crate) struct DumpReport<N> {
    pub(crate) stacks: DumpStacks<N>,
    pub(crate) python_version: Option<PythonVersion>,
    pub(crate) syscalls: Option<HashMap<chronon::NativeThreadId, String>>,
    /// Collection attempts made before the returned value was produced.
    pub(crate) attempts: u32,
    /// False when the retry limit returned a usable but incomplete collection.
    pub(crate) complete: bool,
}

#[derive(Clone, Copy)]
/// Milestones emitted while a dump attaches and collects stacks.
pub(crate) enum DumpLifecycleEvent {
    /// The unwinder is initialized and stack collection is about to start.
    ReadyToCollect,
    /// Python version found before the first collection attempt.
    PythonVersion(PythonVersion),
}

#[derive(Debug, thiserror::Error)]
/// Failure after a dump unwinder has been initialized.
pub(crate) enum DumpCollectionError {
    #[error("could not determine the target Python version: {0}")]
    PythonVersion(#[source] chronon::Error),
    /// The final attempt failed before any attempt produced a complete dump.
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
) -> Result<DumpReport<C::Output>, LiveDumpError> {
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
        return collect_native_dump(
            &mut unwinder,
            include_syscalls,
            &mut |unwinder| collect_native.collect(unwinder),
            on_syscall_issue,
        )
        .map_err(Into::into);
    }

    tracing::debug!(target: "chronon::dump", pid, native = config.native.enabled, "attaching to process for dump");
    let unwinder = AnyUnwinder::create(pid, config).map_err(LiveDumpError::PythonAttach)?;
    tracing::debug!(target: "chronon::dump", pid, "process attached, initializing unwinder");
    let unwinder = unwinder
        .init(chronon::ThreadSelection::AllThreads)
        .map_err(LiveDumpError::PythonInitialize)?;
    let mut unwinder = unwinder;
    lifecycle(DumpLifecycleEvent::ReadyToCollect);
    collect_python_dump(&mut unwinder, include_syscalls, lifecycle, on_syscall_issue)
        .map_err(Into::into)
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
            collect_python_dump(&mut unwinder, include_syscalls, lifecycle, on_syscall_issue)?
        }
        StackMode::Hybrid => {
            let mut config = config;
            config.native.enabled = true;
            let unwinder = CoreFileUnwinder::from_core_file_with_config(path, lib_method, config)
                .and_then(|unwinder| unwinder.init(chronon::ThreadSelection::AllThreads))
                .map_err(CoreDumpError::HybridOpen)?;
            let mut unwinder = unwinder;
            lifecycle(DumpLifecycleEvent::ReadyToCollect);
            collect_python_dump(&mut unwinder, include_syscalls, lifecycle, on_syscall_issue)?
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

/// Stack collections that expose completion and per-thread status.
pub(crate) trait CollectedDump {
    /// Return whether the collection contains at least one frame.
    fn has_frames(&self) -> bool;
    /// Iterate thread IDs and scheduler states used for syscall inspection.
    fn thread_states(
        &self,
    ) -> impl Iterator<Item = (chronon::NativeThreadId, chronon::ThreadStatus)> + '_;
}

impl CollectedDump for Vec<chronon::InterpreterResult> {
    fn has_frames(&self) -> bool {
        self.iter().any(|interpreter| {
            interpreter
                .threads
                .iter()
                .any(|thread| !thread.stack.is_empty())
        })
    }

    fn thread_states(
        &self,
    ) -> impl Iterator<Item = (chronon::NativeThreadId, chronon::ThreadStatus)> + '_ {
        self.iter()
            .flat_map(|interpreter| &interpreter.threads)
            .map(|thread| (thread.thread_id, thread.status))
    }
}

pub(crate) fn collect_python_dump<U: InitUnwinder, N>(
    unwinder: &mut U,
    include_syscalls: bool,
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
        version,
        |unwinder| unwinder.get_stack_trace(),
        DumpStacks::Python,
        on_syscall_issue,
    )
}

pub(crate) fn collect_native_dump<U: InitUnwinder, N: CollectedDump>(
    unwinder: &mut U,
    include_syscalls: bool,
    collect: &mut impl FnMut(&mut U) -> chronon::Result<N>,
    on_syscall_issue: &mut impl FnMut(SyscallIssue),
) -> Result<DumpReport<N>, DumpCollectionError> {
    collect_dump(
        unwinder,
        include_syscalls,
        None,
        collect,
        DumpStacks::Native,
        on_syscall_issue,
    )
}

fn collect_dump<U, T, N>(
    unwinder: &mut U,
    include_syscalls: bool,
    python_version: Option<PythonVersion>,
    mut collect: impl FnMut(&mut U) -> chronon::Result<T>,
    into_stacks: impl FnOnce(T) -> DumpStacks<N>,
    on_syscall_issue: &mut impl FnMut(SyscallIssue),
) -> Result<DumpReport<N>, DumpCollectionError>
where
    U: InitUnwinder,
    T: CollectedDump,
{
    let (collected, attempts, complete) =
        run_with_retries(|| collect(unwinder), CollectedDump::has_frames)
            .map_err(DumpCollectionError::Stack)?;
    let syscalls = include_syscalls
        .then(|| capture_syscalls(unwinder.pid(), collected.thread_states(), on_syscall_issue));
    Ok(DumpReport {
        stacks: into_stacks(collected),
        python_version,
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

/// Retry an unstable dump and return the final attempt, or the first complete value.
///
/// A complete value stops the loop. An incomplete success is retained only
/// until the next attempt, and the final error wins if no later attempt works.
fn run_with_retries<T, E>(
    mut attempt_dump: impl FnMut() -> Result<T, E>,
    is_complete: impl Fn(&T) -> bool,
) -> Result<(T, u32, bool), E>
where
    E: Display,
{
    let mut last_attempt = attempt_dump();
    let mut found_complete = false;
    let mut attempts_taken = 1;
    for _ in 1..MAX_ITERATIONS {
        if let Ok(value) = &last_attempt {
            found_complete = is_complete(value);
            if found_complete {
                break;
            }
        }
        attempts_taken += 1;
        last_attempt = match attempt_dump() {
            Ok(value) => Ok(value),
            Err(error) => {
                tracing::trace!(
                    target: "chronon::dump",
                    attempt = attempts_taken,
                    error = %error,
                    "dump attempt incomplete, retrying"
                );
                Err(error)
            }
        };
    }
    match last_attempt {
        Ok(value) => {
            let complete = found_complete || is_complete(&value);
            Ok((value, attempts_taken, complete))
        }
        Err(error) => Err(error),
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
    write!(
        output,
        "{}/{} of {}",
        relation.index, relation.count, relation.parent_pid
    )
    .expect("writing to a String cannot fail");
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

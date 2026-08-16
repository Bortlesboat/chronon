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

pub(crate) enum DumpStacks<N> {
    Python(Vec<chronon::InterpreterResult>),
    Native(N),
}

pub(crate) struct DumpReport<N> {
    pub(crate) stacks: DumpStacks<N>,
    pub(crate) python_version: Option<PythonVersion>,
    pub(crate) syscalls: Option<HashMap<chronon::NativeThreadId, String>>,
    pub(crate) attempts: u32,
    pub(crate) complete: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum DumpLifecycleEvent {
    InitializingNative,
    ReadyToCollect,
    PythonVersion(PythonVersion),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum DumpCollectionError {
    #[error("could not determine the target Python version: {0}")]
    PythonVersion(#[source] chronon::Error),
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

pub(crate) trait NativeDumpCollector {
    type Output: CollectedDump;

    fn collect<U: InitUnwinder>(&mut self, unwinder: &mut U) -> chronon::Result<Self::Output>;
}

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

    if stack_mode == StackMode::NativeOnly {
        let unwinder =
            AnyUnwinder::create_native_only(pid, config).map_err(LiveDumpError::NativeAttach)?;
        lifecycle(DumpLifecycleEvent::InitializingNative);
        let unwinder = unwinder
            .init_for_dump(chronon::ThreadSelection::AllThreads)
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

    tracing::debug!(target: "chronon::dump", pid, "probing for Python runtime");
    let is_python = chronon::is_python_process_with_options(pid, config.attach)
        .map_err(LiveDumpError::Probe)?;
    if is_python {
        tracing::debug!(target: "chronon::dump", pid, "target confirmed as Python process");
    }
    if !is_python {
        if stack_mode == StackMode::Hybrid {
            let unwinder = AnyUnwinder::create_native_only(pid, config)
                .map_err(LiveDumpError::NativeAttach)?;
            lifecycle(DumpLifecycleEvent::InitializingNative);
            let unwinder = unwinder
                .init_for_dump(chronon::ThreadSelection::AllThreads)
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
        return Err(LiveDumpError::NotPython);
    }

    tracing::debug!(target: "chronon::dump", pid, native = config.native.enabled, "attaching to process for dump");
    let unwinder = AnyUnwinder::create(pid, config).map_err(LiveDumpError::PythonAttach)?;
    tracing::debug!(target: "chronon::dump", pid, "process attached, initializing unwinder");
    if unwinder.has_native() {
        lifecycle(DumpLifecycleEvent::InitializingNative);
    }
    let unwinder = unwinder
        .init_for_dump(chronon::ThreadSelection::AllThreads)
        .map_err(LiveDumpError::PythonInitialize)?;
    let mut unwinder = unwinder;
    lifecycle(DumpLifecycleEvent::ReadyToCollect);
    collect_python_dump(&mut unwinder, include_syscalls, lifecycle, on_syscall_issue)
        .map_err(Into::into)
}

#[cfg(target_os = "linux")]
pub(crate) struct CoreDumpResult<N> {
    pub(crate) report: DumpReport<N>,
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
pub(crate) enum CoreDumpWarning {
    PythonAwareNativeFallback(chronon::Error),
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
pub(crate) fn dump_core_file<C: NativeDumpCollector>(
    path: &std::path::Path,
    lib_method: chronon::LibDiscoveryMethod,
    stack_mode: StackMode,
    config: chronon::UnwinderConfig,
    include_syscalls: bool,
    collect_native: &mut C,
    on_warning: &mut impl FnMut(CoreDumpWarning),
    lifecycle: &mut impl FnMut(DumpLifecycleEvent),
    on_syscall_issue: &mut impl FnMut(SyscallIssue),
) -> Result<CoreDumpResult<C::Output>, CoreDumpError> {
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
                .and_then(|unwinder| unwinder.init_for_dump(chronon::ThreadSelection::AllThreads))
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
            .and_then(|unwinder| unwinder.init_for_dump(chronon::ThreadSelection::AllThreads))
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
                        on_warning(CoreDumpWarning::PythonAwareNativeFallback(error));
                    }
                    let unwinder = CoreNativeOnlyUnwinder::from_core_file_for_dump(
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
    Ok(CoreDumpResult { report })
}

#[derive(Debug)]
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
pub(crate) enum ReadErrorAction {
    Ignore,
    Report,
    AccessDenied,
    Disable,
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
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

pub(crate) trait CollectedDump {
    fn has_frames(&self) -> bool;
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

#[cfg(not(target_os = "linux"))]
fn capture_syscalls(
    _pid: i32,
    _thread_states: impl Iterator<Item = (chronon::NativeThreadId, chronon::ThreadStatus)>,
    _on_issue: &mut impl FnMut(SyscallIssue),
) -> HashMap<chronon::NativeThreadId, String> {
    HashMap::new()
}

fn run_with_retries<T, E>(
    mut attempt_dump: impl FnMut() -> Result<T, E>,
    is_complete: impl Fn(&T) -> bool,
) -> Result<(T, u32, bool), E>
where
    E: Display,
{
    enum Attempt<T, E> {
        Value(T),
        Error(E),
    }

    let mut last_attempt = attempt_dump().map_or_else(Attempt::Error, Attempt::Value);
    let mut found_complete = false;
    let mut attempts_taken = 1;
    for _ in 1..MAX_ITERATIONS {
        if let Attempt::Value(value) = &last_attempt {
            found_complete = is_complete(value);
            if found_complete {
                break;
            }
        }
        attempts_taken += 1;
        last_attempt = match attempt_dump() {
            Ok(value) => Attempt::Value(value),
            Err(error) => {
                tracing::trace!(
                    target: "chronon::dump",
                    attempt = attempts_taken,
                    error = %error,
                    "dump attempt incomplete, retrying"
                );
                Attempt::Error(error)
            }
        };
    }
    match last_attempt {
        Attempt::Value(value) => {
            let complete = found_complete || is_complete(&value);
            Ok((value, attempts_taken, complete))
        }
        Attempt::Error(error) => Err(error),
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct DescendantDump {
    pub(crate) pid: i32,
    pub(crate) lineage: String,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum DescendantDiscoveryError {
    #[error("could not inspect the target process tree: {0}")]
    ProcessTree(#[source] chronon_process::Error),
    #[error("could not represent the profiler process ID: {0}")]
    ProfilerPid(#[source] chronon_process::Error),
}

#[derive(Clone, Copy)]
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

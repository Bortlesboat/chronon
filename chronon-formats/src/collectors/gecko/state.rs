//! State tracking for interval markers.

use chronon_process::ThreadStatus;

use super::Category;

#[derive(Clone, Copy)]
struct MarkerLabel {
    name: &'static str,
    marker_type: &'static str,
    category: Category,
}

impl MarkerLabel {
    const fn new(name: &'static str, marker_type: &'static str, category: Category) -> Self {
        Self {
            name,
            marker_type,
            category,
        }
    }
}

#[derive(Clone, Copy)]
struct BinaryStateLabels {
    active: MarkerLabel,
    inactive: MarkerLabel,
}

impl BinaryStateLabels {
    const fn new(active: MarkerLabel, inactive: MarkerLabel) -> Self {
        Self { active, inactive }
    }
}

/// Declare the labels and the name list together. `finalize` pre-interns the
/// names in `FINAL_MARKER_NAMES` so the string array lands in a canonical order.
/// A label missing from the list still gets interned when its marker is
/// appended, just later, which shifts that order and trips a debug assertion.
macro_rules! marker_labels {
    ($($label:ident = ($name:literal, $marker_type:literal, $category:expr);)*) => {
        $(const $label: MarkerLabel = MarkerLabel::new($name, $marker_type, $category);)*

        pub(super) const FINAL_MARKER_NAMES: [&str; [$($name),*].len()] = [$($name),*];
    };
}

marker_labels! {
    HAS_GIL = ("Has GIL", "HasGIL", Category::Gil);
    NO_GIL = ("No GIL", "NoGIL", Category::Gil);
    ON_CPU = ("On CPU", "OnCPU", Category::Cpu);
    OFF_CPU = ("Off CPU", "OffCPU", Category::Cpu);
    PYTHON_CODE = ("Python Code", "PythonCode", Category::CodeType);
    NATIVE_CODE = ("Native Code", "NativeCode", Category::CodeType);
    WAITING_FOR_GIL = ("Waiting for GIL", "WaitingForGIL", Category::Gil);
    GC_COLLECTING = ("GC Collecting", "GCCollecting", Category::Gc);
    HAS_EXCEPTION = ("Has Exception", "HasException", Category::Exception);
    NO_EXCEPTION = ("No Exception", "NoException", Category::Exception);
}

const GIL_LABELS: BinaryStateLabels = BinaryStateLabels::new(HAS_GIL, NO_GIL);
const CPU_LABELS: BinaryStateLabels = BinaryStateLabels::new(ON_CPU, OFF_CPU);
const EXCEPTION_LABELS: BinaryStateLabels = BinaryStateLabels::new(HAS_EXCEPTION, NO_EXCEPTION);

pub(super) struct PendingMarker {
    pub(super) name: &'static str,
    pub(super) marker_type: &'static str,
    pub(super) start: f64,
    pub(super) end: f64,
    pub(super) category: Category,
}

impl PendingMarker {
    fn new(label: MarkerLabel, start: f64, end: f64) -> Self {
        Self {
            name: label.name,
            marker_type: label.marker_type,
            start,
            end,
            category: label.category,
        }
    }
}

#[derive(Default)]
struct BinaryInterval {
    active_since: Option<f64>,
    inactive_since: Option<f64>,
}

impl BinaryInterval {
    fn process(
        &mut self,
        active: bool,
        initialized: bool,
        time: f64,
        labels: BinaryStateLabels,
        markers: &mut Vec<PendingMarker>,
    ) {
        if !initialized {
            if active {
                self.active_since = Some(time);
            } else {
                self.inactive_since = Some(time);
            }
        } else if active {
            self.active_since.get_or_insert(time);
            if let Some(start) = self.inactive_since.take() {
                markers.push(PendingMarker::new(labels.inactive, start, time));
            }
        } else {
            self.inactive_since.get_or_insert(time);
            if let Some(start) = self.active_since.take() {
                markers.push(PendingMarker::new(labels.active, start, time));
            }
        }
    }

    fn finalize(&self, end_time: f64, labels: BinaryStateLabels, markers: &mut Vec<PendingMarker>) {
        push_open(self.active_since, labels.active, end_time, markers);
        push_open(self.inactive_since, labels.inactive, end_time, markers);
    }
}

#[derive(Default)]
struct CodeIntervals {
    python_since: Option<f64>,
    native_since: Option<f64>,
}

impl CodeIntervals {
    /// Track code type transitions (Python code vs native code vs off-CPU).
    fn process(
        &mut self,
        initialized: bool,
        has_gil: bool,
        on_cpu: bool,
        time: f64,
        markers: &mut Vec<PendingMarker>,
    ) {
        if !initialized {
            if has_gil {
                self.python_since = Some(time);
            } else if on_cpu {
                self.native_since = Some(time);
            }
        } else if has_gil {
            self.python_since.get_or_insert(time);
            close(&mut self.native_since, NATIVE_CODE, time, markers);
        } else if on_cpu {
            self.native_since.get_or_insert(time);
            close(&mut self.python_since, PYTHON_CODE, time, markers);
        } else {
            close(&mut self.python_since, PYTHON_CODE, time, markers);
            close(&mut self.native_since, NATIVE_CODE, time, markers);
        }
    }

    fn finalize(&self, end_time: f64, markers: &mut Vec<PendingMarker>) {
        push_open(self.python_since, PYTHON_CODE, end_time, markers);
        push_open(self.native_since, NATIVE_CODE, end_time, markers);
    }
}

/// Tracks state transitions for one thread and emits interval markers.
///
/// An `UNKNOWN` sample still updates CPU state but leaves GIL, code type, GIL
/// wait, exception, and garbage-collection intervals unchanged.
#[derive(Default)]
pub(super) struct ThreadState {
    gil: BinaryInterval,
    cpu: BinaryInterval,
    code: CodeIntervals,
    gil_wait_since: Option<f64>,
    exception: BinaryInterval,
    gc_since: Option<f64>,
    initialized: bool,
}

impl ThreadState {
    /// Process a thread status update and emit completed state intervals.
    pub(super) fn process(
        &mut self,
        status: ThreadStatus,
        time: f64,
        markers: &mut Vec<PendingMarker>,
    ) {
        markers.clear();
        let has_gil = status.contains(ThreadStatus::HAS_GIL);
        let on_cpu = status.contains(ThreadStatus::ON_CPU);
        let python_state_known = !status.contains(ThreadStatus::UNKNOWN);

        self.cpu
            .process(on_cpu, self.initialized, time, CPU_LABELS, markers);
        if python_state_known {
            self.gil
                .process(has_gil, self.initialized, time, GIL_LABELS, markers);
            self.code
                .process(self.initialized, has_gil, on_cpu, time, markers);

            if status.contains(ThreadStatus::GIL_REQUESTED) {
                self.gil_wait_since.get_or_insert(time);
            } else {
                close(&mut self.gil_wait_since, WAITING_FOR_GIL, time, markers);
            }

            self.exception.process(
                status.contains(ThreadStatus::HAS_EXCEPTION),
                self.initialized,
                time,
                EXCEPTION_LABELS,
                markers,
            );

            if status.contains(ThreadStatus::IN_GC) {
                self.gc_since.get_or_insert(time);
            } else {
                close(&mut self.gc_since, GC_COLLECTING, time, markers);
            }
        }

        self.initialized = true;
    }

    /// Report all open intervals at `end_time` without changing this state.
    pub(super) fn finalize(&self, end_time: f64, markers: &mut Vec<PendingMarker>) {
        markers.clear();
        self.gil.finalize(end_time, GIL_LABELS, markers);
        self.cpu.finalize(end_time, CPU_LABELS, markers);
        self.code.finalize(end_time, markers);
        push_open(self.gil_wait_since, WAITING_FOR_GIL, end_time, markers);
        push_open(self.gc_since, GC_COLLECTING, end_time, markers);
        self.exception.finalize(end_time, EXCEPTION_LABELS, markers);
    }
}

fn close(start: &mut Option<f64>, label: MarkerLabel, end: f64, markers: &mut Vec<PendingMarker>) {
    if let Some(start) = start.take() {
        markers.push(PendingMarker::new(label, start, end));
    }
}

fn push_open(start: Option<f64>, label: MarkerLabel, end: f64, markers: &mut Vec<PendingMarker>) {
    if let Some(start) = start {
        markers.push(PendingMarker::new(label, start, end));
    }
}

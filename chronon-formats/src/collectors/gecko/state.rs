//! State tracking for interval markers.
//!
//! All maps in [`StateTracker`] are keyed by the composite thread key
//! produced by [`process_thread_key`](super::super::utils::process_thread_key),
//! which encodes `(process_id, tid)` into a single `u128`.  This prevents
//! cross-process marker misattribution when two processes share a tid value.

use rustc_hash::FxHashMap;

use chronon_unwind::python::stack::ThreadStatus;

use super::{CATEGORY_CODE_TYPE, CATEGORY_CPU, CATEGORY_EXCEPTION, CATEGORY_GC, CATEGORY_GIL};

pub struct PendingMarker {
    pub name: &'static str,
    pub marker_type: &'static str,
    pub start: f64,
    pub end: f64,
    pub category: u32,
    /// Composite thread key from `process_thread_key(process_id, tid)`.
    pub thread_key: u128,
}

/// Tracks binary state transitions per thread and emits interval markers.
///
/// All internal maps are keyed by the composite `u128` thread key from
/// `process_thread_key`, not by bare tid, so that identically-numbered
/// threads in different processes are tracked independently.
#[derive(Default)]
pub struct StateTracker {
    has_gil_start: FxHashMap<u128, f64>,
    no_gil_start: FxHashMap<u128, f64>,

    on_cpu_start: FxHashMap<u128, f64>,
    off_cpu_start: FxHashMap<u128, f64>,
    python_code_start: FxHashMap<u128, f64>,
    native_code_start: FxHashMap<u128, f64>,
    gil_wait_start: FxHashMap<u128, f64>,
    exception_start: FxHashMap<u128, f64>,
    no_exception_start: FxHashMap<u128, f64>,

    gc_start: FxHashMap<u128, f64>,
    initialized_threads: rustc_hash::FxHashSet<u128>,
}

/// Labels for a binary state transition marker pair.
struct StateLabels {
    active_name: &'static str,
    active_type: &'static str,
    inactive_name: &'static str,
    inactive_type: &'static str,
    category: u32,
}

/// A pair of maps tracking the active and inactive sides of a binary state.
struct StateMaps<'a> {
    active: &'a mut FxHashMap<u128, f64>,
    inactive: &'a mut FxHashMap<u128, f64>,
}

impl StateTracker {
    /// Track a binary state transition (e.g., GIL held/not held) and emit a marker
    /// when the state changes.  `thread_key` is the composite key from
    /// `process_thread_key`.
    fn track_binary_state(
        maps: &mut StateMaps,
        is_active: bool,
        is_init: bool,
        thread_key: u128,
        time: f64,
        labels: &StateLabels,
        markers: &mut Vec<PendingMarker>,
    ) {
        if !is_init {
            if is_active {
                maps.active.insert(thread_key, time);
            } else {
                maps.inactive.insert(thread_key, time);
            }
        } else if is_active {
            maps.active.entry(thread_key).or_insert(time);
            if let Some(start) = maps.inactive.remove(&thread_key) {
                markers.push(PendingMarker {
                    name: labels.inactive_name,
                    marker_type: labels.inactive_type,
                    start,
                    end: time,
                    category: labels.category,
                    thread_key,
                });
            }
        } else {
            maps.inactive.entry(thread_key).or_insert(time);
            if let Some(start) = maps.active.remove(&thread_key) {
                markers.push(PendingMarker {
                    name: labels.active_name,
                    marker_type: labels.active_type,
                    start,
                    end: time,
                    category: labels.category,
                    thread_key,
                });
            }
        }
    }

    /// Track code type transitions (Python code vs native code vs off-CPU).
    fn process_code_type(
        &mut self,
        is_init: bool,
        has_gil: bool,
        on_cpu: bool,
        thread_key: u128,
        time: f64,
        markers: &mut Vec<PendingMarker>,
    ) {
        if is_init {
            if has_gil {
                self.python_code_start.entry(thread_key).or_insert(time);
                if let Some(start) = self.native_code_start.remove(&thread_key) {
                    markers.push(PendingMarker {
                        name: "Native Code",
                        marker_type: "NativeCode",
                        start,
                        end: time,
                        category: CATEGORY_CODE_TYPE,
                        thread_key,
                    });
                }
            } else if on_cpu {
                self.native_code_start.entry(thread_key).or_insert(time);
                if let Some(start) = self.python_code_start.remove(&thread_key) {
                    markers.push(PendingMarker {
                        name: "Python Code",
                        marker_type: "PythonCode",
                        start,
                        end: time,
                        category: CATEGORY_CODE_TYPE,
                        thread_key,
                    });
                }
            } else {
                if let Some(start) = self.python_code_start.remove(&thread_key) {
                    markers.push(PendingMarker {
                        name: "Python Code",
                        marker_type: "PythonCode",
                        start,
                        end: time,
                        category: CATEGORY_CODE_TYPE,
                        thread_key,
                    });
                }
                if let Some(start) = self.native_code_start.remove(&thread_key) {
                    markers.push(PendingMarker {
                        name: "Native Code",
                        marker_type: "NativeCode",
                        start,
                        end: time,
                        category: CATEGORY_CODE_TYPE,
                        thread_key,
                    });
                }
            }
        } else if has_gil {
            self.python_code_start.insert(thread_key, time);
        } else if on_cpu {
            self.native_code_start.insert(thread_key, time);
        }
    }

    /// Process a thread status update and emit any state-transition markers.
    ///
    /// `thread_key` is the composite key from `process_thread_key(process_id, tid)`.
    pub fn process(
        &mut self,
        thread_key: u128,
        status: ThreadStatus,
        time: f64,
        markers: &mut Vec<PendingMarker>,
    ) {
        markers.clear();
        let is_init = self.initialized_threads.contains(&thread_key);

        let has_gil = status.contains(ThreadStatus::HAS_GIL);
        let on_cpu = status.contains(ThreadStatus::ON_CPU);
        let gil_requested = status.contains(ThreadStatus::GIL_REQUESTED);
        let has_exception = status.contains(ThreadStatus::HAS_EXCEPTION);
        let in_gc = status.contains(ThreadStatus::IN_GC);

        Self::track_binary_state(
            &mut StateMaps {
                active: &mut self.has_gil_start,
                inactive: &mut self.no_gil_start,
            },
            has_gil,
            is_init,
            thread_key,
            time,
            &StateLabels {
                active_name: "Has GIL",
                active_type: "HasGIL",
                inactive_name: "No GIL",
                inactive_type: "NoGIL",
                category: CATEGORY_GIL,
            },
            markers,
        );

        Self::track_binary_state(
            &mut StateMaps {
                active: &mut self.on_cpu_start,
                inactive: &mut self.off_cpu_start,
            },
            on_cpu,
            is_init,
            thread_key,
            time,
            &StateLabels {
                active_name: "On CPU",
                active_type: "OnCPU",
                inactive_name: "Off CPU",
                inactive_type: "OffCPU",
                category: CATEGORY_CPU,
            },
            markers,
        );

        self.process_code_type(is_init, has_gil, on_cpu, thread_key, time, markers);

        if gil_requested {
            self.gil_wait_start.entry(thread_key).or_insert(time);
        } else if let Some(start) = self.gil_wait_start.remove(&thread_key) {
            markers.push(PendingMarker {
                name: "Waiting for GIL",
                marker_type: "WaitingForGIL",
                start,
                end: time,
                category: CATEGORY_GIL,
                thread_key,
            });
        }

        Self::track_binary_state(
            &mut StateMaps {
                active: &mut self.exception_start,
                inactive: &mut self.no_exception_start,
            },
            has_exception,
            is_init,
            thread_key,
            time,
            &StateLabels {
                active_name: "Has Exception",
                active_type: "HasException",
                inactive_name: "No Exception",
                inactive_type: "NoException",
                category: CATEGORY_EXCEPTION,
            },
            markers,
        );

        if in_gc {
            self.gc_start.entry(thread_key).or_insert(time);
        } else if let Some(start) = self.gc_start.remove(&thread_key) {
            markers.push(PendingMarker {
                name: "GC Collecting",
                marker_type: "GCCollecting",
                start,
                end: time,
                category: CATEGORY_GC,
                thread_key,
            });
        }

        self.initialized_threads.insert(thread_key);
    }

    /// Close all open state intervals at `end_time` and return the final markers.
    ///
    /// The `thread_key` field in each returned [`PendingMarker`] is the
    /// composite thread key, matching the keys used throughout the collector.
    #[must_use]
    pub fn finalize(&self, end_time: f64) -> Vec<PendingMarker> {
        let states: &[(&FxHashMap<u128, f64>, &'static str, &'static str, u32)] = &[
            (&self.has_gil_start, "Has GIL", "HasGIL", CATEGORY_GIL),
            (&self.no_gil_start, "No GIL", "NoGIL", CATEGORY_GIL),
            (&self.on_cpu_start, "On CPU", "OnCPU", CATEGORY_CPU),
            (&self.off_cpu_start, "Off CPU", "OffCPU", CATEGORY_CPU),
            (
                &self.python_code_start,
                "Python Code",
                "PythonCode",
                CATEGORY_CODE_TYPE,
            ),
            (
                &self.native_code_start,
                "Native Code",
                "NativeCode",
                CATEGORY_CODE_TYPE,
            ),
            (
                &self.gil_wait_start,
                "Waiting for GIL",
                "WaitingForGIL",
                CATEGORY_GIL,
            ),
            (&self.gc_start, "GC Collecting", "GCCollecting", CATEGORY_GC),
            (
                &self.exception_start,
                "Has Exception",
                "HasException",
                CATEGORY_EXCEPTION,
            ),
            (
                &self.no_exception_start,
                "No Exception",
                "NoException",
                CATEGORY_EXCEPTION,
            ),
        ];
        let capacity = states
            .iter()
            .map(|(state_map, _, _, _)| state_map.len())
            .sum();
        let mut markers = Vec::with_capacity(capacity);

        for (state_map, name, marker_type, category) in states {
            for (&thread_key, &start) in *state_map {
                markers.push(PendingMarker {
                    name,
                    marker_type,
                    start,
                    end: end_time,
                    category: *category,
                    thread_key,
                });
            }
        }

        markers
    }
}

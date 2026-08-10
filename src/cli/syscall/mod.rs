//! CLI policy and diagnostics for Linux blocked-syscall inspection.

mod error;

use std::cell::Cell;

use chronon_process::syscall::{Inspector as ProcessInspector, ReadErrorClass};
use chronon_process::NativeThreadId;

use crate::cli::output::warn_with;

use error::{argument_error_diagnostic, init_error_diagnostic, read_error_diagnostic};

const ACCESS_FAILURE_LIMIT: u8 = 3;

#[derive(Debug, Clone, Copy, PartialEq)]
enum ReadErrorAction {
    Ignore,
    Report,
    AccessDenied,
    Disable,
}

pub(crate) struct Inspector {
    inner: ProcessInspector,
    state: Cell<InspectionState>,
    access_report_threshold: u8,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct InspectionState {
    last_error: Option<ReadErrorAction>,
    consecutive_errors: u8,
    unexpected_warning_emitted: bool,
    access_warning_emitted: bool,
    disabled: bool,
}

impl InspectionState {
    fn after_success(mut self) -> Self {
        self.last_error = None;
        self.consecutive_errors = 0;
        self
    }

    fn after_error(mut self, action: ReadErrorAction, access_report_threshold: u8) -> (Self, bool) {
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

impl Inspector {
    pub(crate) fn for_snapshot(pid: i32) -> Option<Self> {
        // A one-shot dump gets no second chance, so report the first denial.
        Self::new_or_warn(pid, 1)
    }

    pub(crate) fn for_sampling(pid: i32) -> Option<Self> {
        // Continuous sampling rides out transient denials before warning.
        Self::new_or_warn(pid, ACCESS_FAILURE_LIMIT)
    }

    fn new_or_warn(pid: i32, access_report_threshold: u8) -> Option<Self> {
        match ProcessInspector::new(pid) {
            Ok(inner) => Some(Self {
                inner,
                state: Cell::new(InspectionState::default()),
                access_report_threshold,
            }),
            Err(error) if error.is_target_gone() => None,
            Err(error) => {
                warn_with(init_error_diagnostic(error));
                None
            }
        }
    }

    pub(crate) fn describe_blocked_or_warn(
        &self,
        thread_id: NativeThreadId,
        status: chronon::ThreadStatus,
    ) -> Option<String> {
        self.describe_with_capture_or_warn(thread_id, status, None)
    }

    pub(crate) fn describe_with_capture_or_warn(
        &self,
        thread_id: NativeThreadId,
        status: chronon::ThreadStatus,
        captured: Option<chronon_process::syscall::SyscallCapture>,
    ) -> Option<String> {
        if captured.is_none() && status.contains(chronon::ThreadStatus::ON_CPU) {
            return None;
        }
        if self.state.get().disabled {
            return None;
        }

        match self.inner.inspect_with_capture(thread_id, captured) {
            Ok(inspection) => {
                self.state.set(self.state.get().after_success());
                if let Some(error) = inspection.argument_error {
                    warn_with(argument_error_diagnostic(error));
                }
                inspection.description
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
                let state = self.state.get();
                let (next_state, report) = state.after_error(action, self.access_report_threshold);
                self.state.set(next_state);
                if report {
                    warn_with(read_error_diagnostic(error));
                }
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{InspectionState, ReadErrorAction, ACCESS_FAILURE_LIMIT};

    #[test]
    fn reports_once_and_disables_after_a_hard_snapshot_failure() {
        // GIVEN
        let warned = InspectionState {
            last_error: Some(ReadErrorAction::Report),
            consecutive_errors: 1,
            unexpected_warning_emitted: true,
            access_warning_emitted: false,
            disabled: false,
        };

        // WHEN
        let first_failure =
            InspectionState::default().after_error(ReadErrorAction::Report, ACCESS_FAILURE_LIMIT);
        let recovered = warned.after_success();
        let (failed_again, second_report) =
            recovered.after_error(ReadErrorAction::Report, ACCESS_FAILURE_LIMIT);
        let repeated_failure =
            failed_again.after_error(ReadErrorAction::Report, ACCESS_FAILURE_LIMIT);
        let disabled =
            InspectionState::default().after_error(ReadErrorAction::Disable, ACCESS_FAILURE_LIMIT);

        // THEN
        assert_eq!(first_failure, (warned, true));
        assert_eq!(
            recovered,
            InspectionState {
                last_error: None,
                consecutive_errors: 0,
                ..warned
            }
        );
        assert_eq!((failed_again, second_report), (warned, false));
        assert_eq!(
            repeated_failure,
            (
                InspectionState {
                    consecutive_errors: 2,
                    disabled: true,
                    ..warned
                },
                false,
            )
        );
        assert_eq!(
            disabled,
            (
                InspectionState {
                    last_error: Some(ReadErrorAction::Disable),
                    consecutive_errors: 1,
                    disabled: true,
                    ..InspectionState::default()
                },
                true,
            )
        );
    }

    #[test]
    fn requires_consecutive_access_failures_before_disabling() {
        // GIVEN
        let denied_once = InspectionState {
            last_error: Some(ReadErrorAction::AccessDenied),
            consecutive_errors: 1,
            unexpected_warning_emitted: false,
            access_warning_emitted: false,
            disabled: false,
        };

        // WHEN
        let first_denial = InspectionState::default()
            .after_error(ReadErrorAction::AccessDenied, ACCESS_FAILURE_LIMIT);
        let recovered = denied_once.after_success();
        let (denied_twice, second_report) =
            denied_once.after_error(ReadErrorAction::AccessDenied, ACCESS_FAILURE_LIMIT);
        let denied_three_times =
            denied_twice.after_error(ReadErrorAction::AccessDenied, ACCESS_FAILURE_LIMIT);

        // THEN
        assert_eq!(first_denial, (denied_once, false));
        assert_eq!(recovered, InspectionState::default());
        assert_eq!(
            (denied_twice, second_report),
            (
                InspectionState {
                    consecutive_errors: 2,
                    ..denied_once
                },
                false,
            )
        );
        assert_eq!(
            denied_three_times,
            (
                InspectionState {
                    consecutive_errors: ACCESS_FAILURE_LIMIT,
                    access_warning_emitted: true,
                    disabled: true,
                    ..denied_once
                },
                true,
            )
        );
    }

    #[test]
    fn reports_the_first_access_failure_for_a_snapshot() {
        // GIVEN
        let reported = InspectionState {
            last_error: Some(ReadErrorAction::AccessDenied),
            consecutive_errors: 1,
            unexpected_warning_emitted: false,
            access_warning_emitted: true,
            disabled: false,
        };

        // WHEN
        let first_denial = InspectionState::default().after_error(ReadErrorAction::AccessDenied, 1);
        let (denied_twice, second_report) = reported.after_error(ReadErrorAction::AccessDenied, 1);
        let denied_three_times = denied_twice.after_error(ReadErrorAction::AccessDenied, 1);

        // THEN
        assert_eq!(first_denial, (reported, true));
        assert_eq!(
            (denied_twice, second_report),
            (
                InspectionState {
                    consecutive_errors: 2,
                    ..reported
                },
                false,
            )
        );
        assert_eq!(
            denied_three_times,
            (
                InspectionState {
                    consecutive_errors: ACCESS_FAILURE_LIMIT,
                    disabled: true,
                    ..reported
                },
                false,
            )
        );
    }
}

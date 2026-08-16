//! CLI diagnostics for Linux blocked-syscall inspection.

mod error;

use crate::cli::output::warn_with;

use error::{argument_error_diagnostic, init_error_diagnostic, read_error_diagnostic};

pub(crate) fn warn_dump_issue(issue: crate::profiler::dump::SyscallIssue) {
    match issue {
        crate::profiler::dump::SyscallIssue::Initialize(error) => {
            warn_with(init_error_diagnostic(error));
        }
        crate::profiler::dump::SyscallIssue::Read(error) => {
            warn_with(read_error_diagnostic(error));
        }
        crate::profiler::dump::SyscallIssue::Arguments(error) => {
            warn_with(argument_error_diagnostic(error));
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::profiler::dump::{InspectionState, ReadErrorAction, ACCESS_FAILURE_LIMIT};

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

//! How a worker cycle's outcome maps onto `last_error` (what `ctl status` and
//! Settings read) and the menu bar status line, kept in step with each other.

use super::*;

pub(super) fn is_update_failed_error(error: Option<&str>) -> bool {
    error.is_some_and(|error| error.starts_with(UPDATE_FAILED_PREFIX))
}

pub(super) fn is_shortcuts_not_applied_error(error: Option<&str>) -> bool {
    error.is_some_and(|error| error.starts_with(live_shortcuts::NOT_APPLIED))
}

/// Updates `last_error` when automatic tiling starts and returns the status text
/// to show in the menu bar. A failed update installation is unrelated to tiling
/// and survives the automatic resume that follows it; an unapplied shortcut table
/// also stays retained while the previous table remains active.
pub(super) fn automatic_started_status<'a>(
    last_error: &'a mut Option<String>,
    automatic_status: &'a str,
) -> &'a str {
    if is_update_failed_error(last_error.as_deref()) {
        last_error.as_deref().unwrap_or(automatic_status)
    } else {
        if !is_shortcuts_not_applied_error(last_error.as_deref()) {
            *last_error = None;
        }
        automatic_status
    }
}

/// Drops a retained missing-Accessibility error once Accessibility trust is granted,
/// leaving unrelated diagnostics (`Update failed:`, `Shortcuts not applied:`, worker errors)
/// intact.
pub(super) fn clear_accessibility_required_error(last_error: &mut Option<String>) {
    if last_error
        .as_deref()
        .is_some_and(|error| error == permission_guide::required_error())
    {
        *last_error = None;
    }
}

/// Drops a retained window-operation failure when tiling stops: it described the
/// last tiling cycle, so neither the paused menu nor `ctl status` should keep it.
pub(super) fn clear_window_operations_failed_error(last_error: &mut Option<String>) {
    if last_error
        .as_deref()
        .is_some_and(is_window_operations_failed_error)
    {
        *last_error = None;
    }
}

/// Records a worker error that arrived after automatic tiling paused, ignoring
/// routine cancellations caused by pausing or superseding input.
pub(super) fn record_paused_worker_error(
    last_error: &mut Option<String>,
    error: WorkerError,
) -> bool {
    match error {
        WorkerError::Cancelled => false,
        WorkerError::Message(message) => {
            *last_error = Some(message);
            true
        }
    }
}

/// Applies a worker cycle result to `last_error` and returns the status line for
/// the menu bar (`None` hides the status item).
pub(super) fn worker_status_update(
    last_error: &mut Option<String>,
    keep_shortcuts: bool,
    result: Result<usize, &WorkerError>,
) -> Option<String> {
    match result {
        Err(WorkerError::Cancelled) => {
            // Routine cancellation is not a failure: keep any retained status
            // error intact instead of overwriting it or flashing an error. A
            // retained window-operation failure stays in the menu too, so the
            // menu and `ctl status` agree (#694).
            let retained = last_error.as_deref().is_some_and(|error| {
                is_update_failed_error(Some(error)) || is_window_operations_failed_error(error)
            });
            retained.then(|| last_error.clone()).flatten()
        }
        Err(WorkerError::Message(error)) => {
            *last_error = Some(error.clone());
            Some(error.clone())
        }
        Ok(failed) => {
            let keep_update = is_update_failed_error(last_error.as_deref());
            let keep = keep_shortcuts || keep_update;
            if failed > 0 {
                let status = window_operations_failed_status(failed);
                // `ctl status` must report the same partial failure the menu
                // shows (#694); a retained update or shortcut error wins.
                if !keep {
                    *last_error = Some(status.clone());
                }
                return Some(status);
            }
            if !keep {
                *last_error = None;
            }
            if keep_update {
                last_error.clone()
            } else {
                None
            }
        }
    }
}

/// A command refused after running an observation cycle of its own (`ctl move-window` looking
/// once more for a window id it did not know): that cycle was the refresh, so the main loop counts
/// it as one. Otherwise the background retile that follows any command on an idle desk finds
/// nothing new, and its clean result clears the refusal before a client can read it.
pub(super) const fn observed_refusal(
    observed: bool,
    result: &Result<CycleStatus, WorkerError>,
) -> bool {
    observed && matches!(result, Err(WorkerError::Message(_)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_observed_refusal_counts_as_the_refresh_so_no_clean_retile_follows_at_once() {
        let refusal: Result<CycleStatus, WorkerError> =
            Err(WorkerError::Message("No workspace has window 1".into()));
        let mut last_error = None;
        worker_status_update(&mut last_error, false, refusal.as_ref().map(|s| s.failed));
        assert_eq!(last_error.as_deref(), Some("No workspace has window 1"));

        // A `ctl` command is activity, so the fallback refresh runs every second; on a desk
        // idle for a while the last one is older than that.
        let fallback_due = |since_refresh: Duration| {
            refresh_due(
                false,
                false,
                since_refresh >= fallback_refresh_interval(Duration::ZERO),
                true,
            )
        };
        let since_refresh = Duration::from_secs(3);
        assert!(fallback_due(since_refresh));
        // The refusal's own observation resets that clock: the next fallback is a second away.
        let since_refresh = if observed_refusal(true, &refusal) {
            Duration::ZERO
        } else {
            since_refresh
        };
        assert!(!fallback_due(since_refresh));

        // Refusals that observed nothing, and cancellations, leave the schedule alone.
        assert!(!observed_refusal(false, &refusal));
        assert!(!observed_refusal(true, &Err(WorkerError::Cancelled)));
    }

    #[test]
    fn automatic_resume_and_clean_cycles_preserve_update_install_failure() {
        let reason = format!("{UPDATE_FAILED_PREFIX}could not write update receipt");
        let mut last_error = Some(reason.clone());

        let resumed_status = automatic_started_status(
            &mut last_error,
            "Automatic tiling enabled · Workspaces 1 / 6",
        );
        assert_eq!(resumed_status, reason);
        assert_eq!(last_error.as_deref(), Some(reason.as_str()));

        let cycle_status = worker_status_update(&mut last_error, false, Ok(0));
        assert_eq!(cycle_status.as_deref(), Some(reason.as_str()));
        assert_eq!(last_error.as_deref(), Some(reason.as_str()));

        let failed_ops_status = worker_status_update(&mut last_error, false, Ok(2));
        assert_eq!(
            failed_ops_status.as_deref(),
            Some("2 window operations failed")
        );
        assert_eq!(last_error.as_deref(), Some(reason.as_str()));
    }

    #[test]
    fn automatic_start_and_clean_cycles_still_clear_non_update_errors() {
        let mut last_error = Some("Accessibility permission is required".to_owned());
        let status = automatic_started_status(
            &mut last_error,
            "Automatic tiling enabled · Workspaces 1 / 6",
        );
        assert_eq!(status, "Automatic tiling enabled · Workspaces 1 / 6");
        assert_eq!(last_error, None);

        let mut worker_error = Some("Workspace 2 could not restore all of its windows".to_owned());
        assert_eq!(worker_status_update(&mut worker_error, false, Ok(0)), None);
        assert_eq!(worker_error, None);

        let mut shortcuts_error = Some("Shortcuts not applied: conflict".to_owned());
        assert_eq!(
            automatic_started_status(
                &mut shortcuts_error,
                "Automatic tiling enabled · Workspaces 1 / 6",
            ),
            "Automatic tiling enabled · Workspaces 1 / 6"
        );
        assert_eq!(
            shortcuts_error.as_deref(),
            Some("Shortcuts not applied: conflict")
        );
        assert_eq!(
            worker_status_update(&mut shortcuts_error, true, Ok(0)),
            None
        );
        assert_eq!(
            shortcuts_error.as_deref(),
            Some("Shortcuts not applied: conflict")
        );
    }

    #[test]
    fn failed_window_operations_reach_last_error_until_a_clean_cycle() {
        let mut last_error = None;
        assert_eq!(
            worker_status_update(&mut last_error, false, Ok(1)).as_deref(),
            Some("1 window operation failed")
        );
        assert_eq!(last_error.as_deref(), Some("1 window operation failed"));

        assert_eq!(worker_status_update(&mut last_error, false, Ok(0)), None);
        assert_eq!(last_error, None);

        let mut shortcuts_error = Some("Shortcuts not applied: conflict".to_owned());
        assert_eq!(
            worker_status_update(&mut shortcuts_error, true, Ok(3)).as_deref(),
            Some("3 window operations failed")
        );
        assert_eq!(
            shortcuts_error.as_deref(),
            Some("Shortcuts not applied: conflict")
        );
    }

    #[test]
    fn window_operation_failures_are_recognized_and_cleared_when_tiling_stops() {
        assert!(is_window_operations_failed_error(
            &window_operations_failed_status(1)
        ));
        assert!(is_window_operations_failed_error(
            &window_operations_failed_status(12)
        ));
        assert!(!is_window_operations_failed_error(
            "window operation failed"
        ));
        assert!(!is_window_operations_failed_error(
            "Workspace 2 could not restore all of its windows"
        ));

        let mut last_error = None;
        worker_status_update(&mut last_error, false, Ok(1));
        clear_window_operations_failed_error(&mut last_error);
        assert_eq!(last_error, None);

        let reason = format!("{UPDATE_FAILED_PREFIX}could not write update receipt");
        let mut update_error = Some(reason.clone());
        clear_window_operations_failed_error(&mut update_error);
        assert_eq!(update_error.as_deref(), Some(reason.as_str()));
    }

    #[test]
    fn routine_cancellations_keep_a_retained_operation_failure_in_both_surfaces() {
        let mut last_error = None;
        worker_status_update(&mut last_error, false, Ok(2));
        assert_eq!(
            worker_status_update(&mut last_error, false, Err(&WorkerError::Cancelled)).as_deref(),
            Some("2 window operations failed")
        );
        assert_eq!(last_error.as_deref(), Some("2 window operations failed"));
    }

    #[test]
    fn routine_cancellations_preserve_retained_errors_and_never_store_cancelled() {
        let reason = format!("{UPDATE_FAILED_PREFIX}could not write update receipt");
        let mut last_error = Some(reason.clone());

        // Routine cancellation while automatic preserves the retained install failure.
        assert_eq!(
            worker_status_update(&mut last_error, false, Err(&WorkerError::Cancelled)),
            Some(reason.clone())
        );
        assert_eq!(last_error.as_deref(), Some(reason.as_str()));

        // The following clean cycle still retains the install failure.
        assert_eq!(
            worker_status_update(&mut last_error, false, Ok(0)),
            Some(reason.clone())
        );
        assert_eq!(last_error.as_deref(), Some(reason.as_str()));

        // Routine cancellation arriving after pause does not overwrite or populate last_error.
        assert!(!record_paused_worker_error(
            &mut last_error,
            WorkerError::Cancelled
        ));
        assert_eq!(last_error.as_deref(), Some(reason.as_str()));

        let mut empty = None;
        assert_eq!(
            worker_status_update(&mut empty, false, Err(&WorkerError::Cancelled)),
            None
        );
        assert_eq!(empty, None);
        assert!(!record_paused_worker_error(
            &mut empty,
            WorkerError::Cancelled
        ));
        assert_eq!(empty, None);

        // Genuine failures still report and store their error in both states.
        let obs_err = WorkerError::Message("Observation error: unavailable".into());
        assert_eq!(
            worker_status_update(&mut empty, false, Err(&obs_err)),
            Some("Observation error: unavailable".into())
        );
        assert_eq!(empty.as_deref(), Some("Observation error: unavailable"));
        assert!(record_paused_worker_error(
            &mut empty,
            WorkerError::Message("Restore error".into())
        ));
        assert_eq!(empty.as_deref(), Some("Restore error"));
    }

    #[test]
    fn clear_accessibility_required_error_clears_only_permission_required_error() {
        let mut required = Some(permission_guide::required_error());
        clear_accessibility_required_error(&mut required);
        assert_eq!(required, None);

        let update = format!("{UPDATE_FAILED_PREFIX}could not write update receipt");
        let mut retained = Some(update.clone());
        clear_accessibility_required_error(&mut retained);
        assert_eq!(retained.as_deref(), Some(update.as_str()));

        let mut shortcuts = Some("Shortcuts not applied: conflict".to_owned());
        clear_accessibility_required_error(&mut shortcuts);
        assert_eq!(
            shortcuts.as_deref(),
            Some("Shortcuts not applied: conflict")
        );
    }
}

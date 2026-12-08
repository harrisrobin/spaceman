use super::*;

/// Tracks `spaceman ctl debug` requests separately from the batch currently
/// executing on the worker so requests arriving after an intervening input or
/// pause never receive an earlier in-flight snapshot (#548).
#[derive(Default)]
pub(super) struct DebugRequests {
    pending: Vec<ControlRequest>,
    in_flight: Vec<ControlRequest>,
}

impl DebugRequests {
    pub(super) fn push(&mut self, request: ControlRequest) {
        self.pending.push(request);
    }

    pub(super) fn should_dispatch(
        &self,
        worker_busy: bool,
        restoring_or_pending: bool,
        has_pending_inputs: bool,
    ) -> bool {
        !self.pending.is_empty()
            && self.in_flight.is_empty()
            && !worker_busy
            && !restoring_or_pending
            && !has_pending_inputs
    }

    pub(super) fn mark_dispatched(&mut self) {
        debug_assert!(self.in_flight.is_empty());
        self.in_flight = std::mem::take(&mut self.pending);
    }

    pub(super) fn respond_in_flight(&mut self, response: Result<String, String>) {
        for request in self.in_flight.drain(..) {
            request.respond(response.clone());
        }
    }

    pub(super) fn fail_all(&mut self, reason: &str) {
        for request in self.in_flight.drain(..).chain(self.pending.drain(..)) {
            request.respond(Err(reason.to_string()));
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.pending.is_empty() && self.in_flight.is_empty()
    }
}

impl MainThreadAgent {
    pub(super) fn drain_controls(&mut self) {
        while let Ok(request) = self.controls.try_recv() {
            let response = match request.command {
                ControlCommand::Status => Ok(serde_json::json!({
                    "mode": if let Some(intent) = self.exit_intent {
                        intent.mode_label()
                    } else if self.worker.is_restoring_or_pending() {
                        "restoring"
                    } else if self.automatic {
                        "automatic"
                    } else {
                        "paused"
                    },
                    "busy": self.worker.is_busy(),
                    "last_error": self.last_error.as_deref(),
                    "active_workspaces": self.active_workspaces,
                    "capabilities": crate::control::CAPABILITIES,
                })
                .to_string()),
                ControlCommand::Settings => {
                    self.accessibility = macos::accessibility_trusted();
                    Ok(self.snapshot().to_settings_json().to_string())
                }
                ControlCommand::App(ref action) => self.queue_action(action.clone(), "queued"),
                ControlCommand::Open(ref link) => {
                    let ack = format!("opened {}", link.canonical_url());
                    self.queue_action(Action::OpenTarget(link.resolve()), &ack)
                }
                ControlCommand::Debug => {
                    if self.exit_intent.is_some() {
                        request.respond(Err("Spaceman agent is stopping".into()));
                    } else {
                        self.debug_requests.push(request);
                    }
                    continue;
                }
                ControlCommand::Queue(ref action) => self.queue_control_input(action.clone()),
                ControlCommand::Restart if self.worker.is_busy() => {
                    Err("Spaceman is busy; retry restart".into())
                }
                ControlCommand::Restart => self.queue_action(Action::Restart, "restart queued"),
                ControlCommand::Pause if self.automatic => {
                    self.queue_action(Action::Ui(UiAction::ToggleAutomatic), "pause queued")
                }
                ControlCommand::Pause => Ok("already paused".into()),
                ControlCommand::Resume if self.worker.is_restoring_or_pending() => {
                    Err("windows are still being restored".into())
                }
                ControlCommand::Resume if self.automatic => Ok("already automatic".into()),
                ControlCommand::Resume => {
                    self.queue_action(Action::ResumeAutomatic, "resume queued")
                }
                ControlCommand::Quit => {
                    self.queue_action(Action::Ui(UiAction::Quit), "quit queued")
                }
                ControlCommand::RestoreCommandTab => self.restore_command_tab(),
            };
            request.respond(response);
        }
    }

    /// Admits a `spaceman ctl` worker command straight into the input queue,
    /// so its reply says `queued` only when the command really was (#712).
    fn queue_control_input(&mut self, action: WorkerAction) -> Result<String, String> {
        // Input that arrived earlier (shortcuts, the menu) keeps its place ahead.
        self.drain_actions();
        if self.exit_intent.is_some() {
            return Err("Spaceman agent is stopping".into());
        }
        if !self.automatic {
            return Err("automatic tiling is paused".into());
        }
        let ack = action.queued_acknowledgement();
        self.admit_worker_input(QueuedInput::Action(action))
            .map(|()| ack)
            .map_err(Into::into)
    }

    fn queue_action(&self, action: Action, ack: &str) -> Result<String, String> {
        self.actions_sender
            .send(action)
            .map(|()| ack.into())
            .map_err(|_| "Spaceman agent is stopping".into())
    }

    pub(super) fn dispatch_pending_debug(&mut self) {
        if self.debug_requests.is_empty() {
            return;
        }
        if self.exit_intent.is_some() {
            self.fail_pending_debug("Spaceman agent is stopping");
            return;
        }
        if !self.debug_requests.should_dispatch(
            self.worker.is_busy(),
            self.worker.has_pending_initial_restore(),
            !self.pending_inputs.is_empty(),
        ) {
            return;
        }
        if self
            .worker
            .send(WorkerCommand::Debug(macos::outputs().ok()))
        {
            self.debug_requests.mark_dispatched();
        } else {
            self.fail_pending_debug("Spaceman worker is unavailable");
        }
    }

    pub(super) fn respond_pending_debug(&mut self, debug: Option<&RuntimeDebug>) {
        let response = debug
            .ok_or_else(|| "runtime debug state is not ready".to_string())
            .and_then(|debug| serde_json::to_string(debug).map_err(|error| error.to_string()));
        self.debug_requests.respond_in_flight(response);
    }

    pub(super) fn fail_pending_debug(&mut self, reason: &str) {
        self.debug_requests.fail_all(reason);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    fn debug_request() -> (ControlRequest, mpsc::Receiver<Result<String, String>>) {
        ControlRequest::for_test(ControlCommand::Debug)
    }

    #[test]
    fn post_mutation_debug_request_never_coalesces_into_in_flight_batch() {
        let mut queue = DebugRequests::default();
        let (req1, rx1) = debug_request();
        queue.push(req1);
        assert!(queue.should_dispatch(false, false, false));
        queue.mark_dispatched();

        // While req1 is in flight, a second debug arrives after a switch/pause.
        let (req2, rx2) = debug_request();
        queue.push(req2);
        // Must wait until in-flight finishes AND intervening inputs/restores clear.
        assert!(!queue.should_dispatch(true, false, false));
        assert!(!queue.should_dispatch(false, false, false));

        // First result answers ONLY req1; req2 remains pending for a fresh dispatch.
        queue.respond_in_flight(Ok(r#"{"before":true}"#.into()));
        assert_eq!(rx1.try_recv().unwrap(), Ok(r#"{"before":true}"#.into()));
        assert!(rx2.try_recv().is_err());

        // Still yields to pending inputs and restores.
        assert!(!queue.should_dispatch(false, false, true));
        assert!(!queue.should_dispatch(false, true, false));
        assert!(queue.should_dispatch(false, false, false));

        queue.mark_dispatched();
        queue.respond_in_flight(Ok(r#"{"after":true}"#.into()));
        assert_eq!(rx2.try_recv().unwrap(), Ok(r#"{"after":true}"#.into()));
        assert!(queue.is_empty());
    }

    #[test]
    fn fail_all_drains_both_in_flight_and_pending_debug_requests() {
        let mut queue = DebugRequests::default();
        let (req1, rx1) = debug_request();
        let (req2, rx2) = debug_request();
        queue.push(req1);
        queue.mark_dispatched();
        queue.push(req2);

        queue.fail_all("Spaceman agent is stopping");
        assert_eq!(
            rx1.try_recv().unwrap(),
            Err("Spaceman agent is stopping".into())
        );
        assert_eq!(
            rx2.try_recv().unwrap(),
            Err("Spaceman agent is stopping".into())
        );
        assert!(queue.is_empty());
    }

    #[test]
    fn debug_dispatches_between_restore_retries_without_losing_retry_state() {
        let (tx, rx) = mpsc::channel();
        let mut worker = WorkerDispatch::new(tx);
        // Simulate pause -> RestoreAll -> partial restore leaving RestoreRetryDue.
        assert!(worker.send_restore());
        let _ = rx.try_recv().expect("restore sent");
        worker.defer_restore_retry();
        assert!(!worker.is_busy());
        assert!(!worker.has_pending_initial_restore());
        assert!(worker.is_restoring());

        let mut queue = DebugRequests::default();
        let (req, resp_rx) = debug_request();
        queue.push(req);
        assert!(queue.should_dispatch(
            worker.is_busy(),
            worker.has_pending_initial_restore(),
            false,
        ));
        assert!(worker.send(WorkerCommand::Debug(None)));
        queue.mark_dispatched();
        assert!(matches!(rx.try_recv(), Ok(WorkerCommand::Debug(None))));

        worker.finish_command();
        queue.respond_in_flight(Ok(r#"{"parked":1}"#.into()));
        assert_eq!(resp_rx.try_recv().unwrap(), Ok(r#"{"parked":1}"#.into()));
        // RestoreRetryDue stays intact so the next timer tick retries restoration.
        assert!(worker.is_restoring());
        assert!(!worker.is_busy());
    }
}

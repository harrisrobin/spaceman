use super::*;

enum MoveWindowOutcome {
    Moved(CycleStatus),
    Retired(CycleStatus),
}

impl<B: WorkspaceBackend> WorkspaceRuntime<B> {
    pub(in crate::app) fn move_focused(
        &mut self,
        target: WorkspaceId,
        outputs: macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Result<CycleStatus, WorkerError> {
        // The window a focus command just targeted, though Accessibility may
        // still report the one focus left (#397).
        let window = self
            .current_focus()
            .ok_or("Focused window is unavailable")?;
        self.move_window_with_focus(
            window,
            target,
            true,
            outputs,
            cancelled,
            CommandOrigin::Explicit,
        )
    }

    pub(in crate::app) fn move_focused_follow(
        &mut self,
        target: WorkspaceId,
        outputs: macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Result<CycleStatus, WorkerError> {
        // The window a focus command just targeted, though Accessibility may
        // still report the one focus left (#397).
        let window = self
            .current_focus()
            .ok_or("Focused window is unavailable")?;
        let was_visible = self.is_visible(target, &outputs);
        let moved = self.move_window_with_focus(
            window.clone(),
            target,
            false,
            outputs.clone(),
            cancelled,
            CommandOrigin::Explicit,
        )?;
        if was_visible {
            return Ok(moved);
        }
        self.workspaces.remember_focus(target, &window);
        let mut switched = self.switch_with(
            target,
            outputs,
            cancelled,
            RepeatSwitch::KeepFocus,
            CommandOrigin::Explicit,
        )?;
        switched.failed += moved.failed;
        Ok(switched)
    }

    pub(in crate::app) fn move_app(
        &mut self,
        bundle_id: &str,
        target: WorkspaceId,
        outputs: macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Result<CycleStatus, WorkerError> {
        let mut windows = self.windows_for_bundle(bundle_id);
        if windows.is_empty() {
            self.cycle(outputs.clone(), cancelled)?;
            windows = self.windows_for_bundle(bundle_id);
        }
        let focused_before = self.backend.focused_window();
        let frontmost_before = self.backend.frontmost_application();
        let focused_is_child_dialog = focused_before.as_ref().is_some_and(|focused| {
            !windows.contains(focused)
                && windows.iter().any(|w| w.app == focused.app)
                && self.workspaces.workspace_of_any(focused).is_none()
                && !self.workspaces.scratchpad().contains(focused)
                && !self.workspaces.is_pinned(focused)
        });
        let dialog_display_before = if focused_is_child_dialog {
            focused_before
                .as_ref()
                .and_then(|focused| self.display_containing_modal(focused, &outputs))
        } else {
            None
        };
        let focused_source = focused_before
            .as_ref()
            .and_then(|focused| {
                if windows.contains(focused) {
                    return self.workspaces.workspace_of_any(focused);
                }
                if !focused_is_child_dialog {
                    return None;
                }
                let visible_sources: Vec<WorkspaceId> = windows
                    .iter()
                    .filter(|w| !self.stays_on_screen(w))
                    .filter_map(|w| self.workspaces.workspace_of_any(w))
                    .filter(|&ws| ws != target && self.is_visible(ws, &outputs))
                    .collect();
                dialog_display_before
                    .and_then(|display| {
                        visible_sources
                            .iter()
                            .copied()
                            .find(|&ws| output_for(&self.workspaces, ws, &outputs) == display)
                    })
                    .or_else(|| visible_sources.first().copied())
            })
            .filter(|source| *source != target);
        let mut status: Option<CycleStatus> = None;
        let mut retired_failed = 0;
        let mut refused = None;
        for window in windows {
            let outcome = match self.move_window_outcome(
                window,
                target,
                false,
                true,
                None,
                outputs.clone(),
                cancelled,
                CommandOrigin::Passive,
            ) {
                Ok(outcome) => outcome,
                Err(error) => {
                    // Windows already moved stay moved, so focus still has
                    // to leave the one parked off screen (#688).
                    refused = Some(error);
                    break;
                }
            };
            match outcome {
                MoveWindowOutcome::Moved(mut moved) => {
                    moved.failed += status.map_or(retired_failed, |earlier| earlier.failed);
                    retired_failed = 0;
                    status = Some(moved);
                }
                MoveWindowOutcome::Retired(mut retired) => {
                    if let Some(earlier) = status.take() {
                        retired.failed += earlier.failed;
                        retired.hud = earlier.hud;
                        status = Some(retired);
                    } else {
                        retired_failed += retired.failed;
                    }
                }
            }
        }
        if status.is_some()
            && !self.is_visible(target, &outputs)
            && let (Some(focused), Some(source)) = (focused_before, focused_source)
            && self.is_visible(source, &outputs)
        {
            let should_handoff = if focused_is_child_dialog {
                let mut server_frames = None;
                let dialog_display_now = self.display_containing_modal(&focused, &outputs);
                let moved_off_screen =
                    dialog_display_before.is_some() && dialog_display_now.is_none();
                let on_screen_sibling_display = dialog_display_now.is_some_and(|display| {
                    self.has_visible_unhidden_window_of_app_on_display_cached(
                        &focused.app,
                        None,
                        display,
                        &mut server_frames,
                        &outputs,
                    )
                });
                let source_output = output_for(&self.workspaces, source, &outputs);
                let source_emptied_of_app = !self
                    .has_visible_unhidden_window_of_app_on_display_cached(
                        &focused.app,
                        None,
                        source_output,
                        &mut server_frames,
                        &outputs,
                    );
                moved_off_screen || (source_emptied_of_app && !on_screen_sibling_display)
            } else {
                !self.stays_on_screen(&focused)
                    && (refused.is_none()
                        || self.workspaces.workspace_of_any(&focused) == Some(target))
            };
            if should_handoff {
                self.handoff_focus_after_park(
                    source,
                    &focused,
                    frontmost_before,
                    &outputs,
                    CommandOrigin::Passive,
                );
                self.persist_workspace_state_if_changed()?;
            }
        }
        if let Some(error) = refused {
            return Err(error);
        }
        status
            .ok_or_else(|| WorkerError::Message(format!("No managed window found for {bundle_id}")))
    }

    /// Every window of the bundle Spaceman owns: its tiles, then its floats.
    fn windows_for_bundle(&self, bundle_id: &str) -> Vec<crate::PhysicalWindowId> {
        let mut floating: Vec<_> = self
            .workspaces
            .floating_entries()
            .map(|(window, _)| window.clone())
            .collect();
        floating.sort();
        WorkspaceId::all_slots()
            .flat_map(|workspace| self.workspaces.engine(workspace).bound_windows())
            .chain(floating)
            .filter(|window| self.bundle_id(&window.app) == Some(bundle_id))
            .collect()
    }

    pub(in crate::app) fn move_window(
        &mut self,
        window: crate::PhysicalWindowId,
        target: WorkspaceId,
        outputs: macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Result<CycleStatus, WorkerError> {
        self.move_window_with_drop(window, target, None, outputs, cancelled)
    }

    pub(in crate::app) fn move_window_with_drop(
        &mut self,
        window: crate::PhysicalWindowId,
        target: WorkspaceId,
        drop: Option<super::super::commands::CrossDisplayDrop>,
        outputs: macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Result<CycleStatus, WorkerError> {
        match self.move_window_outcome(
            window,
            target,
            true,
            true,
            drop,
            outputs,
            cancelled,
            CommandOrigin::Passive,
        )? {
            MoveWindowOutcome::Moved(status) | MoveWindowOutcome::Retired(status) => Ok(status),
        }
    }

    /// A keyboard or `ctl` move of `window` (a directional move off the
    /// workspace edge): focus follows it onto a workspace on screen elsewhere
    /// and Mouse follows focus applies, unlike a drag or the setup tour (#517).
    pub(in crate::app) fn move_window_explicit(
        &mut self,
        window: crate::PhysicalWindowId,
        target: WorkspaceId,
        outputs: macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Result<CycleStatus, WorkerError> {
        self.move_window_with_focus(
            window,
            target,
            true,
            outputs,
            cancelled,
            CommandOrigin::Explicit,
        )
    }

    /// `ctl move-window`: moves the window with `window_id`, focused or not, shown or parked,
    /// to `workspace` without switching any display. A number names the workspace on the
    /// window's own display, or on `display`. Unless `follow`, focus stays where it is: only a
    /// focused window leaving the screen hands focus on, as any move does. With `follow`, focus
    /// follows it onto a workspace on screen, as the Desk Switcher's move does. The pointer
    /// never moves (`Passive`), as with the Desk Switcher.
    pub(in crate::app) fn move_window_by_id(
        &mut self,
        window_id: u32,
        workspace: WorkspaceId,
        display: Option<String>,
        follow: bool,
        outputs: macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Result<CycleStatus, WorkerError> {
        let window = match self.managed_window(window_id) {
            Some(window) => window,
            None => {
                self.cycle(outputs.clone(), cancelled)?;
                self.managed_window(window_id)
                    .ok_or_else(|| format!("No workspace has window {window_id}"))?
            }
        };
        let target = match display {
            Some(display) => self.workspace_on_display(workspace, &display, &outputs)?,
            None => self.workspace_on_window_display(&window, workspace, &outputs),
        };
        match self.move_window_outcome(
            window,
            target,
            true,
            follow,
            None,
            outputs,
            cancelled,
            CommandOrigin::Passive,
        )? {
            MoveWindowOutcome::Moved(status) | MoveWindowOutcome::Retired(status) => Ok(status),
        }
    }

    /// The tiled or floating window with this window id, on any workspace.
    fn managed_window(&self, window_id: u32) -> Option<crate::PhysicalWindowId> {
        WorkspaceId::all_slots()
            .flat_map(|workspace| self.workspaces.windows(workspace))
            .find(|window| window.window_id == window_id)
    }

    fn move_window_with_focus(
        &mut self,
        window: crate::PhysicalWindowId,
        target: WorkspaceId,
        handoff_focus: bool,
        outputs: macos::DisplayOutputs,
        cancelled: &AtomicBool,
        origin: CommandOrigin,
    ) -> Result<CycleStatus, WorkerError> {
        match self.move_window_outcome(
            window,
            target,
            handoff_focus,
            true,
            None,
            outputs,
            cancelled,
            origin,
        )? {
            MoveWindowOutcome::Moved(status) | MoveWindowOutcome::Retired(status) => Ok(status),
        }
    }

    /// `focus_follows`: whether keyboard focus follows `window` onto a target workspace on
    /// screen. A window that already had focus keeps it either way.
    #[allow(clippy::too_many_arguments)]
    fn move_window_outcome(
        &mut self,
        window: crate::PhysicalWindowId,
        target: WorkspaceId,
        handoff_focus: bool,
        focus_follows: bool,
        drop: Option<super::super::commands::CrossDisplayDrop>,
        outputs: macos::DisplayOutputs,
        cancelled: &AtomicBool,
        origin: CommandOrigin,
    ) -> Result<MoveWindowOutcome, WorkerError> {
        self.ensure_managed_workspace(target)?;
        let source = if let Some(source) = self.workspaces.workspace_of_any(&window) {
            source
        } else {
            self.cycle(outputs.clone(), cancelled)?;
            self.workspaces
                .workspace_of_any(&window)
                .ok_or("Window is not managed by Spaceman")?
        };
        if source == target {
            return Ok(MoveWindowOutcome::Moved(self.status(0, &outputs)));
        }
        let reported = self.backend.focused_window();
        let was_direct_focus = self.effective_focus(reported.clone()).as_ref() == Some(&window);
        let frontmost_before = self.backend.frontmost_application();
        let is_floating = self.workspaces.floating_workspace_of(&window).is_some();
        if is_floating {
            self.settle_pending_summon_for_move(&window);
        }
        let source_output = output_for(&self.workspaces, source, &outputs);
        let target_output = output_for(&self.workspaces, target, &outputs);
        let window_output = if is_floating {
            self.window_display_output(&window, &outputs)
                .unwrap_or(source_output)
        } else {
            source_output
        };
        let target_is_active = self.is_visible(target, &outputs);
        if !target_is_active {
            let parked = if window_output == target_output {
                self.park_window(&window, target_output, &outputs)
            } else {
                self.park_window_across(&window, window_output, target_output, &outputs)
            };
            if parked == macos::ApplyOutcome::Gone
                && self.retire_confirmed_gone_window(source, &window)
            {
                let mut failed = 0;
                if !is_floating && self.is_visible(source, &outputs) {
                    failed += self
                        .layout_workspace(source, source_output, cancelled)
                        .failed;
                }
                self.persist_workspace_state_if_changed()?;
                return Ok(MoveWindowOutcome::Retired(self.status(failed, &outputs)));
            }
            if !matches!(parked, macos::ApplyOutcome::Applied) {
                return Err("Window could not be parked in the target workspace".into());
            }
        }
        if is_floating {
            self.workspaces.own_floating(window.clone(), target);
        } else {
            // Its group may show another tab where it was before it gets there (#759).
            self.note_departed_tile(&window, source);
            let source_canvas = self.layout_settings(source_output).canvas();
            let target_canvas = self.layout_settings(target_output).canvas();
            self.workspaces
                .move_window_with(
                    &window,
                    target,
                    self.config.layout(),
                    source_canvas,
                    target_canvas,
                )
                .ok_or("Window could not be moved")?;
            if let Some(ref drop) = drop
                && !self.workspaces.deck(target).is_monocle()
            {
                super::super::commands::apply_cross_display_drop(
                    self.workspaces.engine_mut(target),
                    &window,
                    drop,
                );
            }
            if drop.is_some() && target_is_active {
                self.exact_spacing_workspaces.insert(target);
            }
        }
        self.clear_fullscreen_restore_if_inactive(source);
        self.clear_relocation_evidence(source, target, &window);
        self.note_hand_move(&window, source, target);
        if !target_is_active {
            self.clear_recently_restored_if_hidden(&window.app, &outputs);
        }
        let mut failed = 0;
        if !is_floating && self.is_visible(source, &outputs) {
            let layout = self.layout_workspace(source, source_output, cancelled);
            failed += layout.failed;
        }
        if !target_is_active && !self.stays_on_screen(&window) {
            let child_dialog_focused = !was_direct_focus
                && reported.as_ref().is_some_and(|focused| {
                    if focused == &window
                        || focused.app != window.app
                        || self.workspaces.workspace_of_any(focused).is_some()
                        || self.workspaces.scratchpad().contains(focused)
                        || self.workspaces.is_pinned(focused)
                    {
                        return false;
                    }
                    let belongs_to_visible_sibling_on_same_display = self
                        .display_containing_modal(focused, &outputs)
                        .is_some_and(|display| {
                            self.has_visible_unhidden_window_of_app_on_display(
                                &window.app,
                                Some(&window),
                                display,
                                &outputs,
                            )
                        });
                    !belongs_to_visible_sibling_on_same_display
                });
            let was_focused = was_direct_focus || child_dialog_focused;
            let departing = if child_dialog_focused {
                reported.as_ref().unwrap_or(&window)
            } else {
                &window
            };
            if handoff_focus && was_focused && self.is_visible(source, &outputs) {
                self.handoff_focus_after_park(
                    source,
                    departing,
                    frontmost_before,
                    &outputs,
                    origin,
                );
            } else {
                self.guard_departure(Some(departing.clone()), Some(window.app.clone()));
            }
        }
        if target_is_active {
            let was_parked = self.parked.contains_key(&window);
            if was_parked {
                if is_floating && let Some(&recovery) = self.parked.get(&window) {
                    let displays: Vec<_> = outputs.frames().collect();
                    let recovery_output =
                        Self::display_for_frame(recovery, &displays).unwrap_or(source_output);
                    if recovery_output != target_output {
                        let relocated = super::super::move_workspace::translate_frame_to_output(
                            recovery,
                            recovery_output,
                            target_output,
                        );
                        let _: bool = self.record_recovery(&window, relocated);
                    }
                }
                let outcome = self.restore_window(&window);
                if !self.backend.confirms_set_aside(&window)
                    && (matches!(outcome, macos::ApplyOutcome::Applied)
                        || (matches!(outcome, macos::ApplyOutcome::Unavailable)
                            && !self.inaccessible_since.contains_key(&window)))
                {
                    self.note_restored_app(window.app.clone(), target_output);
                    let mut rescue_apps = HashMap::new();
                    rescue_apps.insert(window.app.clone(), target_output);
                    self.prune_parked_app_dialogs(Some(&outputs));
                    self.clear_departure_guard_for_returning_apps(&rescue_apps);
                    let mut rescued = HashSet::new();
                    failed +=
                        self.rescue_offscreen_app_windows(&rescue_apps, &outputs, &mut rescued);
                }
                if !matches!(
                    outcome,
                    macos::ApplyOutcome::Applied | macos::ApplyOutcome::Gone
                ) {
                    failed += 1;
                }
            } else if source_output != target_output {
                self.clear_recently_restored_if_hidden(&window.app, &outputs);
            }
            if !is_floating {
                let layout = self.layout_workspace(target, target_output, cancelled);
                failed += layout.failed;
            } else if !was_parked
                && window_output != target_output
                && !self.carry_floating_window(&window, window_output, target_output)
            {
                failed += 1;
            }
            if (focus_follows || was_direct_focus) && !self.backend.confirms_set_aside(&window) {
                if self.request_focus(&window, [reported]) {
                    if !is_floating && self.workspaces.deck(target).is_monocle() {
                        self.workspaces.remember_focus(target, &window);
                    }
                    // Focus followed the window to the workspace on screen
                    // elsewhere; Option+Tab goes back to where it came from.
                    self.record_focused_workspace(target);
                    let frame = self.focus_window_frame(&window, target, target_output);
                    let target_display_id = outputs
                        .resolve(self.workspaces.assignment(target))
                        .id
                        .as_str();
                    self.follow_pointer_to(
                        origin,
                        target_display_id,
                        target_output,
                        frame,
                        &outputs,
                    );
                } else {
                    log_event!("move focus follow failed for {:?}", window);
                }
            }
        }
        self.persist_workspace_state_if_changed()?;
        let mut status = self.status(failed, &outputs);
        status.hud = Some(self.hud_for(target, UiHudKind::Moved, None, &outputs));
        Ok(MoveWindowOutcome::Moved(status))
    }

    /// Hands keyboard focus to a remaining visible window on `source` after
    /// `moved` was parked on an inactive workspace, so focus never stays
    /// stranded on the off-screen window (#323). When `source` is now empty,
    /// focus stays suppressed on `moved` so focus-follow does not snap back.
    /// A window the user minimized or hid is not a remaining window: focusing
    /// it, as the remembered float, would bring it back (#743).
    fn handoff_focus_after_park(
        &mut self,
        source: WorkspaceId,
        moved: &crate::PhysicalWindowId,
        frontmost_before: Option<AppInstanceId>,
        outputs: &macos::DisplayOutputs,
        origin: CommandOrigin,
    ) {
        let remaining = self.shown_focus_candidates(source);
        if remaining.is_empty() {
            self.guard_departure(Some(moved.clone()), Some(moved.app.clone()));
            return;
        }
        let outcome = self.focus_workspace_entry(
            source,
            &remaining,
            Some(moved.clone()),
            frontmost_before.or_else(|| Some(moved.app.clone())),
            false,
        );
        if let WorkspaceFocusOutcome::Focused(ref next) = outcome {
            if self.workspaces.deck(source).is_monocle() {
                self.workspaces.remember_focus(source, next);
            }
            let source_output = output_for(&self.workspaces, source, outputs);
            self.follow_pointer_for_workspace(origin, source, source_output, outcome, outputs);
        }
    }

    /// A floating window has no tile to carry it, so moving it to a workspace
    /// on screen on another display moves it there directly, keeping its size
    /// and its place relative to the display. A window already there stays.
    pub(in crate::app) fn carry_floating_window(
        &mut self,
        window: &crate::PhysicalWindowId,
        from: crate::Rect,
        to: crate::Rect,
    ) -> bool {
        let frame = match self.backend.frame(window) {
            Ok(frame) => self.backend.window_server_frame(window).unwrap_or(frame),
            Err(macos::WindowAccessError::Gone) => return true,
            Err(macos::WindowAccessError::Unavailable) => return false,
        };
        if to.contains_center(frame) {
            return true;
        }
        let target = super::super::move_workspace::translate_frame_to_output(frame, from, to);
        let outcome = self.backend.set_position(window, target);
        log_event!(
            "move floating: {:?} to {:?} ({:?})",
            window,
            target,
            outcome
        );
        matches!(
            outcome,
            macos::ApplyOutcome::Applied | macos::ApplyOutcome::Gone
        )
    }
}

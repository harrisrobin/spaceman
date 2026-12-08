//! Runtime coordination for `settings.per_display_workspaces` (independent `1–10` workspaces
//! on each connected display) and focused empty-display window adoption.

use super::super::commands::CommandOrigin;
use super::super::switching::RepeatSwitch;
use super::*;

fn pool_for_display_in(
    workspaces: &Workspaces,
    display_id: &str,
    outputs: &macos::DisplayOutputs,
) -> usize {
    if display_id == outputs.main().id {
        return 0;
    }
    let preferred = DisplaySelector::Preferred(display_id.to_owned());
    workspaces
        .pool_for_selector(&preferred)
        .or_else(|| {
            outputs
                .secondary()
                .filter(|secondary| secondary.id == display_id)
                .and_then(|_| workspaces.pool_for_selector(&DisplaySelector::Secondary))
        })
        .unwrap_or(0)
}

impl<B: WorkspaceBackend> WorkspaceRuntime<B> {
    pub(in crate::app) fn disable_per_display_pools(
        &mut self,
        outputs: Option<&macos::DisplayOutputs>,
        config: &Config,
    ) {
        if !self.workspaces.is_per_display() {
            return;
        }
        for pool in 1..=WorkspaceId::EXTRA_DISPLAY_POOLS {
            self.rehome_pool(pool, outputs.map(|out| out.main().frame));
        }
        self.workspaces
            .set_per_display_with(false, |ws| config.workspace_monitor_or_default(ws));
    }

    /// Synchronizes per-display workspace pools with `outputs`, rehoming windows from any
    /// unplugged secondary display (or a display that became `main`, such as clamshell mode)
    /// onto `Main`'s `1–10` so parked windows are never stranded or split across two pools.
    pub(in crate::app) fn sync_display_pools(&mut self, outputs: &macos::DisplayOutputs) {
        if !self.config.per_display_workspaces() {
            if self.workspaces.is_per_display() {
                let named: HashSet<_> = self.config.named_workspaces().collect();
                self.workspaces
                    .retain_named(|workspace| named.contains(&workspace));
                let config = self.config.clone();
                self.disable_per_display_pools(Some(outputs), &config);
                config.configure_workspaces(&mut self.workspaces);
            }
            return;
        }
        if !self.workspaces.is_per_display() {
            self.workspaces.set_per_display(true);
        }
        if let Some(first) = WorkspaceId::for_pool(1, 1)
            && self.workspaces.is_enabled(first)
            && self.workspaces.assignment(first) == &DisplaySelector::Secondary
        {
            if let Some(secondary) = outputs.secondary() {
                let to = DisplaySelector::Preferred(secondary.id.clone());
                self.workspaces
                    .upgrade_pool_selector(1, &DisplaySelector::Secondary, to.clone());
                self.workspaces.seed_display_front(&secondary.id, &to);
            } else {
                self.rehome_disconnected_pool(1, outputs);
            }
        }
        for pool in 1..=WorkspaceId::EXTRA_DISPLAY_POOLS {
            let Some(first) = WorkspaceId::for_pool(pool, 1) else {
                continue;
            };
            if !self.workspaces.is_enabled(first) {
                continue;
            }
            let selector = self.workspaces.assignment(first).clone();
            let still_non_main = outputs
                .resolve_exact(&selector)
                .is_some_and(|display| !display.is_main);
            if !still_non_main {
                self.rehome_disconnected_pool(pool, outputs);
            }
        }
        for display in outputs.displays().iter().filter(|display| !display.is_main) {
            if !self.scope.manages_selector(&outputs.selector_for(display)) {
                continue;
            }
            let selector = DisplaySelector::Preferred(display.id.clone());
            if self.workspaces.pool_for_selector(&selector).is_none()
                && self.workspaces.claim_free_pool(selector.clone()).is_some()
            {
                self.workspaces.seed_display_front(&display.id, &selector);
            }
        }
    }

    fn rehome_disconnected_pool(&mut self, pool: usize, outputs: &macos::DisplayOutputs) {
        self.rehome_pool(pool, Some(outputs.main().frame));
    }

    fn rehome_pool(&mut self, pool: usize, main_output: Option<crate::Rect>) {
        let moved = self
            .workspaces
            .rehome_pool_to_main(pool, self.config.layout());
        for (window, source, target) in moved {
            self.clear_relocation_evidence(source, target, &window);
            if let (Some(&recovery), Some(main_frame)) = (self.parked.get(&window), main_output) {
                let clamped = crate::geometry::onto_displays(recovery, &[], main_frame);
                let _: bool = self.record_recovery(&window, clamped);
            }
        }
        for number in 1..=WorkspaceId::NUMBERED_COUNT as u8 {
            if let (Some(source), Ok(target)) = (
                WorkspaceId::for_pool(pool, number),
                WorkspaceId::new(number),
            ) {
                let apps = std::mem::take(&mut self.known_apps[source.index()]);
                self.known_apps[target.index()].extend(apps);
                self.frame_state[source.index()].clear();
                self.space_transition
                    .departed_layouts
                    .forget_workspace(source);
                self.focus.rehome_workspace(source, target);
            }
        }
        self.workspaces.disable_pool(pool);
        self.reconcile_mru();
    }

    pub(in crate::app) fn pool_for_display(
        &self,
        display_id: &str,
        outputs: &macos::DisplayOutputs,
    ) -> usize {
        pool_for_display_in(&self.workspaces, display_id, outputs)
    }

    pub(in crate::app) fn workspace_for_display(
        &self,
        workspace: WorkspaceId,
        display_id: &str,
        outputs: &macos::DisplayOutputs,
    ) -> WorkspaceId {
        if !self.config.per_display_workspaces() || workspace.pool() != Some(0) {
            return workspace;
        }
        match workspace.number() {
            Some(number) => {
                WorkspaceId::for_pool(self.pool_for_display(display_id, outputs), number)
                    .unwrap_or(workspace)
            }
            None => workspace,
        }
    }

    pub(in crate::app) fn workspace_for_known_frame(
        per_display: bool,
        workspaces: &Workspaces,
        outputs: Option<&macos::DisplayOutputs>,
        workspace: WorkspaceId,
        frame: crate::Rect,
    ) -> WorkspaceId {
        if !per_display || workspace.pool() != Some(0) {
            return workspace;
        }
        let Some(outputs) = outputs else {
            return workspace;
        };
        let Some(number) = workspace.number() else {
            return workspace;
        };
        let center = super::super::commands::rect_center(frame);
        let display = outputs.display_at(center).unwrap_or_else(|| outputs.main());
        let pool = pool_for_display_in(workspaces, &display.id, outputs);
        WorkspaceId::for_pool(pool, number).unwrap_or(workspace)
    }

    pub(in crate::app) fn resolve_switch_workspace(
        &mut self,
        workspace: WorkspaceId,
        outputs: &macos::DisplayOutputs,
    ) -> WorkspaceId {
        if !self.config.per_display_workspaces() || workspace.pool() != Some(0) {
            return workspace;
        }
        let visible = self.visible_workspaces(outputs);
        match self.focused_visible_workspace(&visible, outputs) {
            Ok((resolved, _)) => {
                self.workspace_for_display(workspace, &resolved.display_id, outputs)
            }
            Err(_) => workspace,
        }
    }

    /// `ctl switch-target N`: N names the focused display's workspace, as `ctl switch N` does.
    /// With a window or slot, the display whose workspace N holds it wins, so a client can
    /// reach a tile on any display; one found nowhere keeps the focused display's workspace.
    /// With `--display`, N is that display's workspace ([`Self::workspace_on_display`]).
    pub(in crate::app) fn resolve_switch_target(
        &mut self,
        workspace: WorkspaceId,
        target: Option<crate::window_mru::SwitchWindowTarget>,
        display: Option<&str>,
        from_control: bool,
        outputs: &macos::DisplayOutputs,
    ) -> Result<WorkspaceId, WorkerError> {
        if let Some(display) = display {
            return self.workspace_on_display(workspace, display, outputs);
        }
        if !from_control || !self.config.per_display_workspaces() || workspace.pool() != Some(0) {
            return Ok(workspace);
        }
        let focused = self.resolve_switch_workspace(workspace, outputs);
        let (Some(target), Some(number)) = (target, workspace.number()) else {
            return Ok(focused);
        };
        if self.switch_target_window(focused, target).is_some() {
            return Ok(focused);
        }
        Ok((0..=WorkspaceId::EXTRA_DISPLAY_POOLS)
            .filter_map(|pool| WorkspaceId::for_pool(pool, number))
            .find(|candidate| {
                self.workspaces.is_enabled(*candidate)
                    && self.switch_target_window(*candidate, target).is_some()
            })
            .unwrap_or(focused))
    }

    /// `ctl switch-target --display` and `ctl move-window --display`: `workspace` on the
    /// display with this id (as `ctl debug` reports it). With per-display workspaces a number
    /// names that display's own workspace, even an empty one; any other workspace must already
    /// live there.
    pub(in crate::app) fn workspace_on_display(
        &self,
        workspace: WorkspaceId,
        display_id: &str,
        outputs: &macos::DisplayOutputs,
    ) -> Result<WorkspaceId, WorkerError> {
        let display = outputs
            .displays()
            .iter()
            .find(|display| display.id == display_id)
            .ok_or_else(|| format!("Display {display_id} is not connected"))?;
        let scoped = self.workspace_for_display(workspace, &display.id, outputs);
        if outputs.resolve(self.workspaces.assignment(scoped)).id != display.id {
            return Err(format!("Workspace {workspace} is not on display {display_id}").into());
        }
        Ok(scoped)
    }

    /// `ctl move-window N`: with per-display workspaces, N names the workspace on the display
    /// `window` is on: where a float on screen sits, or else its workspace's display.
    pub(in crate::app) fn workspace_on_window_display(
        &mut self,
        window: &crate::PhysicalWindowId,
        workspace: WorkspaceId,
        outputs: &macos::DisplayOutputs,
    ) -> WorkspaceId {
        if !self.config.per_display_workspaces() || workspace.pool() != Some(0) {
            return workspace;
        }
        let Some(owner) = self.workspaces.workspace_of_any(window) else {
            return workspace;
        };
        if self.workspaces.floating_workspace_of(window).is_some()
            && self.is_visible(owner, outputs)
            && let Some(out) = self.window_display_output(window, outputs)
            && let Some(display) = outputs.displays().iter().find(|d| d.frame == out)
        {
            return self.workspace_for_display(workspace, &display.id, outputs);
        }
        let display_id = &outputs.resolve(self.workspaces.assignment(owner)).id;
        self.workspace_for_display(workspace, display_id, outputs)
    }

    pub(in crate::app) fn resolve_move_workspace(
        &mut self,
        workspace: WorkspaceId,
        outputs: &macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> WorkspaceId {
        if !self.config.per_display_workspaces() || workspace.pool() != Some(0) {
            return workspace;
        }
        let Some(window) = self.current_focus() else {
            return workspace;
        };
        if self.workspaces.workspace_of_any(&window).is_none()
            && let Err(error) = self.cycle(outputs.clone(), cancelled)
        {
            log_event!("move: refresh before resolving failed: {error}");
        }
        if self.workspaces.floating_workspace_of(&window).is_some()
            && let Some(out) = self.window_display_output(&window, outputs)
            && let Some(display) = outputs.displays().iter().find(|d| d.frame == out)
        {
            return self.workspace_for_display(workspace, &display.id, outputs);
        }
        if let Some(owner) = self.workspaces.workspace_of_any(&window) {
            let display_id = &outputs.resolve(self.workspaces.assignment(owner)).id;
            return self.workspace_for_display(workspace, display_id, outputs);
        }
        self.resolve_switch_workspace(workspace, outputs)
    }

    pub(in crate::app) fn resolve_route_workspace(
        &mut self,
        target: WorkspaceId,
        window_frame: crate::Rect,
        visible: &[ResolvedWorkspace],
        outputs: &macos::DisplayOutputs,
    ) -> WorkspaceId {
        if !self.config.per_display_workspaces() || target.pool() != Some(0) {
            return target;
        }
        if let Some(choice) = self.focus.empty_choice()
            && let Some(resolved) = visible.iter().find(|r| r.workspace == choice.workspace)
        {
            return self.workspace_for_display(target, &resolved.display_id, outputs);
        }
        if let Ok((resolved, _)) = self.focused_visible_workspace(visible, outputs) {
            return self.workspace_for_display(target, &resolved.display_id, outputs);
        }
        if let Some(resolved) = visible
            .iter()
            .find(|r| r.screen.contains_center(window_frame))
        {
            return self.workspace_for_display(target, &resolved.display_id, outputs);
        }
        target
    }

    pub(in crate::app) fn ordered_workspaces_for_display(
        &self,
        display_id: &str,
        outputs: &macos::DisplayOutputs,
    ) -> Vec<WorkspaceId> {
        if !self.config.per_display_workspaces() {
            return self.config.ordered_workspaces().collect();
        }
        let pool = self.pool_for_display(display_id, outputs);
        self.config
            .ordered_workspaces()
            .filter_map(|workspace| match workspace.number() {
                Some(number) => WorkspaceId::for_pool(pool, number),
                None => Some(workspace),
            })
            .collect()
    }

    pub(in crate::app) fn all_ordered_workspaces(
        &self,
        outputs: &macos::DisplayOutputs,
    ) -> Vec<WorkspaceId> {
        if !self.config.per_display_workspaces() {
            return self.config.ordered_workspaces().collect();
        }
        let mut out = Vec::new();
        for display in outputs.displays() {
            let pool = self.pool_for_display(&display.id, outputs);
            for workspace in self.config.ordered_workspaces() {
                if let Some(number) = workspace.number()
                    && let Some(scoped) = WorkspaceId::for_pool(pool, number)
                    && !out.contains(&scoped)
                {
                    out.push(scoped);
                }
            }
        }
        for workspace in self.config.ordered_workspaces() {
            if workspace.letter().is_some() && !out.contains(&workspace) {
                out.push(workspace);
            }
        }
        out
    }

    /// Under `per_display_workspaces`, `Option+Shift+Tab` moves the focused numbered workspace's
    /// windows across to the target display's matching workspace `1–10` and switches that display
    /// there, without writing a `[[workspaces]]` override into `config.toml`.
    pub(in crate::app) fn move_per_display_workspace(
        &mut self,
        target: DisplayTarget,
        outputs: macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Option<Result<CycleStatus, WorkerError>> {
        if !self.config.per_display_workspaces() {
            return None;
        }
        if outputs.displays().len() <= 1 {
            return Some(Err("Only one display is connected".into()));
        }
        let visible = self.visible_workspaces(&outputs);
        let (source_resolved, focused_window) =
            match self.focused_visible_workspace(&visible, &outputs) {
                Ok(found) => found,
                Err(error) => return Some(Err(error.into())),
            };
        let number = source_resolved.workspace.number()?;
        let ordered = outputs.ordered();
        let Some(source_index) = ordered
            .iter()
            .position(|display| display.id == source_resolved.display_id)
        else {
            return Some(Err("Focused display is unavailable".into()));
        };
        let target_display = match &target {
            DisplayTarget::Next => ordered[(source_index + 1) % ordered.len()],
            DisplayTarget::Prev => ordered[(source_index + ordered.len() - 1) % ordered.len()],
            DisplayTarget::Selector(selector) => match outputs.resolve_exact(selector) {
                Some(display) => display,
                None => {
                    return Some(Err(format!(
                        "Display {:?} is not connected",
                        selector.as_str()
                    )
                    .into()));
                }
            },
        };
        if target_display.id == source_resolved.display_id {
            return Some(Ok(self.status(0, &outputs)));
        }
        if !self
            .scope
            .manages_selector(&outputs.selector_for(target_display))
        {
            return Some(Err(format!(
                "Display {} is outside the managed display scope",
                target_display.name
            )
            .into()));
        }
        let target_frame = target_display.frame;
        let source_ws = source_resolved.workspace;
        let Ok(base) = WorkspaceId::new(number) else {
            return None;
        };
        let target_ws = self.workspace_for_display(base, &target_display.id, &outputs);
        let was_monocle = self.workspaces.deck(source_ws).is_monocle();
        let windows = self.workspaces.windows(source_ws);
        let focused_on_source = focused_window.filter(|window| windows.contains(window));
        let mut failed = 0;
        // Switch the target display to target_ws first so outgoing windows move directly on-screen
        // without parking and unparking.
        if !self.is_visible(target_ws, &outputs) {
            match self.switch_with(
                target_ws,
                outputs.clone(),
                cancelled,
                RepeatSwitch::KeepFocus,
                CommandOrigin::Passive,
            ) {
                Ok(switched) => failed += switched.failed,
                Err(error) => return Some(Err(error)),
            }
        }
        for window in &windows {
            match self.move_window(window.clone(), target_ws, outputs.clone(), cancelled) {
                Ok(moved) => failed += moved.failed,
                Err(error) => return Some(Err(error)),
            }
        }
        if let Some(focused) = &focused_on_source {
            self.workspaces.remember_focus(target_ws, focused);
        }
        if was_monocle && !windows.is_empty() {
            self.workspaces
                .set_deck(target_ws, crate::workspace::DeckMode::Monocle);
            failed += self
                .layout_workspace(target_ws, target_frame, cancelled)
                .failed;
        }
        let mut status = match self.switch_with(
            target_ws,
            outputs.clone(),
            cancelled,
            RepeatSwitch::KeepFocus,
            CommandOrigin::Explicit,
        ) {
            Ok(switched) => switched,
            Err(error) => return Some(Err(error)),
        };
        status.failed += failed;
        self.note_workspace_choice(target_ws, &outputs, None);
        Some(Ok(status))
    }

    /// Returns `Some((empty_workspace, optional_app))` when an empty display holds focus intent
    /// and a newly opened unrouted window should land on it.
    pub(in crate::app) fn focused_empty_adoption_target(
        &mut self,
        observation: &crate::NativeObservation,
        visible: &[ResolvedWorkspace],
    ) -> Option<(WorkspaceId, Option<AppInstanceId>)> {
        let choice = self.focus.empty_choice()?.clone();
        let workspace = choice.workspace;
        let visible_and_managed = visible.iter().any(|resolved| {
            resolved.workspace == workspace && self.scope.manages_selector(&resolved.selector)
        });
        if self.focus.history().current != Some(workspace)
            || !visible_and_managed
            || !self.workspaces.windows(workspace).is_empty()
        {
            self.focus.set_empty_choice(None);
            return None;
        }
        let reported = self.backend.focused_window();
        if choice.explains(reported.as_ref()) {
            return Some((workspace, None));
        }
        let Some(focused) = reported else {
            return Some((workspace, None));
        };
        if self.workspaces.workspace_of_any(&focused).is_some() {
            self.focus.set_empty_choice(None);
            return None;
        }
        let mut found_in_snapshot = false;
        let mut manageable = false;
        for application in &observation.applications {
            let crate::AppObservation::Complete { app, windows, .. } = application else {
                continue;
            };
            if let Some(window) = windows.iter().find(|window| window.id == focused) {
                found_in_snapshot = true;
                let patch = self.config.patch(&app.bundle_id, window).over(
                    crate::config::DispositionPatch::traits(window.resizable, false),
                );
                manageable = !patch.is_ignored();
                break;
            }
        }
        if manageable {
            return Some((workspace, Some(focused.app)));
        }
        if found_in_snapshot {
            // Transient ignored overlay (e.g. Spotlight / launcher): keep the empty monitor focused.
            self.focus.add_stale_empty_choice(focused);
        }
        None
    }
}

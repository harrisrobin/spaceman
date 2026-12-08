//! Main-thread interactive workspace scrub session (`[labs] swipe_scrub`, #831).
//!
//! While fingers move across the trackpad, this module updates the Workspace HUD
//! directly from the cached `UiSwitcherSnapshot` without touching the worker,
//! Accessibility, or window focus. On release, it queues at most one
//! `WorkerAction::SelectWorkspace` straight to the highlighted workspace.

use super::*;
use crate::swipe::ScrubEvent;

/// Maximum visual rubber-band overshoot past the first or last workspace (in cell steps).
pub(crate) const SCRUB_MAX_OVERSHOOT: f32 = 0.28;

/// Safety net: if macOS drops the final lift event and nothing else arrives, auto-cancel
/// an open HUD scrub after this long so the HUD can never stay wedged open.
const SCRUB_IDLE_TIMEOUT: Duration = Duration::from_secs(4);

pub(super) struct ActiveScrub {
    display_id: String,
    row: UiHudDisplay,
    start_index: usize,
    start_workspace: WorkspaceId,
    last_event_at: Instant,
}

/// Maps continuous `progress` (in workspace steps) and discrete `target_offset` from
/// `start_index` within `len` workspaces into:
/// - `position`: continuous index in `[-SCRUB_MAX_OVERSHOOT, (len - 1) + SCRUB_MAX_OVERSHOOT]`
///   with C1-smooth asymptotic rubber-banding past both ends.
/// - `selected_index`: clamped discrete workspace index in `0..len`.
#[must_use]
pub(super) fn scrub_position(
    start_index: usize,
    len: usize,
    progress: f32,
    target_offset: isize,
) -> (f32, usize) {
    debug_assert!(len > 0);
    let max_idx = len.saturating_sub(1);
    let max_f = max_idx as f32;
    let raw = start_index as f32 + progress;
    let position = if raw < 0.0 {
        let over = -raw;
        -(SCRUB_MAX_OVERSHOOT * over / (over + SCRUB_MAX_OVERSHOOT))
    } else if raw > max_f {
        let over = raw - max_f;
        max_f + (SCRUB_MAX_OVERSHOOT * over / (over + SCRUB_MAX_OVERSHOOT))
    } else {
        raw
    };
    let selected_index = (start_index as isize + target_offset).clamp(0, max_idx as isize) as usize;
    (position, selected_index)
}

impl ActiveScrub {
    pub(super) fn begin(
        display: &UiSwitcherDisplay,
        last_commit: Option<&(String, WorkspaceId)>,
        now: Instant,
    ) -> Option<Self> {
        if display.workspaces.is_empty() {
            return None;
        }
        let pending_visible = last_commit
            .filter(|(id, _)| *id == display.id)
            .map(|(_, ws)| *ws)
            .filter(|ws| {
                display
                    .workspaces
                    .iter()
                    .any(|entry| entry.workspace == *ws)
            });
        let effective_visible = pending_visible.or(display.visible);
        let start_index = effective_visible
            .and_then(|v| display.workspaces.iter().position(|w| w.workspace == v))
            .unwrap_or(0);
        let start_workspace = display.workspaces[start_index].workspace;
        let mut row = display.to_hud_display();
        if let Some(ws) = pending_visible {
            row.visible = Some(ws);
        }
        Some(Self {
            display_id: display.id.clone(),
            row,
            start_index,
            start_workspace,
            last_event_at: now,
        })
    }

    pub(super) fn update(
        &mut self,
        progress: f32,
        target_offset: isize,
        now: Instant,
    ) -> UiHudScrub {
        self.last_event_at = now;
        let (position, selected_index) = scrub_position(
            self.start_index,
            self.row.workspaces.len(),
            progress,
            target_offset,
        );
        let selected = self.row.workspaces[selected_index].workspace;
        UiHudScrub::Active {
            row: self.row.clone(),
            position,
            selected,
        }
    }

    pub(super) fn commit(self, steps: isize) -> (UiHudScrub, Option<(String, WorkspaceId)>) {
        let max_idx = self.row.workspaces.len().saturating_sub(1);
        let target_index = (self.start_index as isize + steps).clamp(0, max_idx as isize) as usize;
        let target = self.row.workspaces[target_index].workspace;
        if target != self.start_workspace {
            let display_id = self.display_id;
            (
                UiHudScrub::Commit {
                    display_id: display_id.clone(),
                    target,
                },
                Some((display_id, target)),
            )
        } else {
            (
                UiHudScrub::Cancel {
                    display_id: self.display_id,
                },
                None,
            )
        }
    }
}

#[must_use]
pub(super) const fn changes_workspace(action: &WorkerAction) -> bool {
    matches!(
        action,
        WorkerAction::SwitchWorkspace(_)
            | WorkerAction::SelectWorkspace(_)
            | WorkerAction::StepWorkspace(_)
            | WorkerAction::WorkspaceBackAndForth
            | WorkerAction::Swipe(..)
            | WorkerAction::SwitchTarget { .. }
            | WorkerAction::SwitcherBring { .. }
            | WorkerAction::MoveFocusedFollow(_)
            | WorkerAction::MoveFocusedStep { follow: true, .. }
            | WorkerAction::MoveWorkspaceToDisplay(_)
    )
}

pub(super) fn settle_scrub_commit(
    last_commit: &mut Option<(String, WorkspaceId)>,
    pending_inputs: &InputQueue,
) {
    if last_commit
        .as_ref()
        .is_some_and(|(_, target)| !pending_inputs.has_select_workspace(*target))
    {
        *last_commit = None;
    }
}

impl MainThreadAgent {
    pub(super) fn handle_swipe_scrub(&mut self, event: ScrubEvent, point: (i32, i32)) {
        if !self.automatic || !self.trackpad_swipe || !self.swipe_scrub || self.command_tab_open() {
            self.cancel_active_scrub();
            return;
        }
        match event {
            ScrubEvent::Update {
                progress,
                target_offset,
            } => {
                if self.active_scrub.is_none() {
                    if crate::app::input::should_ignore_swipe(
                        macos::mouse_down(),
                        self.mouse_was_down,
                        self.gesture_tracker.is_active(),
                    ) {
                        return;
                    }
                    let Ok(outputs) = macos::outputs() else {
                        return;
                    };
                    let display_id = outputs.display_for_point(point).id.clone();
                    let Some(switcher) = self.bridge.switcher() else {
                        return;
                    };
                    let Some(display) = switcher.displays.iter().find(|d| d.id == display_id)
                    else {
                        return;
                    };
                    self.active_scrub = ActiveScrub::begin(
                        display,
                        self.last_scrub_commit.as_ref(),
                        Instant::now(),
                    );
                }
                let Some(scrub) = self.active_scrub.as_mut() else {
                    return;
                };
                let hud = scrub.update(progress, target_offset, Instant::now());
                self.bridge.publish_hud_scrub(hud);
            }
            ScrubEvent::Commit { steps } => {
                let Some(scrub) = self.active_scrub.take() else {
                    return;
                };
                let (hud, committed) = scrub.commit(steps);
                self.bridge.publish_hud_scrub(hud);
                if let Some((display_id, target)) = committed
                    && self
                        .admit_worker_input(QueuedInput::Action(WorkerAction::SelectWorkspace(
                            target,
                        )))
                        .is_ok()
                {
                    self.last_scrub_commit = Some((display_id, target));
                }
            }
            ScrubEvent::Cancel => self.cancel_active_scrub(),
        }
    }

    pub(super) fn clear_settled_scrub_commit(&mut self) {
        settle_scrub_commit(&mut self.last_scrub_commit, &self.pending_inputs);
    }

    pub(super) fn cancel_active_scrub(&mut self) {
        self.last_scrub_commit = None;
        if let Some(scrub) = self.active_scrub.take() {
            self.bridge.publish_hud_scrub(UiHudScrub::Cancel {
                display_id: scrub.display_id,
            });
        }
    }

    pub(super) fn tick_scrub(&mut self) {
        if self
            .active_scrub
            .as_ref()
            .is_some_and(|scrub| scrub.last_event_at.elapsed() >= SCRUB_IDLE_TIMEOUT)
        {
            self.cancel_active_scrub();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_position_maps_interior_linearly_and_rubber_bands_both_ends() {
        // Interior travel from index 1 across 4 workspaces [0, 1, 2, 3].
        let (pos, sel) = scrub_position(1, 4, 0.35, 0);
        assert!((pos - 1.35).abs() < 1e-5);
        assert_eq!(sel, 1);

        let (pos, sel) = scrub_position(1, 4, 1.60, 2);
        assert!((pos - 2.60).abs() < 1e-5);
        assert_eq!(sel, 3);

        // Past right boundary: selected clamps to 3, visual position rubber-bands strictly
        // inside (3.0, 3.0 + SCRUB_MAX_OVERSHOOT).
        let (pos_small, sel_small) = scrub_position(3, 4, SCRUB_MAX_OVERSHOOT, 0);
        assert_eq!(sel_small, 3);
        let expected_half = 3.0 + SCRUB_MAX_OVERSHOOT / 2.0;
        assert!(
            (pos_small - expected_half).abs() < 1e-4,
            "pos={pos_small}, expected={expected_half}"
        );

        let (pos_huge, sel_huge) = scrub_position(3, 4, 50.0, 50);
        assert_eq!(sel_huge, 3);
        assert!(pos_huge > 3.25 && pos_huge < 3.0 + SCRUB_MAX_OVERSHOOT);

        // Past left boundary: selected clamps to 0, visual position rubber-bands strictly
        // inside (-SCRUB_MAX_OVERSHOOT, 0.0).
        let (pos_left, sel_left) = scrub_position(0, 4, -50.0, -50);
        assert_eq!(sel_left, 0);
        assert!(pos_left < -0.25 && pos_left > -SCRUB_MAX_OVERSHOOT);
    }

    #[test]
    fn single_workspace_display_stays_clamped_at_zero() {
        let (pos, sel) = scrub_position(0, 1, 1.0, 1);
        assert_eq!(sel, 0);
        assert!(pos > 0.0 && pos < SCRUB_MAX_OVERSHOOT);
    }

    fn sample_display(id: &str, visible: WorkspaceId, count: u8) -> UiSwitcherDisplay {
        let order: Vec<_> = (1..=count).map(|n| WorkspaceId::new(n).unwrap()).collect();
        let workspaces = order
            .iter()
            .map(|&workspace| crate::app::switcher::UiSwitcherWorkspace {
                workspace,
                fullscreen: false,
                front_tile: None,
                tiles: Vec::new(),
                floating: Vec::new(),
                rank: None,
            })
            .collect();
        UiSwitcherDisplay {
            id: id.into(),
            visible: Some(visible),
            portrait: false,
            order,
            workspaces,
        }
    }

    #[test]
    fn rapid_chained_and_reverse_flicks_override_stale_switcher_until_fresh_snapshot_settles() {
        let now = Instant::now();
        let ws1 = WorkspaceId::ONE;
        let ws2 = WorkspaceId::TWO;
        let ws3 = WorkspaceId::THREE;
        // Cached switcher snapshot stays stale at visible = 1 while worker runs SelectWorkspace(2).
        let stale_main = sample_display("main", ws1, 4);
        let stale_secondary = sample_display("secondary", ws1, 4);
        let mut last_commit: Option<(String, WorkspaceId)> = None;
        let mut pending = InputQueue::default();

        // Flick 1: 1 -> 2 commits SelectWorkspace(2) and records ("main", 2).
        let mut flick1 = ActiveScrub::begin(&stale_main, last_commit.as_ref(), now).unwrap();
        assert_eq!(flick1.start_index, 0);
        assert_eq!(flick1.start_workspace, ws1);
        assert_eq!(flick1.row.visible, Some(ws1));
        let _ = flick1.update(0.8, 1, now);
        let (hud1, committed1) = flick1.commit(1);
        assert_eq!(
            hud1,
            UiHudScrub::Commit {
                display_id: "main".into(),
                target: ws2
            }
        );
        assert_eq!(committed1, Some(("main".into(), ws2)));
        pending
            .push(QueuedInput::Action(WorkerAction::SelectWorkspace(ws2)))
            .unwrap();
        last_commit = committed1;

        // An aborted pre-commit cycle publishing a stale switcher while SelectWorkspace(2) is
        // still queued in pending_inputs must NOT clear last_commit.
        settle_scrub_commit(&mut last_commit, &pending);
        assert_eq!(last_commit, Some(("main".into(), ws2)));

        // Pop SelectWorkspace(2) to simulate worker dispatch; switcher is still stale (ws1).
        let _ = pending.pop();

        // Unrelated secondary display is unaffected by main's pending commit.
        let sec_scrub = ActiveScrub::begin(&stale_secondary, last_commit.as_ref(), now).unwrap();
        assert_eq!(sec_scrub.start_workspace, ws1);
        assert_eq!(sec_scrub.row.visible, Some(ws1));

        // Chained forward flick (2 -> 3) before worker finishes starts cleanly from ws2!
        let mut flick2 = ActiveScrub::begin(&stale_main, last_commit.as_ref(), now).unwrap();
        assert_eq!(flick2.start_index, 1);
        assert_eq!(flick2.start_workspace, ws2);
        assert_eq!(flick2.row.visible, Some(ws2));
        let UiHudScrub::Active {
            row,
            position,
            selected,
        } = flick2.update(0.25, 0, now)
        else {
            panic!("expected active scrub");
        };
        assert_eq!(row.visible, Some(ws2));
        assert!(
            (position - 1.25).abs() < 1e-5,
            "zero backward snap: {position}"
        );
        assert_eq!(selected, ws2);
        let (_, committed2) = flick2.commit(1);
        assert_eq!(committed2, Some(("main".into(), ws3)));
        last_commit = committed2;

        // Rapid reverse flick (3 -> 2 -> 1): starts at ws3, commits ws2, then starts at ws2 and commits ws1!
        let flick3 = ActiveScrub::begin(&stale_main, last_commit.as_ref(), now).unwrap();
        assert_eq!(flick3.start_workspace, ws3);
        let (_, committed3) = flick3.commit(-1);
        assert_eq!(committed3, Some(("main".into(), ws2)));
        last_commit = committed3;
        let flick4 = ActiveScrub::begin(&stale_main, last_commit.as_ref(), now).unwrap();
        assert_eq!(flick4.start_workspace, ws2);
        let (_, committed4) = flick4.commit(-1);
        assert_eq!(committed4, Some(("main".into(), ws1)));
        last_commit = committed4;

        // Fresh switcher snapshot arrives once worker finishes (queue empty): clears last_commit.
        settle_scrub_commit(&mut last_commit, &pending);
        assert_eq!(last_commit, None);

        // Workspace-changing actions cancel active scrubs and clear stale last_scrub_commit.
        assert!(changes_workspace(&WorkerAction::SwitchWorkspace(ws1)));
        assert!(changes_workspace(&WorkerAction::SelectWorkspace(ws1)));
        assert!(changes_workspace(&WorkerAction::StepWorkspace(
            crate::WorkspaceStep::Next
        )));
        assert!(changes_workspace(&WorkerAction::WorkspaceBackAndForth));
        assert!(changes_workspace(&WorkerAction::Swipe(
            crate::swipe::Swipe::Left,
            crate::swipe::Fingers::Three,
            (0, 0),
        )));
        assert!(changes_workspace(&WorkerAction::SwitchTarget {
            workspace: ws1,
            target: None,
            display: None,
            from_control: false,
        }));
        assert!(changes_workspace(&WorkerAction::SwitcherBring {
            workspace: ws1,
            target: crate::window_mru::SwitchWindowTarget::Window(1),
            to: ws2,
        }));
        assert!(changes_workspace(&WorkerAction::MoveFocusedFollow(ws2)));
        assert!(changes_workspace(&WorkerAction::MoveFocusedStep {
            step: crate::WorkspaceStep::Next,
            follow: true,
        }));
        assert!(changes_workspace(&WorkerAction::MoveWorkspaceToDisplay(
            DisplayTarget::Next,
        )));
        assert!(!changes_workspace(&WorkerAction::MoveFocused(ws2)));
        assert!(!changes_workspace(&WorkerAction::MoveFocusedStep {
            step: crate::WorkspaceStep::Next,
            follow: false,
        }));
        assert!(!changes_workspace(&WorkerAction::Retile));
    }
}

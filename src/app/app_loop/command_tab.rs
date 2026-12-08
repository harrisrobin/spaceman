//! `[labs] command_tab`, the main thread's half. While the Lab is on, tiling runs and no hold is
//! on the hotkeys, Spaceman owns `⌘Tab`: the [`SymbolicHotKeyGuard`] turns the Dock's off under
//! its watchdog, Carbon registers `⌘Tab` and `⌘⇧Tab`, and the scoped HID tap waits, off. Any of
//! those ending (a pause, a recording in Settings › Shortcuts, the setup tour, quitting, `spaceman
//! ctl restore-command-tab`) gives `⌘Tab` back at once. The [`Switcher`] decides each session;
//! the tap is on exactly while it shows.

use std::{process::Command, time::Duration};

use super::*;
use crate::{
    hotkeys::CommandTabKeys,
    input_supervisor::{
        InputState,
        symbolic_guard::{self, SymbolicHotKeyGuard},
    },
    macos::{
        switcher_tap::{self, SwitcherTap, SwitcherTapEvent},
        symbolic_hotkeys::{self, SkyLightSwitch},
    },
    switcher::{Choice, Choices, Outcome, Switcher, SwitcherCommand, Zone},
    window_mru::SwitchWindowTarget,
};

pub(in crate::app) struct CommandTab {
    /// `[labs] command_tab`.
    lab: bool,
    /// `spaceman ctl restore-command-tab` gave `⌘Tab` back until the Lab is switched again.
    suspended: bool,
    /// Taking `⌘Tab` failed; tried again only once the conditions change.
    failed: bool,
    armed: Option<Armed>,
    switcher: Switcher,
}

/// How long the watchdog may take to start before the Lab gives up for this run.
const WATCHDOG_START: Duration = Duration::from_secs(5);

/// Dropped in field order: the tap, then Carbon's `⌘Tab`, then the Dock's comes back.
struct Armed {
    tap: Option<SwitcherTap>,
    /// Registered once the guard has taken `⌘Tab`.
    keys: Option<CommandTabKeys>,
    guard: SymbolicHotKeyGuard<SkyLightSwitch>,
    since: Instant,
}

impl CommandTab {
    pub(in crate::app) fn new(lab: bool) -> Self {
        Self {
            lab,
            suspended: false,
            failed: false,
            armed: None,
            switcher: Switcher::default(),
        }
    }
}

/// Starts the watchdog; the Dock's `⌘Tab` stays on until it is ready.
fn arm() -> Result<Armed, String> {
    if !symbolic_hotkeys::available() {
        return Err("this macOS has no SkyLight symbolic hotkey functions".into());
    }
    let executable = std::env::current_exe()
        .map_err(|error| format!("could not find spaceman-agent for the watchdog: {error}"))?;
    let mut watchdog = Command::new(executable);
    watchdog.arg(symbolic_guard::WATCHDOG_FLAG);
    let marker = symbolic_guard::marker_path().ok_or("HOME is unavailable")?;
    Ok(Armed {
        tap: None,
        keys: None,
        guard: SymbolicHotKeyGuard::arm(SkyLightSwitch, watchdog, marker)?,
        since: Instant::now(),
    })
}

/// Once the watchdog is ready: turns the Dock's `⌘Tab` off, registers Carbon's, and creates the
/// scoped tap, off. `Ok(false)` while the watchdog starts.
fn take_over(
    armed: &mut Armed,
    actions: &Sender<Action>,
    wake: &HotkeyWake,
) -> Result<bool, String> {
    if armed.keys.is_some() {
        return Ok(true);
    }
    if !armed.guard.take_over()? {
        if armed.since.elapsed() > WATCHDOG_START {
            return Err("the ⌘Tab watchdog did not start".into());
        }
        return Ok(false);
    }
    armed.keys = Some(CommandTabKeys::install(actions.clone(), Arc::clone(wake))?);
    let sender = actions.clone();
    let wake = Arc::clone(wake);
    armed.tap = SwitcherTap::create(move |event| {
        if sender.send(Action::SwitcherTap(event)).is_ok() {
            wake();
        }
    })
    .map_err(|error| log_event!("command tab: switcher keys unavailable: {error}"))
    .ok();
    Ok(true)
}

/// What a session chooses from: the worker's latest snapshot, title-free.
fn choices(snapshot: Option<&UiSwitcherSnapshot>) -> Choices {
    let Some(snapshot) = snapshot else {
        return Choices::default();
    };
    let windows = snapshot
        .recent
        .iter()
        .chain(&snapshot.unvisited)
        .map(|window| Choice {
            workspace: window.workspace,
            target: window.target,
            bundle: window.bundle.clone(),
            window: window.window,
        })
        .collect();
    let mut workspaces = Vec::new();
    for layout in snapshot
        .displays
        .iter()
        .flat_map(|display| &display.workspaces)
    {
        if !workspaces.contains(&layout.workspace) {
            workspaces.push(layout.workspace);
        }
    }
    let active = snapshot.active.as_ref();
    Choices {
        windows,
        active: active
            .and_then(|active| snapshot.recent.iter().position(|window| window == active)),
        workspaces,
        // With no managed window focused, the focused display's workspace, not the first
        // display's.
        current: active
            .map(|window| window.workspace)
            .or(snapshot.focused_visible_workspace)
            .or_else(|| {
                snapshot
                    .displays
                    .first()
                    .and_then(|display| display.visible)
            }),
        shown: snapshot
            .displays
            .iter()
            .filter_map(|display| display.visible)
            .collect(),
    }
}

/// `snapshot` as the panel draws it: a selected float always has its chip, even past the
/// chip limit.
fn drawn(
    mut snapshot: UiSwitcherSnapshot,
    selected: Option<(WorkspaceId, Option<SwitchWindowTarget>)>,
    windows: &[Choice],
) -> UiSwitcherSnapshot {
    if let Some((workspace, Some(SwitchWindowTarget::Window(window_id)))) = selected {
        let bundle = windows
            .iter()
            .find(|choice| choice.window == window_id)
            .and_then(|choice| choice.bundle.clone());
        snapshot.keep_float(workspace, window_id, bundle);
    }
    snapshot
}

impl MainThreadAgent {
    /// Takes `⌘Tab` or gives it back so it matches the Lab, tiling, holds and exits. Runs every
    /// pump; does nothing unless one of those changed.
    pub(super) fn sync_command_tab(&mut self) {
        let want = self.command_tab.lab
            && !self.command_tab.suspended
            && self.automatic
            && self.accessibility
            && self.exit_intent.is_none()
            && matches!(
                self.input.state(),
                InputState::Normal | InputState::SecureInput
            );
        if !want {
            self.command_tab.failed = false;
            if self.command_tab.armed.is_some() {
                self.cancel_switcher();
                self.command_tab.armed = None;
                log_event!("command tab: native ⌘Tab is back");
            }
            return;
        }
        if self.command_tab.failed {
            return;
        }
        if self.command_tab.armed.is_none() {
            match arm() {
                Ok(armed) => self.command_tab.armed = Some(armed),
                Err(error) => {
                    self.command_tab.failed = true;
                    log_event!("command tab: native ⌘Tab stays: {error}");
                    return;
                }
            }
        }
        let Some(armed) = self.command_tab.armed.as_mut() else {
            return;
        };
        let taken = armed.keys.is_some();
        match take_over(armed, &self.actions_sender, &self.hotkey_wake) {
            Ok(true) if !taken => log_event!(
                "command tab: ⌘Tab opens the switcher (watchdog pid {})",
                armed.guard.watchdog_pid()
            ),
            Ok(_) => {}
            Err(error) => {
                // Dropping the guard gives ⌘Tab back.
                self.command_tab.armed = None;
                self.command_tab.failed = true;
                log_event!("command tab: native ⌘Tab stays: {error}");
            }
        }
    }

    /// The config probe read `[labs] command_tab`.
    pub(super) fn set_command_tab_lab(&mut self, on: bool) {
        if self.command_tab.lab != on {
            self.command_tab.lab = on;
            self.command_tab.suspended = false;
            self.command_tab.failed = false;
            if on {
                self.events.invalidate();
            }
            self.sync_command_tab();
        }
    }

    /// `spaceman ctl restore-command-tab`: gives `⌘Tab` back for this run of the Lab and turns
    /// the Dock's on, whoever turned it off.
    pub(super) fn restore_command_tab(&mut self) -> Result<String, String> {
        self.command_tab.suspended = true;
        self.sync_command_tab();
        let restored = symbolic_hotkeys::restore_command_tab()?;
        Ok(if self.command_tab.lab {
            format!("{restored}; the ⌘Tab switcher stays off until its Lab is switched again")
        } else {
            restored
        })
    }

    /// Carbon delivered `⌘Tab` or `⌘⇧Tab`.
    pub(super) const fn command_tab_lab_enabled(&self) -> bool {
        self.command_tab.lab
    }

    pub(super) fn command_tab_open(&self) -> bool {
        self.command_tab.switcher.is_open()
    }

    pub(super) fn command_tab_pressed(&mut self, backward: bool) {
        self.cancel_active_scrub();
        if self
            .command_tab
            .armed
            .as_ref()
            .is_none_or(|armed| armed.keys.is_none())
        {
            log_event!("hotkey: ⌘Tab ignored: the switcher is off");
            return;
        }
        let command_held = macos::held_modifiers().command;
        let snapshot = self.bridge.switcher();
        let outcome =
            self.command_tab
                .switcher
                .press(Instant::now(), backward, command_held, || {
                    choices(snapshot.as_ref())
                });
        self.switcher_outcome(outcome);
    }

    /// The passive key tap heard ⌘ come up.
    pub(super) fn command_released(&mut self) {
        let outcome = self.command_tab.switcher.command_up();
        self.switcher_outcome(outcome);
    }

    /// Pointer hovered a tile, float chip or workspace card in the Desk Switcher panel.
    pub(super) fn switcher_hover(&mut self, selection: UiSwitcherSelection) {
        let outcome = self
            .command_tab
            .switcher
            .hover(selection.workspace, selection.target);
        self.switcher_outcome(outcome);
    }

    /// Pointer clicked a tile, float chip or workspace card in the Desk Switcher panel.
    pub(super) fn switcher_commit(&mut self, selection: UiSwitcherSelection) {
        let outcome = self
            .command_tab
            .switcher
            .click(selection.workspace, selection.target);
        self.switcher_outcome(outcome);
    }

    /// Pointer dropped a window on a workspace or its float shelf in the open switcher.
    pub(super) fn switcher_drop(&mut self, drop: UiSwitcherDrop) {
        let outcome =
            self.command_tab
                .switcher
                .place(drop.workspace, drop.target, drop.to, drop.float);
        self.switcher_outcome(outcome);
    }

    /// What the scoped tap heard while the switcher showed.
    pub(super) fn switcher_tap(&mut self, event: SwitcherTapEvent) {
        let outcome = match event {
            SwitcherTapEvent::Key(key) => self.command_tab.switcher.key(Instant::now(), key),
            SwitcherTapEvent::Disabled => {
                log_event!("command tab: macOS turned the switcher's key tap off; closing it");
                self.command_tab.switcher.cancel()
            }
        };
        self.switcher_outcome(outcome);
    }

    /// One tick: opens a held session, and ends one whose ⌘ release the key tap missed.
    pub(super) fn tick_command_tab(&mut self) {
        if self.command_tab.switcher.is_active() {
            let held = macos::held_modifiers().command;
            let outcome = self.command_tab.switcher.tick(Instant::now(), held);
            self.switcher_outcome(outcome);
        }
    }

    /// A newer worker snapshot while a session runs.
    pub(super) fn refresh_switcher(&mut self) {
        if self.command_tab.switcher.is_active() {
            let snapshot = self.bridge.switcher();
            let outcome = self
                .command_tab
                .switcher
                .refresh(choices(snapshot.as_ref()));
            self.switcher_outcome(outcome);
        }
    }

    pub(super) fn cancel_switcher(&mut self) {
        let outcome = self.command_tab.switcher.cancel();
        self.switcher_outcome(outcome);
    }

    fn switcher_outcome(&mut self, outcome: Outcome) {
        let open = self.command_tab.switcher.is_open();
        if let Some(Armed { tap: Some(tap), .. }) = &self.command_tab.armed {
            tap.set_enabled(open);
        }
        if outcome.changed {
            self.publish_switcher_state();
            self.sync_focus_cues();
        }
        match outcome.command {
            Some(SwitcherCommand::Switch { workspace, target }) => {
                self.switcher_worker_action(WorkerAction::SwitchTarget {
                    workspace,
                    target,
                    display: None,
                    from_control: false,
                });
            }
            Some(SwitcherCommand::Bring {
                workspace,
                target,
                to,
            }) => {
                self.switcher_worker_action(WorkerAction::SwitcherBring {
                    workspace,
                    target,
                    to,
                });
            }
            Some(SwitcherCommand::Place {
                workspace,
                target,
                to,
                float,
            }) => {
                self.switcher_worker_action(WorkerAction::SwitcherPlace(UiSwitcherDrop {
                    workspace,
                    target,
                    to,
                    float,
                }));
            }
            // Paused, the switcher touches nothing, let alone quits or hides an app.
            Some(SwitcherCommand::Quit(bundle)) if self.automatic => {
                switcher_tap::quit_application(&bundle);
            }
            Some(SwitcherCommand::Hide(bundle)) if self.automatic => {
                switcher_tap::hide_application(&bundle);
            }
            Some(SwitcherCommand::Quit(_) | SwitcherCommand::Hide(_)) => {
                log_event!("command tab: quit and hide wait for tiling to resume");
            }
            None => {}
        }
    }

    fn switcher_worker_action(&mut self, action: WorkerAction) {
        if self.automatic {
            self.queue_worker_input(QueuedInput::Action(action));
        }
    }

    fn publish_switcher_state(&self) {
        let switcher = &self.command_tab.switcher;
        let state = if switcher.is_open() {
            let windows = &switcher.choices().windows;
            let apps = switcher
                .apps()
                .into_iter()
                .map(|app| UiSwitcherApp {
                    bundle: app.bundle,
                    windows: app
                        .windows
                        .into_iter()
                        .map(|index| UiSwitcherSelection {
                            workspace: windows[index].workspace,
                            target: Some(windows[index].target),
                        })
                        .collect(),
                })
                .collect();
            let selected = switcher.selected();
            UiSwitcherState {
                open: true,
                selected: selected
                    .map(|(workspace, target)| UiSwitcherSelection { workspace, target }),
                current_only: switcher.current_only(),
                in_desks: switcher.zone() == Zone::Desks,
                apps,
                snapshot: drawn(
                    self.bridge.switcher().unwrap_or_default(),
                    selected,
                    windows,
                ),
            }
        } else {
            UiSwitcherState::default()
        };
        self.bridge.publish_switcher_state(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(workspace: u8, slot: u64) -> UiSwitcherWindow {
        UiSwitcherWindow {
            workspace: WorkspaceId::new(workspace).unwrap(),
            target: SwitchWindowTarget::Slot(crate::SlotId(slot)),
            bundle: None,
            window: u32::try_from(slot).unwrap(),
        }
    }

    #[test]
    fn a_snapshot_becomes_the_session_s_choices() {
        assert_eq!(choices(None), Choices::default());
        let display = |visible: u8, listed: &[u8]| UiSwitcherDisplay {
            id: "display".into(),
            visible: WorkspaceId::new(visible).ok(),
            portrait: false,
            order: Vec::new(),
            workspaces: listed
                .iter()
                .map(|&number| UiSwitcherWorkspace {
                    workspace: WorkspaceId::new(number).unwrap(),
                    fullscreen: false,
                    front_tile: None,
                    tiles: Vec::new(),
                    floating: Vec::new(),
                    rank: None,
                })
                .collect(),
        };
        let snapshot = UiSwitcherSnapshot {
            active: Some(window(2, 20)),
            focused_visible_workspace: WorkspaceId::new(2).ok(),
            recent: vec![window(1, 10), window(2, 20)],
            unvisited: vec![window(3, 30)],
            displays: vec![display(2, &[1, 2]), display(3, &[2, 3])],
        };
        let read = choices(Some(&snapshot));
        assert_eq!(
            read.windows.len(),
            3,
            "never-focused windows come after the history"
        );
        assert_eq!(read.windows[2].window, 30);
        assert_eq!(read.active, Some(1));
        assert_eq!(read.current, WorkspaceId::new(2).ok());
        let listed: Vec<_> = read.workspaces.iter().filter_map(|w| w.number()).collect();
        assert_eq!(listed, vec![1, 2, 3]);
        // An unmanaged window has focus on the second display: the current workspace is that
        // display's, not the first one's, and no window is active.
        let elsewhere = UiSwitcherSnapshot {
            active: None,
            focused_visible_workspace: WorkspaceId::new(3).ok(),
            ..snapshot.clone()
        };
        let read = choices(Some(&elsewhere));
        assert_eq!(read.current, WorkspaceId::new(3).ok());
        assert_eq!(read.active, None);
        // Knowing neither, the first display's workspace is the current one.
        let idle = UiSwitcherSnapshot {
            active: None,
            focused_visible_workspace: None,
            ..snapshot
        };
        assert_eq!(choices(Some(&idle)).current, WorkspaceId::new(2).ok());
    }

    fn float(window_id: u32, rank: Option<usize>) -> UiSwitcherFloat {
        UiSwitcherFloat {
            window_id,
            bundle: None,
            rank,
            active: false,
        }
    }

    fn card(floating: Vec<UiSwitcherFloat>) -> UiSwitcherSnapshot {
        UiSwitcherSnapshot {
            displays: vec![UiSwitcherDisplay {
                id: "display".into(),
                visible: WorkspaceId::new(1).ok(),
                portrait: false,
                order: Vec::new(),
                workspaces: vec![UiSwitcherWorkspace {
                    workspace: WorkspaceId::ONE,
                    fullscreen: false,
                    front_tile: None,
                    tiles: Vec::new(),
                    floating,
                    rank: None,
                }],
            }],
            ..UiSwitcherSnapshot::default()
        }
    }

    fn chips(snapshot: &UiSwitcherSnapshot) -> Vec<u32> {
        snapshot.displays[0].workspaces[0]
            .floating
            .iter()
            .map(|chip| chip.window_id)
            .collect()
    }

    #[test]
    fn a_selected_float_past_the_chip_limit_is_drawn() {
        // A full shelf: chip 100 the focused one, 101 never focused, the rest ranked.
        let mut floating: Vec<_> = (0..HUD_MAX_FLOATING)
            .map(|index| float(100 + u32::try_from(index).unwrap(), Some(index + 1)))
            .collect();
        floating[0].active = true;
        floating[1].rank = None;
        let full = card(floating);
        let selected = Some((WorkspaceId::ONE, Some(SwitchWindowTarget::Window(900))));
        let windows = [Choice {
            workspace: WorkspaceId::ONE,
            target: SwitchWindowTarget::Window(900),
            bundle: Some("com.example.Notes".into()),
            window: 900,
        }];
        let shown = drawn(full.clone(), selected, &windows);
        let ids = chips(&shown);
        assert_eq!(ids.len(), HUD_MAX_FLOATING);
        assert!(ids.contains(&900), "{ids:?}");
        assert!(ids.contains(&100), "the focused chip stays");
        assert!(
            !ids.contains(&101),
            "the never-focused chip gives way first"
        );
        let chip = &shown.displays[0].workspaces[0].floating[1];
        assert_eq!(chip.bundle.as_deref(), Some("com.example.Notes"));

        // Already drawn, a tile selected, or nothing selected: nothing changes.
        let drawn_already = Some((WorkspaceId::ONE, Some(SwitchWindowTarget::Window(102))));
        assert_eq!(drawn(full.clone(), drawn_already, &windows), full);
        let tile = Some((
            WorkspaceId::ONE,
            Some(SwitchWindowTarget::Slot(crate::SlotId(3))),
        ));
        assert_eq!(drawn(full.clone(), tile, &windows), full);
        assert_eq!(drawn(full.clone(), None, &windows), full);

        // Room on the shelf: the chip is added.
        let room = drawn(card(vec![float(1, Some(0))]), selected, &windows);
        assert_eq!(chips(&room), vec![1, 900]);
    }
}

//! The Desk Switcher's worker side: the cross-workspace window history
//! ([`crate::window_mru`]) kept on accepted focus, and the title-free
//! [`UiSwitcherSnapshot`] rebuilt after every worker command, so `⌘Tab` can draw and commit
//! without a round trip to the worker. Bundle IDs, slot keys, window numbers and preview
//! rects only: never a title, a document path or a native handle.

use super::*;
use crate::window_mru::{MruEntry, SwitchWindowTarget, WindowIdentity};

/// Everything the Desk Switcher draws, as of the worker's last command.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UiSwitcherSnapshot {
    /// The most recently focused managed window, while it still has focus: `None` while an
    /// unmanaged window (Settings, Spotlight, a dialog) or nothing holds it, so a quick `⌘Tab`
    /// goes back to that window instead of past it.
    pub active: Option<UiSwitcherWindow>,
    /// The workspace on the focused display (the focused window's, else the one switched to
    /// last), where the switcher starts when no managed window has focus.
    pub focused_visible_workspace: Option<WorkspaceId>,
    /// Managed windows across every workspace, most recently focused first.
    pub recent: Vec<UiSwitcherWindow>,
    /// The workspaces' windows never focused yet, display by display in the cards' order: the
    /// switcher can go to them too.
    pub unvisited: Vec<UiSwitcherWindow>,
    /// Each display's row of workspaces, as the Workspace HUD lists them.
    pub displays: Vec<UiSwitcherDisplay>,
}

impl UiSwitcherSnapshot {
    /// Where a quick `⌘Tab` goes: the most recent window other than the active one.
    #[must_use]
    pub fn previous_target(&self) -> Option<&UiSwitcherWindow> {
        self.recent
            .iter()
            .find(|window| Some(*window) != self.active.as_ref())
    }

    /// Gives the float `window_id` a chip on `workspace`'s cards when the chip limit left it
    /// off, in place of the least recent other one, so the switcher never selects a float it
    /// does not draw.
    pub fn keep_float(&mut self, workspace: WorkspaceId, window_id: u32, bundle: Option<String>) {
        let rank = self
            .recent
            .iter()
            .position(|window| window.window == window_id);
        let active = self.active.as_ref().is_some_and(|window| {
            window.workspace == workspace && window.target == SwitchWindowTarget::Window(window_id)
        });
        let cards = self
            .displays
            .iter_mut()
            .flat_map(|display| &mut display.workspaces)
            .filter(|card| card.workspace == workspace);
        for card in cards {
            if card.floating.iter().any(|chip| chip.window_id == window_id) {
                continue;
            }
            let chip = UiSwitcherFloat {
                window_id,
                bundle: bundle.clone(),
                rank,
                active,
            };
            if card.floating.len() < HUD_MAX_FLOATING {
                card.floating.push(chip);
                continue;
            }
            // The least recent chip that is not the focused one; never-focused ones first.
            let stale = card
                .floating
                .iter()
                .enumerate()
                .filter(|(_, chip)| !chip.active)
                .max_by_key(|(_, chip)| chip.rank.map_or((1, 0), |rank| (0, rank)))
                .map(|(index, _)| index);
            if let Some(index) = stale {
                card.floating[index] = chip;
            }
        }
    }
}

/// What the `⌘Tab` switcher shows now, published as it opens, moves and closes, for the switcher
/// panel to draw.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UiSwitcherState {
    pub open: bool,
    /// Where letting go of `⌘` goes.
    pub selected: Option<UiSwitcherSelection>,
    /// The grave key's filter is on: only the current workspace's windows.
    pub current_only: bool,
    /// The keyboard moved into the desk tray (`←/→`, `↓`, a digit or a drop), so it shows at
    /// full strength.
    pub in_desks: bool,
    /// The app row: each app once, in the session's order, with its windows most recent first.
    pub apps: Vec<UiSwitcherApp>,
    /// The snapshot the session chooses from.
    pub snapshot: UiSwitcherSnapshot,
}

/// A window dropped in the open switcher: onto `to`'s desk (`float: Some(false)`, tiled there)
/// or its float shelf (`Some(true)`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UiSwitcherDrop {
    pub workspace: WorkspaceId,
    pub target: SwitchWindowTarget,
    pub to: WorkspaceId,
    pub float: Option<bool>,
}

/// One app in the switcher's row. Never a title.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UiSwitcherApp {
    pub bundle: Option<String>,
    /// Its windows, most recent first.
    pub windows: Vec<UiSwitcherSelection>,
}

/// A workspace and, unless it has none, the window on it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UiSwitcherSelection {
    pub workspace: WorkspaceId,
    pub target: Option<SwitchWindowTarget>,
}

/// One window the switcher can commit to with `switch-target`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UiSwitcherWindow {
    pub workspace: WorkspaceId,
    pub target: SwitchWindowTarget,
    pub bundle: Option<String>,
    /// Its window number, which a move or float keeps.
    pub window: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UiSwitcherDisplay {
    /// The display's ID, as `DisplayOutput::id` gives it.
    pub id: String,
    pub visible: Option<WorkspaceId>,
    pub portrait: bool,
    /// Listing order (`settings.workspace_order`, then 1-10 and A-Z) for the Workspace HUD.
    pub order: Vec<WorkspaceId>,
    pub workspaces: Vec<UiSwitcherWorkspace>,
}

impl UiSwitcherDisplay {
    /// Converts this display's cached switcher row into a [`UiHudDisplay`] for zero-worker
    /// interactive HUD scrubbing.
    #[must_use]
    pub fn to_hud_display(&self) -> UiHudDisplay {
        UiHudDisplay {
            id: self.id.clone(),
            visible: self.visible,
            from: None,
            workspaces: self
                .workspaces
                .iter()
                .map(|ws| {
                    let mut floating = Vec::new();
                    for chip in &ws.floating {
                        if let Some(bundle) = &chip.bundle
                            && !floating.iter().any(|known| known == bundle)
                        {
                            floating.push(bundle.clone());
                        }
                    }
                    UiHudWorkspace {
                        workspace: ws.workspace,
                        fullscreen: ws.fullscreen,
                        front_tile: ws.front_tile,
                        tiles: ws.tiles.iter().map(|t| t.tile.clone()).collect(),
                        floating,
                    }
                })
                .collect(),
            order: self.order.clone(),
            portrait: self.portrait,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UiSwitcherWorkspace {
    pub workspace: WorkspaceId,
    pub fullscreen: bool,
    /// In Fullscreen Layout, the slot key of the window currently in front.
    pub front_tile: Option<u64>,
    /// The Workspace HUD's tiles, in its order and preview space.
    pub tiles: Vec<UiSwitcherTile>,
    /// The workspace's floats, one chip each.
    pub floating: Vec<UiSwitcherFloat>,
    /// The best rank of any window here: how recently the workspace was used.
    pub rank: Option<usize>,
}

impl UiSwitcherWorkspace {
    /// Unvisited tiles in preference order: in Fullscreen Layout, the front tile first
    /// (when unvisited), followed by the remaining unvisited tiles in layout order.
    pub fn unvisited_tiles(&self) -> impl Iterator<Item = &UiSwitcherTile> {
        let front_tile = self
            .fullscreen
            .then_some(self.front_tile)
            .flatten()
            .and_then(|key| {
                self.tiles
                    .iter()
                    .find(|tile| tile.tile.key == key && tile.rank.is_none())
            });
        let front_key = front_tile.map(|tile| tile.tile.key);
        front_tile.into_iter().chain(
            self.tiles
                .iter()
                .filter(move |tile| tile.rank.is_none() && Some(tile.tile.key) != front_key),
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UiSwitcherTile {
    pub tile: UiHudTile,
    /// The window number of the slot's window, when it has one.
    pub window: Option<u32>,
    /// Its place in [`UiSwitcherSnapshot::recent`], 0 being the most recent.
    pub rank: Option<usize>,
    pub active: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UiSwitcherFloat {
    pub window_id: u32,
    pub bundle: Option<String>,
    pub rank: Option<usize>,
    pub active: bool,
}

impl<B: WorkspaceBackend> WorkspaceRuntime<B> {
    /// `window` took focus the runtime accepts (a report nothing holds back, or a focus
    /// Spaceman gave it): it leads the history. Unmanaged windows and hidden Scratchpad
    /// windows are not in it.
    pub(super) fn note_mru_focus(&mut self, window: &crate::PhysicalWindowId) {
        if let Some(entry) = self.mru_entry_for(window) {
            self.focus.mru_mut().touch(entry);
        }
    }

    /// What `window` is now: a tile's slot or a float, or nothing.
    fn mru_entry_for(&self, window: &crate::PhysicalWindowId) -> Option<MruEntry> {
        if let Some(workspace) = self.workspaces.workspace_of(window) {
            let slot = self
                .workspaces
                .engine(workspace)
                .model()
                .workspace
                .slots
                .iter()
                .find(|slot| slot.identity_window() == window)?
                .id;
            return Some(MruEntry {
                identity: WindowIdentity::Tile { workspace, slot },
                workspace,
                window: window.clone(),
            });
        }
        let workspace = self.workspaces.floating_workspace_of(window)?;
        Some(MruEntry {
            identity: WindowIdentity::Float(window.clone()),
            workspace,
            window: window.clone(),
        })
    }

    /// Brings the history up to the model: a slot keeps its place across a native-tab
    /// replacement, a window that moved or floated keeps its place under its new identity,
    /// and closed, retired and hidden Scratchpad windows leave.
    pub(super) fn reconcile_mru(&mut self) {
        let mut mru = std::mem::take(self.focus.mru_mut());
        mru.retain_resolved(|entry| self.resolve_mru_entry(entry));
        *self.focus.mru_mut() = mru;
    }

    fn resolve_mru_entry(&self, entry: &MruEntry) -> Option<MruEntry> {
        match &entry.identity {
            WindowIdentity::Tile { workspace, slot } => {
                if let Some(slot) = self.workspaces.engine(*workspace).model().slot(*slot) {
                    let window = slot.bound_window().unwrap_or(&entry.window).clone();
                    return Some(MruEntry {
                        window,
                        ..entry.clone()
                    });
                }
            }
            WindowIdentity::Float(window) => {
                if let Some(workspace) = self.workspaces.floating_workspace_of(window) {
                    return Some(MruEntry {
                        workspace,
                        ..entry.clone()
                    });
                }
            }
        }
        self.mru_entry_for(&entry.window)
    }

    /// The window `target` names on `workspace`, if it is there.
    pub(super) fn switch_target_window(
        &self,
        workspace: WorkspaceId,
        target: SwitchWindowTarget,
    ) -> Option<crate::PhysicalWindowId> {
        match target {
            SwitchWindowTarget::Slot(slot) => self
                .workspaces
                .engine(workspace)
                .model()
                .slot(slot)?
                .bound_window()
                .cloned(),
            SwitchWindowTarget::Window(window_id) => self
                .workspaces
                .windows(workspace)
                .into_iter()
                .find(|window| window.window_id == window_id),
        }
    }

    /// The `⌘Tab` switcher's `M`: moves the window `target` names on `workspace` to `to`,
    /// then shows `to` with it focused.
    pub(super) fn switcher_bring(
        &mut self,
        workspace: WorkspaceId,
        target: SwitchWindowTarget,
        to: WorkspaceId,
        outputs: macos::DisplayOutputs,
        cancelled: &AtomicBool,
        origin: super::commands::CommandOrigin,
    ) -> Result<CycleStatus, WorkerError> {
        let window = self
            .switch_target_window(workspace, target)
            .ok_or_else(|| format!("Workspace {workspace} has no {target}"))?;
        let window_id = window.window_id;
        self.move_window(window, to, outputs.clone(), cancelled)?;
        let target = Some(SwitchWindowTarget::Window(window_id));
        self.switch_target(to, target, outputs, cancelled, origin)
    }

    /// A drop in the open `⌘Tab` switcher, or its `F`: puts the window `target` names on
    /// `workspace` onto `to`, floating (`Some(true)`), tiled (`Some(false)`) or as it is,
    /// without switching. Floating and tiling happen where the window is on screen: before
    /// the move when its own workspace shows, after it otherwise, and not at all (nothing
    /// moves) when neither shows.
    pub(super) fn switcher_place(
        &mut self,
        place: UiSwitcherDrop,
        outputs: macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Result<CycleStatus, WorkerError> {
        let UiSwitcherDrop {
            workspace,
            target,
            to,
            float,
        } = place;
        let window = self
            .switch_target_window(workspace, target)
            .ok_or_else(|| format!("Workspace {workspace} has no {target}"))?;
        let floating = self.workspaces.floating_workspace_of(&window).is_some();
        let toggle = float.is_some_and(|float| float != floating);
        let moves = to != workspace;
        let here = self.is_visible(workspace, &outputs);
        if toggle && !here && !self.is_visible(to, &outputs) {
            return Err(format!(
                "Workspace {to} is not on screen, so its windows cannot float or tile from here"
            )
            .into());
        }
        let mut status = None;
        if toggle && (!moves || here) {
            status = Some(self.toggle_float_window(window.clone(), outputs.clone(), cancelled)?);
            if moves {
                status = Some(self.move_window(window, to, outputs.clone(), cancelled)?);
            }
        } else {
            if moves {
                status = Some(self.move_window(window.clone(), to, outputs.clone(), cancelled)?);
            }
            if toggle {
                status = Some(self.toggle_float_window(window, outputs.clone(), cancelled)?);
            }
        }
        Ok(status.unwrap_or_else(|| self.status(0, &outputs)))
    }

    /// What a worker command publishes: its result, plus the Desk Switcher snapshot
    /// (only when `[labs] command_tab` or `[labs] swipe_scrub` is enabled and not
    /// mid-drag-preview) and live focus cues (only when a focus Lab is enabled).
    /// When neither needs focus, avoids any extra Accessibility IPC.
    pub(super) fn published_status(
        &mut self,
        result: Result<CycleStatus, WorkerError>,
        outputs: &macos::DisplayOutputs,
        include_switcher: bool,
        observed: bool,
    ) -> WorkerResult {
        let cues_cache = self.cycle_cues_cache.take();
        let labs = self.config.labs();
        let want_switcher = include_switcher && (labs.command_tab || labs.swipe_scrub);
        let want_focus_cues = labs.focus_border || labs.dim_inactive_displays;
        let (switcher, focus_cues) = if want_switcher || want_focus_cues {
            let reported = self.backend.focused_window();
            let focused = self
                .effective_focus(reported.clone())
                .filter(|_| !self.empty_choice_stands(reported.as_ref()));
            let focus_cues = if want_focus_cues {
                self.focus_cues_with(
                    outputs,
                    reported.as_ref(),
                    focused.as_ref(),
                    cues_cache.as_ref(),
                )
            } else {
                UiFocusCues::default()
            };
            let switcher =
                want_switcher.then(|| Box::new(self.switcher_snapshot(outputs, focused.as_ref())));
            (switcher, focus_cues)
        } else {
            (None, UiFocusCues::default())
        };
        WorkerResult::Status {
            result,
            switcher,
            focus_cues: Box::new(focus_cues),
            observed,
        }
    }

    /// The Desk Switcher's snapshot: the history and every display's workspace cards.
    /// `focused` is the effective focus: the front of the history is active only while it has
    /// focus, not while an unmanaged window does.
    pub(super) fn switcher_snapshot(
        &mut self,
        outputs: &macos::DisplayOutputs,
        focused: Option<&crate::PhysicalWindowId>,
    ) -> UiSwitcherSnapshot {
        let visible = self.visible_workspaces(outputs);
        let focused_visible_workspace = self
            .visible_workspace_of_focus(focused.cloned(), &visible, outputs)
            .ok()
            .map(|(resolved, _)| resolved.workspace);
        let focused = focused.and_then(|window| self.mru_entry_for(window));
        let mru = self.focus.mru();
        let front = mru.front().filter(|entry| {
            focused
                .as_ref()
                .is_some_and(|focused| focused.identity == entry.identity)
                && visible
                    .iter()
                    .any(|resolved| resolved.workspace == entry.workspace)
        });
        let active = front.map(|entry| &entry.identity);
        let displays: Vec<UiSwitcherDisplay> = self
            .hud_for(WorkspaceId::ONE, UiHudKind::Workspace, None, outputs)
            .displays
            .into_iter()
            .map(|display| UiSwitcherDisplay {
                workspaces: display
                    .workspaces
                    .into_iter()
                    .map(|layout| self.switcher_workspace(layout, active))
                    .collect(),
                id: display.id,
                visible: display.visible,
                portrait: display.portrait,
                order: display.order,
            })
            .collect();
        UiSwitcherSnapshot {
            active: front.map(|entry| self.switcher_window(entry)),
            focused_visible_workspace,
            recent: mru
                .entries()
                .map(|entry| self.switcher_window(entry))
                .collect(),
            unvisited: self.unvisited_windows(&displays),
            displays,
        }
    }

    fn switcher_window(&self, entry: &MruEntry) -> UiSwitcherWindow {
        UiSwitcherWindow {
            workspace: entry.workspace,
            target: entry.identity.target(),
            bundle: self.bundle_id(&entry.window.app).map(str::to_owned),
            window: entry.window.window_id,
        }
    }

    /// Every window the cards show that the history has no place for yet.
    fn unvisited_windows(&self, displays: &[UiSwitcherDisplay]) -> Vec<UiSwitcherWindow> {
        let mut unvisited = Vec::new();
        for layout in displays.iter().flat_map(|display| &display.workspaces) {
            let workspace = layout.workspace;
            let tiles = layout.unvisited_tiles().filter_map(|tile| {
                let target = SwitchWindowTarget::Slot(crate::SlotId(tile.tile.key));
                Some((target, tile.window?, tile.tile.bundle.clone()))
            });
            let floats = layout
                .floating
                .iter()
                .filter(|float| float.rank.is_none())
                .map(|float| {
                    let target = SwitchWindowTarget::Window(float.window_id);
                    (target, float.window_id, float.bundle.clone())
                });
            for (target, window, bundle) in tiles.chain(floats) {
                let seen = unvisited
                    .iter()
                    .any(|known: &UiSwitcherWindow| known.window == window);
                if !seen {
                    unvisited.push(UiSwitcherWindow {
                        workspace,
                        target,
                        bundle,
                        window,
                    });
                }
            }
        }
        unvisited
    }

    fn switcher_workspace(
        &self,
        layout: UiHudWorkspace,
        active: Option<&WindowIdentity>,
    ) -> UiSwitcherWorkspace {
        let mru = self.focus.mru();
        let workspace = layout.workspace;
        let tiles: Vec<_> = layout
            .tiles
            .into_iter()
            .map(|tile| {
                let identity = WindowIdentity::Tile {
                    workspace,
                    slot: crate::SlotId(tile.key),
                };
                let window = self
                    .switch_target_window(
                        workspace,
                        SwitchWindowTarget::Slot(crate::SlotId(tile.key)),
                    )
                    .map(|window| window.window_id);
                UiSwitcherTile {
                    rank: mru.rank(&identity),
                    active: active == Some(&identity),
                    window,
                    tile,
                }
            })
            .collect();
        let mut floats: Vec<_> = self
            .workspaces
            .floating_entries()
            .filter(|(_, owner)| *owner == workspace)
            .map(|(window, _)| window.clone())
            .collect();
        floats.sort();
        if floats.len() > HUD_MAX_FLOATING {
            // Past the chip limit, the focused float and the most recent ones keep a chip:
            // those are the ones a session selects first.
            floats.sort_by_cached_key(|window| {
                let identity = WindowIdentity::Float(window.clone());
                (
                    active != Some(&identity),
                    mru.rank(&identity).unwrap_or(usize::MAX),
                )
            });
            floats.truncate(HUD_MAX_FLOATING);
            floats.sort();
        }
        let floating: Vec<_> = floats
            .into_iter()
            .map(|window| {
                let identity = WindowIdentity::Float(window.clone());
                UiSwitcherFloat {
                    window_id: window.window_id,
                    bundle: self.bundle_id(&window.app).map(str::to_owned),
                    rank: mru.rank(&identity),
                    active: active == Some(&identity),
                }
            })
            .collect();
        let rank = tiles
            .iter()
            .map(|tile| tile.rank)
            .chain(floating.iter().map(|float| float.rank))
            .flatten()
            .min();
        UiSwitcherWorkspace {
            workspace,
            fullscreen: layout.fullscreen,
            front_tile: layout.front_tile,
            tiles,
            floating,
            rank,
        }
    }
}

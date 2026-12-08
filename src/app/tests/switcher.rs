//! The Desk Switcher's worker side: the cross-workspace window history, the atomic
//! `switch-target` commit, and the title-free snapshot published after every command.

use std::sync::Arc;

use super::*;
use crate::scratchpad::ScratchpadCommand;
use crate::window_mru::{SwitchWindowTarget, WindowIdentity};

const BUNDLE: &str = "com.example.Test";
const TITLE: &str = "Q3 layoffs draft";
const DOCUMENT: &str = "/Users/someone/Secret/plan.pages";

fn slot(window_id: u32) -> SwitchWindowTarget {
    SwitchWindowTarget::Slot(SlotId(u64::from(window_id)))
}

fn tile(workspace: WorkspaceId, window_id: u32) -> WindowIdentity {
    WindowIdentity::Tile {
        workspace,
        slot: SlotId(u64::from(window_id)),
    }
}

/// Workspace 1 shows tiles 10 and 20 on the main display; hidden workspace 2 holds tiles 30
/// and 31 and the float 35, parked. Focus is on 10.
fn desks_with(config: Config) -> WorkspaceRuntime<FakeBackend> {
    let shown = [(window(10), frame(50)), (window(20), frame(500))];
    let hidden = [
        (window(30), frame(100)),
        (window(31), frame(300)),
        (window(35), frame(200)),
    ];
    let mut backend = FakeBackend {
        focused: Some(window(10)),
        observation: Some(observation_for_windows(BUNDLE, &window(10), &shown)),
        ..FakeBackend::default()
    };
    for (window, frame) in &shown {
        backend.frames.insert(window.clone(), *frame);
    }
    for (window, frame) in &hidden {
        backend
            .frames
            .insert(window.clone(), main_parked_frame(*frame));
    }
    let mut runtime = WorkspaceRuntime::with_backend_and_config(
        ManagementScope::Both,
        backend,
        hidden.iter().cloned().collect(),
        config,
    );
    bind(&mut runtime, WorkspaceId::ONE, &window(10));
    bind(&mut runtime, WorkspaceId::ONE, &window(20));
    bind(&mut runtime, ws(2), &window(30));
    bind(&mut runtime, ws(2), &window(31));
    runtime.workspaces.own_floating(window(35), ws(2));
    runtime.workspaces.remember_focus(ws(2), &window(30));
    runtime
}

fn desks() -> WorkspaceRuntime<FakeBackend> {
    desks_with(Config::parse("version = 1\n[labs]\ncommand_tab = true\n").unwrap())
}

/// Runs `action` through the worker, as the main loop does, with what it publishes.
fn run(
    runtime: &mut WorkspaceRuntime<FakeBackend>,
    action: WorkerAction,
) -> (Result<CycleStatus, WorkerError>, UiSwitcherSnapshot) {
    let Some(WorkerResult::Status {
        result, switcher, ..
    }) = runtime.execute(
        WorkerCommand::Action(action, outputs()),
        &AtomicBool::new(false),
    )
    else {
        panic!("an action returns status");
    };
    (result, *switcher.expect("command_tab lab enabled"))
}

/// Accessibility reports `focused`, and a retile reads it.
fn report(runtime: &mut WorkspaceRuntime<FakeBackend>, focused: u32) -> UiSwitcherSnapshot {
    runtime.backend.focused = Some(window(focused));
    runtime.backend.frontmost = Some(window(focused).app);
    let (result, snapshot) = run(runtime, WorkerAction::Retile);
    result.unwrap();
    snapshot
}

fn history(runtime: &WorkspaceRuntime<FakeBackend>) -> Vec<u32> {
    runtime
        .focus
        .mru()
        .entries()
        .map(|entry| entry.window.window_id)
        .collect()
}

fn recent(snapshot: &UiSwitcherSnapshot) -> Vec<(WorkspaceId, SwitchWindowTarget)> {
    snapshot
        .recent
        .iter()
        .map(|window| (window.workspace, window.target))
        .collect()
}

fn focus_calls(runtime: &WorkspaceRuntime<FakeBackend>) -> Vec<u32> {
    runtime
        .backend
        .calls
        .iter()
        .filter_map(|call| match call {
            BackendCall::Focus(window) => Some(window.window_id),
            _ => None,
        })
        .collect()
}

fn main_workspace(runtime: &WorkspaceRuntime<FakeBackend>) -> Option<WorkspaceId> {
    runtime.workspaces.active_for(&DisplaySelector::Main)
}

#[test]
fn history_orders_windows_across_workspaces_by_accepted_focus() {
    let mut runtime = desks();
    report(&mut runtime, 10);
    report(&mut runtime, 20);
    assert_eq!(history(&runtime), vec![20, 10]);

    let (result, snapshot) = run(&mut runtime, WorkerAction::SwitchWorkspace(ws(2)));
    result.unwrap();

    assert_eq!(main_workspace(&runtime), Some(ws(2)));
    assert_eq!(
        recent(&snapshot),
        vec![
            (ws(2), slot(30)),
            (WorkspaceId::ONE, slot(20)),
            (WorkspaceId::ONE, slot(10)),
        ]
    );
    assert_eq!(
        snapshot.active.as_ref().map(|window| window.target),
        Some(slot(30))
    );
    // A quick ⌘Tab goes back to the window focus came from, on its own workspace.
    let previous = snapshot.previous_target().unwrap();
    assert_eq!(
        (previous.workspace, previous.target),
        (WorkspaceId::ONE, slot(20))
    );
    let mru = runtime.focus.mru();
    assert_eq!(
        mru.previous_target(Some(&tile(ws(2), 30)))
            .map(|entry| entry.window.window_id),
        Some(20)
    );
    let one: Vec<_> = mru
        .in_workspace(WorkspaceId::ONE)
        .map(|entry| entry.window.window_id)
        .collect();
    assert_eq!(one, vec![20, 10]);
}

#[test]
fn a_held_back_focus_report_does_not_reorder_the_history() {
    let mut runtime = desks();
    report(&mut runtime, 20);
    run(&mut runtime, WorkerAction::SwitchWorkspace(ws(2)))
        .0
        .unwrap();
    assert_eq!(history(&runtime), vec![30, 20]);

    // Accessibility still reports the window the switch parked, while the focus request
    // settles and after: the departure guard holds it back, so nothing follows it.
    for _ in 0..2 {
        report(&mut runtime, 20);
        assert_eq!(history(&runtime), vec![30, 20]);
        assert_eq!(main_workspace(&runtime), Some(ws(2)));
        runtime.focus.age_request(super::super::focus::FOCUS_SETTLE);
    }
}

#[test]
fn a_native_tab_replacement_keeps_its_slots_place() {
    let mut runtime = desks();
    report(&mut runtime, 10);
    report(&mut runtime, 20);

    // Slot 10's window became a new native tab, window 11.
    let tab = window(11);
    assert!(
        runtime
            .workspaces
            .engine_mut(WorkspaceId::ONE)
            .rebind_window(&window(10), &tab)
    );
    runtime.backend.frames.remove(&window(10));
    runtime.backend.frames.insert(tab.clone(), frame(50));
    runtime.backend.observation = Some(observation_for_windows(
        BUNDLE,
        &window(20),
        &[(tab.clone(), frame(50)), (window(20), frame(500))],
    ));
    let snapshot = report(&mut runtime, 20);
    assert_eq!(
        recent(&snapshot),
        vec![(WorkspaceId::ONE, slot(20)), (WorkspaceId::ONE, slot(10))]
    );
    assert_eq!(history(&runtime), vec![20, 11]);

    // Focusing the tab moves its slot up; it adds no entry of its own.
    let snapshot = report(&mut runtime, 11);
    assert_eq!(
        recent(&snapshot),
        vec![(WorkspaceId::ONE, slot(10)), (WorkspaceId::ONE, slot(20))]
    );
}

#[test]
fn switcher_snapshot_is_skipped_when_command_tab_lab_is_off_or_mid_drag_preview() {
    let mut off = desks_with(Config::default());
    let Some(WorkerResult::Status { switcher, .. }) = off.execute(
        WorkerCommand::Action(WorkerAction::Retile, outputs()),
        &AtomicBool::new(false),
    ) else {
        panic!("expected status");
    };
    assert!(switcher.is_none());

    let mut on = desks();
    let Some(WorkerResult::Status { switcher, .. }) = on.execute(
        WorkerCommand::Gesture(FinalGesture::drop(window(10), (500, 100)), true, outputs()),
        &AtomicBool::new(false),
    ) else {
        panic!("expected status");
    };
    assert!(switcher.is_none());

    let mut scrub_only =
        desks_with(Config::parse("version = 1\n[labs]\nswipe_scrub = true\n").unwrap());
    let Some(WorkerResult::Status { switcher, .. }) = scrub_only.execute(
        WorkerCommand::Action(WorkerAction::Retile, outputs()),
        &AtomicBool::new(false),
    ) else {
        panic!("expected status");
    };
    assert!(switcher.is_some());
}

#[test]
fn hidden_scratchpad_and_retired_windows_leave_the_history() {
    let config =
        Config::parse("version = 1\n[labs]\ncommand_tab = true\nscratchpad = true\n").unwrap();
    let mut runtime = desks_with(config);
    let note = window(40);
    runtime.backend.frames.insert(note.clone(), frame(700));
    runtime
        .workspaces
        .own_floating(note.clone(), WorkspaceId::ONE);
    report(&mut runtime, 10);
    report(&mut runtime, 20);
    let snapshot = report(&mut runtime, 40);
    assert_eq!(history(&runtime), vec![40, 20, 10]);
    assert_eq!(
        snapshot.recent[0].target,
        SwitchWindowTarget::Window(40),
        "a float is known by its window"
    );

    // Hidden in the Scratchpad: no workspace owns it, so ⌘Tab does not offer it.
    let scratchpad = |command| WorkerAction::Scratchpad(command);
    run(&mut runtime, scratchpad(ScratchpadCommand::Mark))
        .0
        .unwrap();
    assert!(runtime.workspaces.scratchpad().contains(&note));
    report(&mut runtime, 10);
    assert_eq!(history(&runtime), vec![10, 20]);

    // Summoned, it floats on the workspace it shows on and leads again.
    run(&mut runtime, scratchpad(ScratchpadCommand::Toggle))
        .0
        .unwrap();
    assert_eq!(
        runtime.workspaces.floating_workspace_of(&note),
        Some(WorkspaceId::ONE)
    );
    report(&mut runtime, 40);
    assert_eq!(history(&runtime), vec![40, 10, 20]);

    // A closed tile, once retired, leaves too.
    runtime.backend.frames.remove(&window(20));
    runtime.backend.observation = Some(observation_for_windows(
        BUNDLE,
        &window(10),
        &[(window(10), frame(50)), (note.clone(), frame(700))],
    ));
    runtime.forget_window(WorkspaceId::ONE, &window(20));
    report(&mut runtime, 40);
    assert_eq!(history(&runtime), vec![40, 10]);
}

#[test]
fn switch_target_reveals_the_workspace_and_focuses_the_exact_tile() {
    let mut runtime = desks();
    report(&mut runtime, 10);
    runtime.backend.calls.clear();

    let (result, snapshot) = run(
        &mut runtime,
        WorkerAction::SwitchTarget {
            workspace: ws(2),
            target: Some(slot(31)),
            display: None,
            from_control: false,
        },
    );
    let status = result.unwrap();

    assert_eq!(main_workspace(&runtime), Some(ws(2)));
    // The target is the only window focused: the remembered tile 30 never is.
    assert_eq!(focus_calls(&runtime), vec![31]);
    assert_eq!(runtime.backend.focused, Some(window(31)));
    assert!(runtime.parked.contains_key(&window(10)));
    assert!(runtime.parked.contains_key(&window(20)));
    assert!(!runtime.parked.contains_key(&window(31)));
    assert_eq!(runtime.workspaces.preferred_focus(ws(2)), Some(window(31)));
    assert_eq!(status.hud.map(|hud| hud.workspace), Some(ws(2)));
    assert_eq!(
        recent(&snapshot),
        vec![(ws(2), slot(31)), (WorkspaceId::ONE, slot(10))]
    );

    // macOS still reports the parked window: no focus follow pulls workspace 1 back.
    report(&mut runtime, 10);
    assert_eq!(main_workspace(&runtime), Some(ws(2)));
    assert_eq!(history(&runtime), vec![31, 10]);
}

#[test]
fn switch_target_focuses_a_float_by_its_window() {
    let mut runtime = desks();
    runtime.backend.calls.clear();

    run(
        &mut runtime,
        WorkerAction::SwitchTarget {
            workspace: ws(2),
            target: Some(SwitchWindowTarget::Window(35)),
            display: None,
            from_control: false,
        },
    )
    .0
    .unwrap();

    assert_eq!(main_workspace(&runtime), Some(ws(2)));
    assert_eq!(focus_calls(&runtime), vec![35]);
    assert_eq!(history(&runtime)[0], 35);
}

#[test]
fn switch_target_on_a_shown_workspace_only_moves_focus() {
    let mut runtime = desks();
    report(&mut runtime, 10);
    runtime.backend.calls.clear();

    run(
        &mut runtime,
        WorkerAction::SwitchTarget {
            workspace: WorkspaceId::ONE,
            target: Some(slot(20)),
            display: None,
            from_control: false,
        },
    )
    .0
    .unwrap();

    assert_eq!(main_workspace(&runtime), Some(WorkspaceId::ONE));
    assert_eq!(focus_calls(&runtime), vec![20]);
    assert!(runtime.parked.contains_key(&window(30)));
    assert_eq!(history(&runtime), vec![20, 10]);
}

#[test]
fn a_failed_switch_target_rolls_back() {
    let mut runtime = desks();
    report(&mut runtime, 10);
    runtime.backend.refuses_parking.insert(window(20));
    runtime.backend.calls.clear();
    let frames_before = runtime.backend.frames.clone();

    let (result, snapshot) = run(
        &mut runtime,
        WorkerAction::SwitchTarget {
            workspace: ws(2),
            target: Some(slot(31)),
            display: None,
            from_control: false,
        },
    );

    assert!(result.is_err());
    assert_eq!(main_workspace(&runtime), Some(WorkspaceId::ONE));
    assert!(focus_calls(&runtime).is_empty());
    assert_eq!(runtime.backend.focused, Some(window(10)));
    // Workspace 2 still remembers the tile it did, and every window is back where it was.
    assert_eq!(runtime.workspaces.preferred_focus(ws(2)), Some(window(30)));
    for hidden in [30, 31, 35] {
        assert!(runtime.parked.contains_key(&window(hidden)));
    }
    assert_eq!(
        runtime.backend.frames[&window(10)],
        frames_before[&window(10)]
    );
    assert_eq!(recent(&snapshot), vec![(WorkspaceId::ONE, slot(10))]);
}

#[test]
fn switch_target_rejects_a_window_the_workspace_does_not_have() {
    let mut runtime = desks();
    report(&mut runtime, 10);
    runtime.backend.calls.clear();

    let (result, _) = run(
        &mut runtime,
        WorkerAction::SwitchTarget {
            workspace: ws(2),
            target: Some(slot(10)),
            display: None,
            from_control: false,
        },
    );

    assert_eq!(
        result.err().as_ref().and_then(WorkerError::as_message),
        Some("Workspace 2 has no slot 10")
    );
    assert_eq!(main_workspace(&runtime), Some(WorkspaceId::ONE));
    assert!(runtime.backend.calls.is_empty());
    assert_eq!(runtime.workspaces.preferred_focus(ws(2)), Some(window(30)));
}

#[test]
fn the_switcher_snapshot_is_title_free() {
    let mut runtime = desks();
    let mut observation = runtime.backend.observation.take().unwrap();
    for app in &mut observation.applications {
        if let crate::AppObservation::Complete { windows, .. } = app {
            for window in windows {
                window.title = Some(Arc::from(TITLE));
                window.document = Some(Arc::from(DOCUMENT));
            }
        }
    }
    runtime.backend.observation = Some(observation);
    report(&mut runtime, 10);
    let snapshot = report(&mut runtime, 20);

    let printed = format!("{snapshot:?}");
    assert!(!printed.contains(TITLE), "{printed}");
    assert!(!printed.contains(DOCUMENT), "{printed}");
    assert!(printed.contains(BUNDLE), "{printed}");

    // One row per display, each workspace a card with the HUD's tiles and its float chips.
    let ids: Vec<_> = snapshot.displays.iter().map(|d| d.id.as_str()).collect();
    assert_eq!(ids, vec!["main-id", "secondary-id"]);
    let main = &snapshot.displays[0];
    assert_eq!(main.visible, Some(WorkspaceId::ONE));
    let one = &main.workspaces[0];
    assert_eq!(one.workspace, WorkspaceId::ONE);
    assert_eq!(one.rank, Some(0));
    let tiles: Vec<_> = one
        .tiles
        .iter()
        .map(|tile| (tile.tile.key, tile.rank, tile.active))
        .collect();
    assert_eq!(tiles, vec![(10, Some(1), false), (20, Some(0), true)]);
    let two = main
        .workspaces
        .iter()
        .find(|card| card.workspace == ws(2))
        .unwrap();
    assert_eq!(two.rank, None);
    assert_eq!(two.tiles.len(), 2);
    let chips: Vec<_> = two.floating.iter().map(|chip| chip.window_id).collect();
    assert_eq!(chips, vec![35]);
}

#[test]
fn an_unmanaged_window_s_focus_leaves_no_active_window_so_a_quick_command_tab_returns() {
    let mut runtime = desks();
    report(&mut runtime, 10);
    let snapshot = report(&mut runtime, 20);
    assert_eq!(
        snapshot.active.as_ref().map(|window| window.window),
        Some(20)
    );
    assert_eq!(
        snapshot.previous_target().map(|window| window.window),
        Some(10)
    );
    assert_eq!(snapshot.focused_visible_workspace, Some(WorkspaceId::ONE));

    // Settings, Spotlight or a dialog takes focus: no workspace owns it.
    let snapshot = report(&mut runtime, 99);
    assert_eq!(
        history(&runtime),
        vec![20, 10],
        "unmanaged windows have no history"
    );
    assert_eq!(snapshot.active, None);
    // A quick ⌘Tab goes back to the window focus left, not past it.
    assert_eq!(
        snapshot.previous_target().map(|window| window.window),
        Some(20)
    );
    assert_eq!(snapshot.focused_visible_workspace, Some(WorkspaceId::ONE));
    let tiles: Vec<_> = snapshot.displays[0].workspaces[0]
        .tiles
        .iter()
        .map(|tile| (tile.tile.key, tile.active))
        .collect();
    assert_eq!(
        tiles,
        vec![(10, false), (20, false)],
        "no tile draws as focused"
    );

    // Focus comes back: the window is active again.
    let snapshot = report(&mut runtime, 20);
    assert_eq!(
        snapshot.active.as_ref().map(|window| window.window),
        Some(20)
    );
}

#[test]
fn a_recent_float_keeps_its_chip_past_the_chip_limit() {
    let mut runtime = desks();
    // Workspace 2 already floats 35; ten more puts it past the limit.
    let extra: Vec<u32> = (50..60).collect();
    for &id in &extra {
        runtime.workspaces.own_floating(window(id), ws(2));
    }
    // The last of them by window order is the one focused most recently.
    runtime.note_mru_focus(&window(59));
    let snapshot = runtime.switcher_snapshot(&outputs(), None);
    let two = snapshot
        .displays
        .iter()
        .flat_map(|display| &display.workspaces)
        .find(|card| card.workspace == ws(2))
        .unwrap();
    let chips: Vec<_> = two.floating.iter().map(|chip| chip.window_id).collect();
    assert_eq!(chips.len(), HUD_MAX_FLOATING, "{chips:?}");
    assert!(chips.contains(&59), "{chips:?}");
    let mut sorted = chips.clone();
    sorted.sort_unstable();
    assert_eq!(chips, sorted, "chips keep their window order");
    let ranked = two
        .floating
        .iter()
        .find(|chip| chip.window_id == 59)
        .unwrap();
    assert_eq!(ranked.rank, Some(0));
    assert!(!ranked.active, "nothing has focus in this snapshot");
}

#[test]
fn fullscreen_unvisited_orders_front_tile_first_while_keeping_layout_tile_order() {
    let mut runtime = desks();
    // Workspace 2 holds two unvisited tiled windows (30, 31) in Fullscreen Layout with 31 in front.
    runtime
        .workspaces
        .set_deck(ws(2), crate::workspace::DeckMode::Monocle);
    runtime.workspaces.remember_focus(ws(2), &window(31));

    let snapshot = runtime.switcher_snapshot(&outputs(), None);
    let two = snapshot
        .displays
        .iter()
        .flat_map(|display| &display.workspaces)
        .find(|card| card.workspace == ws(2))
        .unwrap();
    assert!(two.fullscreen);
    assert_eq!(two.tiles.len(), 2);
    // Tiles keep stable layout order [30, 31] while front_tile names 31's slot.
    assert_eq!(
        two.tiles.iter().map(|tile| tile.window).collect::<Vec<_>>(),
        vec![Some(30), Some(31)]
    );
    assert_eq!(two.front_tile, Some(two.tiles[1].tile.key));

    // Unvisited windows on Workspace 2 list the front tile (31) before the buried back tile (30).
    let ws2_unvisited: Vec<u32> = snapshot
        .unvisited
        .iter()
        .filter(|entry| entry.workspace == ws(2))
        .map(|entry| entry.window)
        .collect();
    assert_eq!(
        ws2_unvisited.first().copied(),
        Some(31),
        "{ws2_unvisited:?}"
    );
    assert!(ws2_unvisited.contains(&30), "{ws2_unvisited:?}");
}

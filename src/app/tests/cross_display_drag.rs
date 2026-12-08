//! Regression tests for cross-display tile drags: Fullscreen Layout exits onto
//! other displays, live destination previews and directional drop zones,
//! destination layout restoration when leaving or abandoning a drag, and
//! `UiDragOutline` reporting.

use super::*;
use crate::app::input::PointerBounds;

/// Three displays with 30 pt menu-bar strips:
/// - `main` (`[0, 30, 2560, 1410]`, screen `[0, 0, 2560, 1440]`)
/// - `secondary` (`[2560, 30, 2560, 1410]`, screen `[2560, 0, 2560, 1440]`)
/// - `third` (`[-1440, 30, 1440, 2530]`, screen `[-1440, 0, 1440, 2560]`)
fn desk_outputs() -> macos::DisplayOutputs {
    let records = [
        ("main-id", rect(0, 30, 2560, 1410), true),
        ("secondary-id", rect(2560, 30, 2560, 1410), false),
        ("third-id", rect(-1440, 30, 1440, 2530), false),
    ];
    macos::DisplayOutputs::with_bounds(
        records
            .iter()
            .map(|&(id, frame, is_main)| macos::DisplayOutput {
                id: id.into(),
                name: id.into(),
                frame,
                is_main,
            })
            .collect(),
        records
            .iter()
            .map(|&(_, frame, _)| rect(frame.x, frame.y - 30, frame.width, frame.height + 30))
            .collect(),
    )
    .unwrap()
}

fn two_desk_outputs() -> macos::DisplayOutputs {
    let all = desk_outputs();
    macos::DisplayOutputs::with_bounds(all.displays()[..2].to_vec(), all.screens()[..2].to_vec())
        .unwrap()
}

fn setup_runtime(
    config_toml: &str,
    windows: &[(u32, WorkspaceId, crate::Rect)],
    outputs: &macos::DisplayOutputs,
) -> WorkspaceRuntime<FakeBackend> {
    let focused = window(windows[0].0);
    let backend = FakeBackend {
        frames: windows
            .iter()
            .map(|&(id, _, frame)| (window(id), frame))
            .collect(),
        focused: Some(focused.clone()),
        frontmost: Some(focused.app),
        ..FakeBackend::default()
    };
    let config = Config::parse(config_toml).unwrap();
    let mut rt = runtime_with_config(backend, config);
    for &(id, workspace, _) in windows {
        bind(&mut rt, workspace, &window(id));
    }
    let cancelled = AtomicBool::new(false);
    for resolved in rt.visible_workspaces(outputs) {
        rt.layout_workspace(resolved.workspace, resolved.output, &cancelled);
    }
    rt
}

fn send_drop(
    rt: &mut WorkspaceRuntime<FakeBackend>,
    id: u32,
    point: (i32, i32),
    bounds: Option<PointerBounds>,
    preview: bool,
    outputs: &macos::DisplayOutputs,
) -> CycleStatus {
    let command = WorkerCommand::Gesture(
        FinalGesture::Drop {
            window: window(id),
            point,
            bounds,
            pressed_at: None,
        },
        preview,
        outputs.clone(),
    );
    let Some(WorkerResult::Status { result, .. }) = rt.execute(command, &AtomicBool::new(false))
    else {
        panic!("expected worker status");
    };
    result.unwrap()
}

fn send_action(
    rt: &mut WorkspaceRuntime<FakeBackend>,
    action: WorkerAction,
    outputs: &macos::DisplayOutputs,
) -> CycleStatus {
    let command = WorkerCommand::Action(action, outputs.clone());
    let Some(WorkerResult::Status { result, .. }) = rt.execute(command, &AtomicBool::new(false))
    else {
        panic!("expected worker status");
    };
    result.unwrap()
}

#[test]
fn dragging_from_fullscreen_layout_onto_another_display_previews_and_moves() {
    let outputs = two_desk_outputs();
    let main_full = rect(0, 30, 2560, 1410);
    let sec_full = rect(2560, 30, 2560, 1410);

    // Display 2 (Workspace 6) in Fullscreen Layout with `deck` (60) + `peer` (61);
    // Display 1 (Workspace 1) in Split with lone `ghostty` (10).
    let mut rt = setup_runtime(
        "version = 1\n[settings]\nlayout = 'columns'\n",
        &[
            (60, ws(6), sec_full),
            (61, ws(6), sec_full),
            (10, ws(1), main_full),
        ],
        &outputs,
    );
    rt.workspaces
        .set_deck(ws(6), crate::workspace::DeckMode::Monocle);
    rt.workspaces.remember_focus(ws(6), &window(60));
    rt.layout_workspace(ws(6), sec_full, &AtomicBool::new(false));
    rt.backend.mouse_down = true;

    // 1. Initial preview on Display 2 stays IgnoredFullscreen (`drag_outline: None`).
    let status = send_drop(&mut rt, 60, (3200, 100), None, true, &outputs);
    assert_eq!(status.drag_outline, None);
    assert_eq!(rt.backend.frames[&window(10)], main_full);

    // 2. Crossing onto Display 1 over `ghostty`'s center slides `ghostty` left, keeps
    // Display 2's remaining Monocle window untouched, and reports the landing outline.
    let status = send_drop(&mut rt, 60, (1280, 735), None, true, &outputs);
    assert_eq!(rt.backend.frames[&window(10)], rect(0, 30, 1280, 1410));
    assert_eq!(rt.backend.frames[&window(61)], sec_full);
    assert_eq!(
        status.drag_outline.as_deref().cloned(),
        Some(UiDragOutline {
            display_id: "main-id".into(),
            screen: rect(0, 0, 2560, 1440),
            frame: rect(1280, 30, 1280, 1410),
        })
    );

    // 3. Returning to Display 2 restores `ghostty` on Display 1 and clears the outline;
    // releasing on Display 2 restores `deck` to its Fullscreen frame (#392/#613).
    rt.backend
        .frames
        .insert(window(60), rect(2565, 35, 2560, 1410));
    let status = send_drop(&mut rt, 60, (3200, 200), None, true, &outputs);
    assert_eq!(status.drag_outline, None);
    assert_eq!(rt.backend.frames[&window(10)], main_full);

    rt.backend.mouse_down = false;
    let status = send_drop(&mut rt, 60, (3200, 200), None, false, &outputs);
    assert_eq!(status.drag_outline, None);
    assert_eq!(rt.workspaces.workspace_of(&window(60)), Some(ws(6)));
    assert_eq!(rt.backend.frames[&window(60)], sec_full);
    assert!(rt.workspaces.deck(ws(6)).is_monocle());

    // 4. Dragging `deck` across to Display 1's left quarter and releasing moves `deck`
    // to the left half of Display 1 while `peer` stays in Monocle on Display 2.
    rt.backend.mouse_down = true;
    let status = send_drop(&mut rt, 60, (300, 735), None, true, &outputs);
    assert_eq!(rt.backend.frames[&window(10)], rect(1280, 30, 1280, 1410));
    assert_eq!(
        status.drag_outline.as_ref().map(|o| o.frame),
        Some(rect(0, 30, 1280, 1410))
    );
    rt.backend.mouse_down = false;
    let status = send_drop(&mut rt, 60, (300, 735), None, false, &outputs);
    assert_eq!(status.drag_outline, None);
    assert_eq!(rt.workspaces.workspace_of(&window(60)), Some(ws(1)));
    assert_eq!(rt.backend.frames[&window(60)], rect(0, 30, 1280, 1410));
    assert_eq!(rt.backend.frames[&window(10)], rect(1280, 30, 1280, 1410));
    assert!(rt.workspaces.deck(ws(6)).is_monocle());

    // 5. Dragging the last window `peer` (61) out of Workspace 6 onto Display 1 moves it
    // and exits Monocle on now-empty Workspace 6.
    rt.backend.mouse_down = false;
    send_drop(&mut rt, 61, (2200, 735), None, false, &outputs);
    assert_eq!(rt.workspaces.workspace_of(&window(61)), Some(ws(1)));
    assert!(!rt.workspaces.deck(ws(6)).is_monocle());
}

#[test]
fn exiting_fullscreen_mid_drag_after_cross_display_preview_restores_both_displays() {
    let outputs = two_desk_outputs();
    let main_full = rect(0, 30, 2560, 1410);
    let sec_full = rect(2560, 30, 2560, 1410);

    let mut rt = setup_runtime(
        "version = 1\n[settings]\nlayout = 'columns'\n",
        &[
            (60, ws(6), sec_full),
            (61, ws(6), sec_full),
            (10, ws(1), main_full),
        ],
        &outputs,
    );
    rt.workspaces
        .set_deck(ws(6), crate::workspace::DeckMode::Monocle);
    rt.workspaces.remember_focus(ws(6), &window(60));
    rt.layout_workspace(ws(6), sec_full, &AtomicBool::new(false));

    // Preview on Display 1 while Workspace 6 is in Monocle.
    rt.backend.mouse_down = true;
    send_drop(&mut rt, 60, (1280, 735), None, true, &outputs);
    assert_eq!(rt.backend.frames[&window(10)], rect(0, 30, 1280, 1410));

    // Toggle Fullscreen Layout off mid-drag (#619), then release on Display 1:
    // the drag is ignored, Display 1's `ghostty` is restored to full-screen, and
    // Workspace 6 restores its 2-column split without moving `60`.
    let toggle = WorkerCommand::Action(WorkerAction::ToggleFullscreenLayout, outputs.clone());
    rt.execute(toggle, &AtomicBool::new(false));
    assert!(!rt.workspaces.deck(ws(6)).is_monocle());

    rt.backend.mouse_down = false;
    let status = send_drop(&mut rt, 60, (1280, 735), None, false, &outputs);
    assert_eq!(status.drag_outline, None);
    assert_eq!(rt.workspaces.workspace_of(&window(60)), Some(ws(6)));
    assert_eq!(rt.backend.frames[&window(10)], main_full);
    assert_eq!(rt.backend.frames[&window(60)], rect(2560, 30, 1280, 1410));
    assert_eq!(rt.backend.frames[&window(61)], rect(3840, 30, 1280, 1410));
}

#[test]
fn cross_display_drag_onto_single_tile_previews_and_commits_every_direction() {
    let outputs = two_desk_outputs();
    let main_full = rect(0, 30, 2560, 1410);
    let sec_full = rect(2560, 30, 2560, 1410);

    let left_half = rect(0, 30, 1280, 1410);
    let right_half = rect(1280, 30, 1280, 1410);
    let top_half = rect(0, 30, 2560, 705);
    let bottom_half = rect(0, 735, 2560, 705);

    let cases = [
        ("center", (1280, 735), right_half, left_half),
        ("left-quarter", (300, 735), left_half, right_half),
        ("right-quarter", (2300, 735), right_half, left_half),
        ("top-quarter", (1280, 150), top_half, bottom_half),
        ("bottom-quarter", (1280, 1300), bottom_half, top_half),
        ("left-display-edge", (12, 735), left_half, right_half),
        ("right-display-edge", (2548, 735), right_half, left_half),
    ];

    for (label, point, expected_moved, expected_ghostty) in cases {
        let mut rt = setup_runtime(
            "version = 1\n[settings]\nlayout = 'dwindle'\n",
            &[
                (60, ws(6), sec_full),
                (61, ws(6), sec_full),
                (10, ws(1), main_full),
            ],
            &outputs,
        );
        let mut bounds = PointerBounds::point((3200, 60));
        bounds.extend(point);
        rt.backend.mouse_down = true;

        let preview = send_drop(&mut rt, 60, point, Some(bounds), true, &outputs);
        assert_eq!(
            rt.backend.frames[&window(10)],
            expected_ghostty,
            "{label}: live preview should slide Ghostty aside"
        );
        assert_eq!(
            rt.backend.frames[&window(61)],
            sec_full,
            "{label}: source sibling should expand while window 60 previews on target"
        );
        assert_eq!(
            preview.drag_outline.as_deref().cloned(),
            Some(UiDragOutline {
                display_id: "main-id".into(),
                screen: rect(0, 0, 2560, 1440),
                frame: expected_moved,
            }),
            "{label}: drag_outline should match exact landing slot"
        );

        rt.backend.mouse_down = false;
        let committed = send_drop(&mut rt, 60, point, Some(bounds), false, &outputs);
        assert_eq!(committed.drag_outline, None, "{label}");
        assert_eq!(
            rt.workspaces.workspace_of(&window(60)),
            Some(ws(1)),
            "{label}"
        );
        assert_eq!(rt.backend.frames[&window(60)], expected_moved, "{label}");
        assert_eq!(rt.backend.frames[&window(10)], expected_ghostty, "{label}");
        assert_eq!(rt.backend.frames[&window(61)], sec_full, "{label}");
    }

    // Center of a tall portrait tile in Dwindle splits vertically (`Direction::Down`).
    let three = desk_outputs();
    let portrait_full = rect(-1440, 30, 1440, 2530);
    let mut rt = setup_runtime(
        "version = 1\n[settings]\nlayout = 'dwindle'\n[[workspaces]]\nworkspace = 9\nmonitor = 'third-id'\n",
        &[(10, ws(1), main_full), (90, ws(9), portrait_full)],
        &three,
    );
    rt.backend.mouse_down = true;
    let preview = send_drop(&mut rt, 10, (-720, 1295), None, true, &three);
    assert_eq!(rt.backend.frames[&window(90)], rect(-1440, 30, 1440, 1265));
    assert_eq!(
        preview.drag_outline.as_deref().cloned(),
        Some(UiDragOutline {
            display_id: "third-id".into(),
            screen: rect(-1440, 0, 1440, 2560),
            frame: rect(-1440, 1295, 1440, 1265),
        })
    );
    rt.backend.mouse_down = false;
    send_drop(&mut rt, 10, (-720, 1295), None, false, &three);
    assert_eq!(rt.backend.frames[&window(90)], rect(-1440, 30, 1440, 1265));
    assert_eq!(
        rt.backend.frames[&window(10)],
        rect(-1440, 1295, 1440, 1265)
    );
}

#[test]
fn cross_display_display_edge_docks_beside_nested_destination_tiles() {
    let outputs = two_desk_outputs();
    let main_full = rect(0, 30, 2560, 1410);
    let sec_full = rect(2560, 30, 2560, 1410);

    // Stack 10 over 11 on Display 1, then drag 60 from Display 2 into Display 1's left edge band.
    let mut rt = setup_runtime(
        "version = 1\n[settings]\nlayout = 'columns'\n",
        &[
            (60, ws(6), sec_full),
            (10, ws(1), main_full),
            (11, ws(1), main_full),
        ],
        &outputs,
    );
    assert!(rt.workspaces.engine_mut(ws(1)).move_window_relative(
        &window(11),
        &window(10),
        Direction::Down
    ));
    rt.layout_workspace(ws(1), main_full, &AtomicBool::new(false));

    let mut bounds = PointerBounds::point((3200, 60));
    bounds.extend((10, 735));
    rt.backend.mouse_down = true;
    let preview = send_drop(&mut rt, 60, (10, 735), Some(bounds), true, &outputs);
    assert_eq!(
        preview.drag_outline.as_ref().map(|o| o.frame),
        Some(rect(0, 30, 1280, 1410))
    );
    assert_eq!(rt.backend.frames[&window(10)], rect(1280, 30, 1280, 705));
    assert_eq!(rt.backend.frames[&window(11)], rect(1280, 735, 1280, 705));

    rt.backend.mouse_down = false;
    send_drop(&mut rt, 60, (10, 735), Some(bounds), false, &outputs);
    assert_eq!(rt.backend.frames[&window(60)], rect(0, 30, 1280, 1410));
    assert_eq!(rt.backend.frames[&window(10)], rect(1280, 30, 1280, 705));
    assert_eq!(rt.backend.frames[&window(11)], rect(1280, 735, 1280, 705));
}

#[test]
fn cross_display_preview_restores_destination_on_return_retarget_or_abandon() {
    let outputs = desk_outputs();
    let main_full = rect(0, 30, 2560, 1410);
    let sec_full = rect(2560, 30, 2560, 1410);
    let third_full = rect(-1440, 30, 1440, 2530);

    let mut rt = setup_runtime(
        "version = 1\n[settings]\nlayout = 'columns'\n[[workspaces]]\nworkspace = 9\nmonitor = 'third-id'\n",
        &[
            (10, ws(1), main_full),
            (11, ws(1), main_full),
            (60, ws(6), sec_full),
            (90, ws(9), third_full),
        ],
        &outputs,
    );
    rt.backend.mouse_down = true;

    // 1. Preview on Secondary (`ws(6)`): `11` fills Main, `60` shrinks to left half of Secondary.
    send_drop(&mut rt, 10, (3840, 735), None, true, &outputs);
    assert_eq!(rt.backend.frames[&window(11)], main_full);
    assert_eq!(rt.backend.frames[&window(60)], rect(2560, 30, 1280, 1410));

    // 2. Move directly to Third (`ws(9)`): `60` on Secondary restores immediately while `90` slides!
    send_drop(&mut rt, 10, (-720, 1295), None, true, &outputs);
    assert_eq!(rt.backend.frames[&window(60)], sec_full);
    assert_eq!(rt.backend.frames[&window(90)], rect(-1440, 30, 720, 2530));

    // 3. Return to Main (`ws(1)`) over `10`'s own half: `90` on Third restores AND `11` returns to right half!
    let back = send_drop(&mut rt, 10, (400, 735), None, true, &outputs);
    assert_eq!(back.drag_outline, None);
    assert_eq!(rt.backend.frames[&window(90)], third_full);
    assert_eq!(rt.backend.frames[&window(11)], rect(1280, 30, 1280, 1410));

    // 4. Preview on Secondary again, then release back on Main WITHOUT an intermediate preview on Main.
    send_drop(&mut rt, 10, (3840, 735), None, true, &outputs);
    assert_eq!(rt.backend.frames[&window(60)], rect(2560, 30, 1280, 1410));
    rt.backend.mouse_down = false;
    send_drop(&mut rt, 10, (400, 735), None, false, &outputs);
    assert_eq!(rt.backend.frames[&window(60)], sec_full);
    assert_eq!(rt.workspaces.workspace_of(&window(10)), Some(ws(1)));

    // 5. Preview on Secondary, then abandon via an explicit action after a lost mouse-up (#395).
    rt.backend.mouse_down = true;
    send_drop(&mut rt, 10, (3840, 735), None, true, &outputs);
    assert_eq!(rt.backend.frames[&window(60)], rect(2560, 30, 1280, 1410));
    rt.backend.mouse_down = false;
    rt.execute(
        WorkerCommand::Action(WorkerAction::CycleFocus, outputs.clone()),
        &AtomicBool::new(false),
    );
    assert_eq!(rt.backend.frames[&window(60)], sec_full);
    assert_eq!(rt.backend.frames[&window(11)], rect(1280, 30, 1280, 1410));

    // 6. Preview on Secondary, then pause (`RestoreAll`) while button is still held.
    rt.backend.mouse_down = true;
    send_drop(&mut rt, 10, (3840, 735), None, true, &outputs);
    assert_eq!(rt.backend.frames[&window(60)], rect(2560, 30, 1280, 1410));
    rt.execute(
        WorkerCommand::RestoreAll(Some(outputs)),
        &AtomicBool::new(false),
    );
    assert_eq!(rt.backend.frames[&window(60)], sec_full);
    assert_eq!(rt.backend.frames[&window(11)], rect(1280, 30, 1280, 1410));
}

#[test]
fn drag_outline_covers_same_display_and_empty_cross_display_and_clears_when_inactive() {
    let outputs = two_desk_outputs();
    let main_full = rect(0, 30, 2560, 1410);

    // Two columns on Main (`10`, `11`), and an EMPTY Workspace 6 on Secondary with `single_window_max_width = 1600`.
    let mut rt = setup_runtime(
        "version = 1\n[settings]\nlayout = 'columns'\nsingle_window_max_width = 1600\n",
        &[(10, ws(1), main_full), (11, ws(1), main_full)],
        &outputs,
    );
    rt.backend.mouse_down = true;

    // Same-display swap over `11`'s center.
    let swap = send_drop(&mut rt, 10, (1920, 735), None, true, &outputs);
    assert_eq!(
        swap.drag_outline.as_deref().cloned(),
        Some(UiDragOutline {
            display_id: "main-id".into(),
            screen: rect(0, 0, 2560, 1440),
            frame: rect(1280, 30, 1280, 1410),
        })
    );

    // Same-display nested split near `11`'s top edge.
    let nest = send_drop(&mut rt, 10, (1920, 60), None, true, &outputs);
    assert_eq!(
        nest.drag_outline.as_deref().cloned(),
        Some(UiDragOutline {
            display_id: "main-id".into(),
            screen: rect(0, 0, 2560, 1440),
            frame: rect(0, 30, 2560, 705),
        })
    );

    // Empty Secondary display preview honors `single_window_max_width` centered on Secondary.
    let empty_target = send_drop(&mut rt, 10, (3840, 735), None, true, &outputs);
    assert_eq!(
        empty_target.drag_outline.as_deref().cloned(),
        Some(UiDragOutline {
            display_id: "secondary-id".into(),
            screen: rect(2560, 0, 2560, 1440),
            frame: rect(2560 + (2560 - 1600) / 2, 30, 1600, 1410),
        })
    );

    // DropTarget::None (hovering back over own half) clears `drag_outline`.
    let none = send_drop(&mut rt, 10, (400, 735), None, true, &outputs);
    assert_eq!(none.drag_outline, None);

    // Resize gesture never emits a `drag_outline`.
    let resize = WorkerCommand::Gesture(
        FinalGesture::Resize(window(10), rect(0, 30, 1400, 1410)),
        true,
        outputs.clone(),
    );
    let Some(WorkerResult::Status { result, .. }) = rt.execute(resize, &AtomicBool::new(false))
    else {
        panic!("expected worker status");
    };
    assert_eq!(result.unwrap().drag_outline, None);
}

#[test]
fn mid_drag_destination_switch_parks_saved_frame_and_clears_drag_outline() {
    let outputs = two_desk_outputs();
    let main_full = rect(0, 30, 2560, 1410);
    let sec_full = rect(2560, 30, 2560, 1410);

    let mut rt = setup_runtime(
        "version = 1\n[settings]\nlayout = 'columns'\n",
        &[
            (10, ws(1), main_full),
            (11, ws(1), main_full),
            (60, ws(6), sec_full),
        ],
        &outputs,
    );
    rt.backend.mouse_down = true;

    // Preview dragging `10` onto Secondary's right half: `60` shrinks to left half and `11` expands.
    let preview = send_drop(&mut rt, 10, (4500, 735), None, true, &outputs);
    assert!(preview.drag_outline.is_some());
    assert_eq!(rt.backend.frames[&window(60)], rect(2560, 30, 1280, 1410));
    assert_eq!(rt.backend.frames[&window(11)], main_full);

    // Switch Secondary from Workspace 6 to Workspace 7 while the mouse button is still held:
    // `suspend_gesture_preview` restores `11` and `60` BEFORE parking, so `parked-windows.json`
    // records `60`'s saved `sec_full` frame (never the temporary 1280-wide preview frame), and
    // `drag_outline` clears to `None`.
    let switch = send_action(&mut rt, WorkerAction::SwitchWorkspace(ws(7)), &outputs);
    assert_eq!(switch.drag_outline, None);
    assert_eq!(rt.backend.persisted.get(&window(60)), Some(&sec_full));
    assert_eq!(rt.backend.frames[&window(11)], rect(1280, 30, 1280, 1410));

    // Releasing at the same point drops `10` onto Workspace 7 (#550), and switching back to
    // Workspace 6 restores `60` at its full saved frame.
    rt.backend.mouse_down = false;
    send_drop(&mut rt, 10, (4500, 735), None, false, &outputs);
    assert_eq!(rt.workspaces.workspace_of(&window(10)), Some(ws(7)));

    send_action(&mut rt, WorkerAction::SwitchWorkspace(ws(6)), &outputs);
    assert_eq!(rt.backend.frames[&window(60)], sec_full);
}

#[test]
fn target_snapshot_invalidation_clears_stale_outline_and_reresolves_replaced_tile() {
    let outputs = two_desk_outputs();
    let main_full = rect(0, 30, 2560, 1410);
    let sec_full = rect(2560, 30, 2560, 1410);

    // 1. Layout change on destination workspace during a held drag clears `drag_outline`.
    let mut rt = setup_runtime(
        "version = 1\n[settings]\nlayout = 'columns'\n",
        &[
            (10, ws(1), main_full),
            (11, ws(1), main_full),
            (60, ws(6), sec_full),
        ],
        &outputs,
    );
    rt.backend.mouse_down = true;
    let preview = send_drop(&mut rt, 10, (3840, 60), None, true, &outputs);
    assert!(preview.drag_outline.is_some());

    // A second tile binds on Workspace 6 while the drag is held: `target_snapshot` no longer matches.
    rt.backend.frames.insert(window(62), sec_full);
    bind(&mut rt, ws(6), &window(62));
    let visible = rt.visible_workspaces(&outputs);
    assert_eq!(
        rt.status_for_visible(0, &visible, &outputs).drag_outline,
        None
    );

    // 2. Native-tab replacement on `60` -> `61` keeps the same `LayoutTree` slot, but `slot_for_window(60)`
    // is now `None`, so releasing at the identical point `(3840, 60)` re-resolves against `61` and splits above it.
    let mut tab_win = window(60);
    tab_win.app.pid = 60;
    let replaced = crate::PhysicalWindowId {
        app: tab_win.app.clone(),
        window_id: 61,
    };
    let mut initial_obs = observation_for_windows(
        "com.example.Main",
        &window(10),
        &[(window(10), main_full), (window(11), main_full)],
    );
    initial_obs
        .applications
        .extend(observation_for("com.example.Tab", &tab_win, sec_full).applications);
    let backend = FakeBackend {
        frames: [
            (window(10), main_full),
            (window(11), main_full),
            (tab_win.clone(), sec_full),
            (replaced.clone(), sec_full),
        ]
        .into_iter()
        .collect(),
        observation: Some(initial_obs),
        focused: Some(window(10)),
        frontmost: Some(window(10).app),
        ..FakeBackend::default()
    };
    let config = Config::parse("version = 1\n[settings]\nlayout = 'columns'\n").unwrap();
    let mut rt = runtime_with_config(backend, config);
    bind(&mut rt, ws(1), &window(10));
    bind(&mut rt, ws(1), &window(11));
    bind(&mut rt, ws(6), &tab_win);
    send_action(&mut rt, WorkerAction::Retile, &outputs);

    let original_slot = rt.workspaces.engine(ws(6)).slot_for_window(&tab_win);
    rt.backend.mouse_down = true;
    send_drop(&mut rt, 10, (3840, 60), None, true, &outputs);

    // Background `Retile` observes `tab_win` replaced in-place by `replaced` in the same native tab group.
    rt.backend.frames.remove(&tab_win);
    rt.backend.frames.insert(replaced.clone(), sec_full);
    rt.backend.focused = Some(replaced.clone());
    rt.backend.frontmost = Some(replaced.app.clone());
    let mut obs = observation_for_windows(
        "com.example.Main",
        &window(10),
        &[
            (window(10), rt.backend.frames[&window(10)]),
            (window(11), rt.backend.frames[&window(11)]),
        ],
    );
    obs.applications
        .extend(observation_for("com.example.Tab", &replaced, sec_full).applications);
    obs.mouse_down = false;
    rt.backend.observation = Some(obs);
    send_action(&mut rt, WorkerAction::Retile, &outputs);
    assert_eq!(
        rt.workspaces.engine(ws(6)).slot_for_window(&replaced),
        original_slot
    );
    assert_eq!(rt.workspaces.engine(ws(6)).slot_for_window(&tab_win), None);

    rt.backend.mouse_down = false;
    let commit = send_drop(&mut rt, 10, (3840, 60), None, false, &outputs);
    assert_eq!(commit.drag_outline, None);
    assert_eq!(rt.backend.frames[&window(10)], rect(2560, 30, 2560, 705));
    assert_eq!(rt.backend.frames[&replaced], rect(2560, 735, 2560, 705));
}
#[test]
fn superseded_gesture_and_undo_arrangement_restore_previous_source_and_target_workspaces() {
    let outputs = two_desk_outputs();
    let main_full = rect(0, 30, 2560, 1410);
    let sec_full = rect(2560, 30, 2560, 1410);

    let mut rt = setup_runtime(
        "version = 1\n[settings]\nlayout = 'columns'\n",
        &[
            (10, ws(1), main_full),
            (11, ws(1), main_full),
            (60, ws(6), sec_full),
            (61, ws(6), sec_full),
        ],
        &outputs,
    );
    rt.backend.mouse_down = true;

    // Preview `10` (Workspace 1) onto Workspace 6: `11` on Workspace 1 expands to full width.
    send_drop(&mut rt, 10, (3200, 735), None, true, &outputs);
    assert_eq!(rt.backend.frames[&window(11)], main_full);

    // Supersede with a drag preview of `60` on Workspace 6: `other.workspace` (Workspace 1) is restored!
    send_drop(&mut rt, 60, (4500, 735), None, true, &outputs);
    assert_eq!(rt.backend.frames[&window(11)], rect(1280, 30, 1280, 1410));

    // `UndoArrangement` mid-drag abandons any active gesture cleanly.
    assert!(rt.gesture.is_some());
    rt.execute(
        WorkerCommand::UndoArrangement(Some(outputs)),
        &AtomicBool::new(false),
    );
    assert!(rt.gesture.is_none());
}

#[test]
fn managed_display_scope_ignores_cross_display_drag_onto_unmanaged_display() {
    let outputs = two_desk_outputs();
    let main_full = rect(0, 30, 2560, 1410);
    let sec_full = rect(2560, 30, 2560, 1410);

    let backend = FakeBackend {
        frames: [
            (window(10), main_full),
            (window(11), main_full),
            (window(60), sec_full),
        ]
        .into_iter()
        .collect(),
        focused: Some(window(10)),
        frontmost: Some(window(10).app),
        mouse_down: true,
        ..FakeBackend::default()
    };
    let config = Config::parse("version = 1\n[settings]\nlayout = 'columns'\n").unwrap();
    let mut rt = WorkspaceRuntime::with_backend_and_config(
        ManagementScope::Main,
        backend,
        HashMap::new(),
        config,
    );
    bind(&mut rt, ws(1), &window(10));
    bind(&mut rt, ws(1), &window(11));
    bind(&mut rt, ws(6), &window(60));
    rt.layout_workspace(ws(1), main_full, &AtomicBool::new(false));

    assert_eq!(rt.shown_at((3840, 735), &outputs), None);

    // Split mode: dragging from managed Main onto unmanaged Secondary neither outlines nor touches `60`.
    rt.backend.calls.clear();
    let preview = send_drop(&mut rt, 10, (3840, 735), None, true, &outputs);
    assert_eq!(preview.drag_outline, None);
    assert_eq!(rt.backend.frames[&window(60)], sec_full);
    assert!(
        rt.backend
            .calls
            .iter()
            .all(|call| !matches!(call, BackendCall::Apply(w, _) if *w == window(60)))
    );

    rt.backend.mouse_down = false;
    send_drop(&mut rt, 10, (3840, 735), None, false, &outputs);
    assert_eq!(rt.workspaces.workspace_of(&window(10)), Some(ws(1)));
    assert_eq!(rt.backend.frames[&window(10)], rect(0, 30, 1280, 1410));

    // Fullscreen Layout on Main: dragging onto unmanaged Secondary is likewise ignored.
    send_action(&mut rt, WorkerAction::ToggleFullscreenLayout, &outputs);
    rt.backend.mouse_down = true;
    let fs_preview = send_drop(&mut rt, 10, (3840, 735), None, true, &outputs);
    assert_eq!(fs_preview.drag_outline, None);
    rt.backend.mouse_down = false;
    send_drop(&mut rt, 10, (3840, 735), None, false, &outputs);
    assert_eq!(rt.workspaces.workspace_of(&window(10)), Some(ws(1)));
}

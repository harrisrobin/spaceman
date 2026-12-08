//! `ctl move-window --window ID WORKSPACE [--display ID] [--follow]`: a client such as a remote
//! panel moves one window, focused or not, shown or parked, without switching any display.
//! Focus and the pointer stay where they are unless the moved window had focus and left the
//! screen; `--follow` lets them follow it as the Desk Switcher's move does. Also
//! `ctl switch-target WORKSPACE --display ID`, which names any display's workspace, even empty.

use super::*;

const PER_DISPLAY: &str =
    "version = 1\n[settings]\nper_display_workspaces = true\nmouse_follows_focus = \"window\"\n";
const SHARED: &str = "version = 1\n[settings]\nmouse_follows_focus = \"window\"\n";

fn sec_ws(n: u8) -> WorkspaceId {
    WorkspaceId::for_pool(1, n).unwrap()
}

fn sec_window(id: u32) -> crate::PhysicalWindowId {
    crate::PhysicalWindowId {
        app: AppInstanceId {
            pid: 2,
            launched_at: 1,
        },
        window_id: id,
    }
}

fn move_window(
    window: u32,
    workspace: WorkspaceId,
    display: Option<&str>,
    follow: bool,
) -> WorkerAction {
    WorkerAction::MoveWindow {
        window,
        workspace,
        display: display.map(Into::into),
        follow,
    }
}

fn try_act(
    rt: &mut WorkspaceRuntime<FakeBackend>,
    action: WorkerAction,
) -> Result<CycleStatus, WorkerError> {
    let Some(WorkerResult::Status { result, .. }) = rt.execute(
        WorkerCommand::Action(action, outputs()),
        &AtomicBool::new(false),
    ) else {
        panic!("missing worker status");
    };
    result
}

fn act(rt: &mut WorkspaceRuntime<FakeBackend>, action: WorkerAction) -> CycleStatus {
    match try_act(rt, action) {
        Ok(status) => status,
        Err(error) => panic!("refused: {error}"),
    }
}

fn refusal(rt: &mut WorkspaceRuntime<FakeBackend>, action: WorkerAction) -> String {
    match try_act(rt, action) {
        Ok(_) => panic!("not refused"),
        Err(error) => error.to_string(),
    }
}

fn focus_calls(rt: &WorkspaceRuntime<FakeBackend>) -> Vec<crate::PhysicalWindowId> {
    rt.backend
        .calls
        .iter()
        .filter_map(|call| match call {
            BackendCall::Focus(window) => Some(window.clone()),
            _ => None,
        })
        .collect()
}

fn warps(rt: &WorkspaceRuntime<FakeBackend>) -> usize {
    rt.backend
        .calls
        .iter()
        .filter(|call| matches!(call, BackendCall::WarpPointer(_)))
        .count()
}

/// Main shows its 1 (windows 10 and 11); Secondary shows its 1 (window 20) and hides window 30
/// on its own Workspace 3, parked. Focus is on window 10 and the pointer rests on it.
fn desks(config: &str) -> WorkspaceRuntime<FakeBackend> {
    let hidden = sec_window(30);
    let mut backend = FakeBackend {
        focused: Some(window(10)),
        frontmost: Some(window(10).app),
        pointer: Some((100, 100)),
        ..FakeBackend::default()
    };
    backend.frames.insert(window(10), frame(50));
    backend.frames.insert(window(11), frame(500));
    backend.frames.insert(sec_window(20), frame(1050));
    backend
        .frames
        .insert(hidden.clone(), main_parked_frame(frame(1100)));
    let config = Config::parse(config).unwrap();
    let mut rt = WorkspaceRuntime::with_backend_and_config(
        ManagementScope::Both,
        backend,
        [(hidden.clone(), frame(1100))].into_iter().collect(),
        config,
    );
    rt.note_outputs(&outputs());
    bind(&mut rt, ws(1), &window(10));
    bind(&mut rt, ws(1), &window(11));
    if rt.config.per_display_workspaces() {
        bind(&mut rt, sec_ws(1), &sec_window(20));
        bind(&mut rt, sec_ws(3), &hidden);
    } else {
        // Shared workspaces: 6 shows on Secondary and 7 hides window 30.
        bind(&mut rt, ws(6), &sec_window(20));
        bind(&mut rt, ws(7), &hidden);
    }
    rt.backend.calls.clear();
    rt
}

/// Nothing about where the user is changed: same displays, same focus, pointer untouched.
fn assert_user_undisturbed(rt: &WorkspaceRuntime<FakeBackend>, status: &CycleStatus) {
    assert_eq!(status.active, vec![ws(1), sec_ws(1)]);
    assert_eq!(rt.backend.focused, Some(window(10)));
    assert!(
        focus_calls(rt).is_empty(),
        "focus moved: {:?}",
        focus_calls(rt)
    );
    assert_eq!(warps(rt), 0);
    assert_eq!(rt.backend.pointer, Some((100, 100)));
}

#[test]
fn a_parked_window_comes_to_its_displays_visible_workspace_without_focus() {
    let mut rt = desks(PER_DISPLAY);

    // A bare 1 is Workspace 1 of window 30's own display, Secondary.
    let status = act(&mut rt, move_window(30, ws(1), None, false));

    assert_user_undisturbed(&rt, &status);
    assert_eq!(rt.workspaces.workspace_of(&sec_window(30)), Some(sec_ws(1)));
    assert!(!rt.parked.contains_key(&sec_window(30)));
    let landed = rt.backend.frames[&sec_window(30)];
    assert!(outputs().displays()[1].frame.contains_center(landed));
}

#[test]
fn a_visible_unfocused_window_goes_to_a_hidden_workspace() {
    let mut rt = desks(PER_DISPLAY);

    let status = act(&mut rt, move_window(11, ws(4), None, false));

    assert_user_undisturbed(&rt, &status);
    assert_eq!(rt.workspaces.workspace_of(&window(11)), Some(ws(4)));
    assert!(rt.parked.contains_key(&window(11)));
}

#[test]
fn an_unfocused_window_lands_on_another_displays_visible_workspace_and_focus_stays() {
    let mut rt = desks(PER_DISPLAY);

    let status = act(&mut rt, move_window(11, ws(1), Some("secondary-id"), false));

    assert_user_undisturbed(&rt, &status);
    assert_eq!(rt.workspaces.workspace_of(&window(11)), Some(sec_ws(1)));
    let landed = rt.backend.frames[&window(11)];
    assert!(outputs().displays()[1].frame.contains_center(landed));
}

#[test]
fn a_window_goes_to_an_empty_workspace_on_another_display() {
    let mut rt = desks(PER_DISPLAY);
    assert!(rt.workspaces.windows(sec_ws(5)).is_empty());

    let status = act(&mut rt, move_window(11, ws(5), Some("secondary-id"), false));

    assert_user_undisturbed(&rt, &status);
    assert_eq!(rt.workspaces.workspace_of(&window(11)), Some(sec_ws(5)));
    assert!(rt.parked.contains_key(&window(11)));
}

#[test]
fn the_focused_window_leaving_the_screen_hands_focus_on_without_the_pointer() {
    let mut rt = desks(PER_DISPLAY);

    let status = act(&mut rt, move_window(10, ws(4), None, false));

    assert_eq!(status.active, vec![ws(1), sec_ws(1)]);
    assert_eq!(rt.workspaces.workspace_of(&window(10)), Some(ws(4)));
    assert_eq!(rt.backend.focused, Some(window(11)));
    assert_eq!(warps(&rt), 0);
}

#[test]
fn the_focused_window_landing_on_another_display_keeps_focus_without_the_pointer() {
    let mut rt = desks(PER_DISPLAY);

    rt.workspaces
        .set_deck(sec_ws(1), crate::workspace::DeckMode::Monocle);

    let status = act(&mut rt, move_window(10, ws(1), Some("secondary-id"), false));

    assert_eq!(status.active, vec![ws(1), sec_ws(1)]);
    assert_eq!(rt.workspaces.workspace_of(&window(10)), Some(sec_ws(1)));
    // Focus is asked for again on the window that had it, so Option+Tab history and the
    // Fullscreen Layout's front window follow it to its new workspace.
    assert_eq!(focus_calls(&rt), vec![window(10)]);
    assert_eq!(rt.backend.focused, Some(window(10)));
    assert_eq!(rt.focus.history().current, Some(sec_ws(1)));
    assert_eq!(rt.workspaces.last_focused_tile(sec_ws(1)), Some(SlotId(10)));
    assert_eq!(warps(&rt), 0);
}

#[test]
fn follow_lets_focus_follow_the_window_on_screen_without_switching_or_the_pointer() {
    let mut rt = desks(PER_DISPLAY);

    let status = act(&mut rt, move_window(11, ws(1), Some("secondary-id"), true));

    assert_eq!(status.active, vec![ws(1), sec_ws(1)]);
    assert_eq!(rt.workspaces.workspace_of(&window(11)), Some(sec_ws(1)));
    assert_eq!(rt.backend.focused, Some(window(11)));
    // As with the Desk Switcher's move, the pointer stays, whatever Mouse follows focus says.
    assert_eq!(warps(&rt), 0);
    assert_eq!(rt.backend.pointer, Some((100, 100)));

    // Onto a hidden workspace nothing follows: no switch, focus stays.
    let mut rt = desks(PER_DISPLAY);
    let status = act(&mut rt, move_window(11, ws(4), None, true));
    assert_user_undisturbed(&rt, &status);
    assert_eq!(rt.workspaces.workspace_of(&window(11)), Some(ws(4)));
}

#[test]
fn shared_workspaces_keep_what_a_number_means() {
    let mut rt = desks(SHARED);

    // Workspace 6 shows on Secondary; 1 is Main's.
    let status = act(&mut rt, move_window(30, ws(6), None, false));
    assert_eq!(status.active, vec![ws(1), ws(6)]);
    assert_eq!(rt.workspaces.workspace_of(&sec_window(30)), Some(ws(6)));
    assert_eq!(rt.backend.focused, Some(window(10)));
    assert!(focus_calls(&rt).is_empty());

    // --display only confirms where the workspace lives.
    act(&mut rt, move_window(11, ws(6), Some("secondary-id"), false));
    assert_eq!(rt.workspaces.workspace_of(&window(11)), Some(ws(6)));
    assert_eq!(
        refusal(&mut rt, move_window(11, ws(1), Some("secondary-id"), false)),
        "Workspace 1 is not on display secondary-id"
    );
    assert_eq!(rt.workspaces.workspace_of(&window(11)), Some(ws(6)));
}

#[test]
fn move_window_refusals_change_nothing() {
    let mut rt = desks(PER_DISPLAY);
    // An id no workspace has is looked for once more in a fresh observation.
    let mut observed = observation_for_windows(
        "com.example.Test",
        &window(10),
        &[(window(10), frame(50)), (window(11), frame(500))],
    );
    let mut secondary = observation_for_windows(
        "com.example.Other",
        &sec_window(20),
        &[
            (sec_window(20), frame(1050)),
            (sec_window(30), main_parked_frame(frame(1100))),
        ],
    );
    observed.applications.append(&mut secondary.applications);
    rt.backend.observation = Some(observed);

    assert_eq!(
        refusal(&mut rt, move_window(99, ws(4), None, false)),
        "No workspace has window 99"
    );
    assert_eq!(
        refusal(&mut rt, move_window(11, ws(4), Some("unplugged-id"), false)),
        "Display unplugged-id is not connected"
    );
    assert_eq!(rt.workspaces.workspace_of(&window(11)), Some(ws(1)));
    assert_user_undisturbed(&rt, &rt.status(0, &outputs()));
}

#[test]
fn switch_target_display_shows_an_empty_workspace_on_that_display() {
    let mut rt = desks(PER_DISPLAY);
    assert!(rt.workspaces.windows(sec_ws(5)).is_empty());

    let status = act(
        &mut rt,
        WorkerAction::SwitchTarget {
            workspace: ws(5),
            target: None,
            display: Some("secondary-id".into()),
            from_control: true,
        },
    );

    assert_eq!(status.active, vec![ws(1), sec_ws(5)]);
    assert!(rt.parked.contains_key(&sec_window(20)));

    let refused = refusal(
        &mut rt,
        WorkerAction::SwitchTarget {
            workspace: ws(2),
            target: None,
            display: Some("unplugged-id".into()),
            from_control: true,
        },
    );
    assert_eq!(refused, "Display unplugged-id is not connected");
}

const PER_DISPLAY_NAMED: &str = "version = 1\n[settings]\nper_display_workspaces = true\nmouse_follows_focus = \"window\"\n[[workspaces]]\nworkspace = \"D\"\nmonitor = \"secondary\"\n";

#[test]
fn a_named_workspace_works_as_for_switch_target_and_refuses_another_display() {
    let mut rt = desks(PER_DISPLAY_NAMED);
    let d = WorkspaceId::named('D').unwrap();

    // D lives on Secondary and is hidden: the window is parked there, nothing else moves.
    let status = act(&mut rt, move_window(11, d, None, false));
    assert_user_undisturbed(&rt, &status);
    assert_eq!(rt.workspaces.workspace_of(&window(11)), Some(d));
    assert!(rt.parked.contains_key(&window(11)));

    act(&mut rt, move_window(30, d, Some("secondary-id"), false));
    assert_eq!(rt.workspaces.workspace_of(&sec_window(30)), Some(d));

    assert_eq!(
        refusal(&mut rt, move_window(10, d, Some("main-id"), false)),
        "Workspace D is not on display main-id"
    );
    assert_eq!(rt.workspaces.workspace_of(&window(10)), Some(ws(1)));
}

#[test]
fn switch_target_display_refuses_a_workspace_not_on_that_display() {
    let mut rt = desks(PER_DISPLAY_NAMED);
    let d = WorkspaceId::named('D').unwrap();

    let refused = refusal(
        &mut rt,
        WorkerAction::SwitchTarget {
            workspace: d,
            target: None,
            display: Some("main-id".into()),
            from_control: true,
        },
    );

    assert_eq!(refused, "Workspace D is not on display main-id");
    assert_user_undisturbed(&rt, &rt.status(0, &outputs()));
}

/// Whether the worker reports that `action` ran an observation cycle of its own.
fn observed(rt: &mut WorkspaceRuntime<FakeBackend>, action: WorkerAction) -> bool {
    let Some(WorkerResult::Status { observed, .. }) = rt.execute(
        WorkerCommand::Action(action, outputs()),
        &AtomicBool::new(false),
    ) else {
        panic!("missing worker status");
    };
    observed
}

#[test]
fn an_unknown_id_refusal_reports_its_own_observation_so_it_stays_readable() {
    let mut rt = desks(PER_DISPLAY);
    rt.backend.observation = Some(observation_for_windows(
        "com.example.Test",
        &window(10),
        &[(window(10), frame(50)), (window(11), frame(500))],
    ));

    // Looked for once more in a fresh observation, then refused: the main loop counts that
    // observation as its refresh instead of retiling at once and clearing `last_error`.
    assert!(observed(&mut rt, move_window(99, ws(4), None, false)));
    // Refused or done without observing: nothing to report.
    assert!(!observed(
        &mut rt,
        move_window(11, ws(4), Some("unplugged-id"), false)
    ));
    assert!(!observed(&mut rt, move_window(11, ws(4), None, false)));
    assert!(!observed(&mut rt, WorkerAction::Retile));
}

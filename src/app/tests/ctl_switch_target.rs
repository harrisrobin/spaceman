//! `ctl switch-target` with `settings.per_display_workspaces` (#908): a number names the
//! focused display's workspace, as `ctl switch`'s does, and `--window`/`--slot` reach the
//! display whose workspace of that number holds the window. The Desk Switcher, which names
//! its exact workspace, is not remapped.

use super::*;
use crate::window_mru::SwitchWindowTarget;

const PER_DISPLAY: &str = "version = 1\n[settings]\nper_display_workspaces = true\n";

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

fn ctl(workspace: WorkspaceId, target: Option<SwitchWindowTarget>) -> WorkerAction {
    WorkerAction::SwitchTarget {
        workspace,
        target,
        display: None,
        from_control: true,
    }
}

fn act(rt: &mut WorkspaceRuntime<FakeBackend>, action: WorkerAction) -> CycleStatus {
    let Some(WorkerResult::Status { result, .. }) = rt.execute(
        WorkerCommand::Action(action, outputs()),
        &AtomicBool::new(false),
    ) else {
        panic!("missing worker status");
    };
    result.unwrap()
}

/// Main shows its 1 (window 10), Secondary shows its 1 (window 20) and hides window 30 on its
/// own Workspace 3, parked. Focus is on `focused`.
fn desks(focused: &crate::PhysicalWindowId) -> WorkspaceRuntime<FakeBackend> {
    let hidden = sec_window(30);
    let mut backend = FakeBackend {
        focused: Some(focused.clone()),
        frontmost: Some(focused.app.clone()),
        ..FakeBackend::default()
    };
    backend.frames.insert(window(10), frame(50));
    backend.frames.insert(sec_window(20), frame(1050));
    backend
        .frames
        .insert(hidden.clone(), main_parked_frame(frame(1100)));
    let config = Config::parse(PER_DISPLAY).unwrap();
    let mut rt = WorkspaceRuntime::with_backend_and_config(
        ManagementScope::Both,
        backend,
        [(hidden.clone(), frame(1100))].into_iter().collect(),
        config,
    );
    rt.note_outputs(&outputs());
    bind(&mut rt, ws(1), &window(10));
    bind(&mut rt, sec_ws(1), &sec_window(20));
    bind(&mut rt, sec_ws(3), &hidden);
    rt
}

#[test]
fn switch_target_window_reaches_its_own_display_workspace() {
    let mut rt = desks(&window(10));

    let status = act(&mut rt, ctl(ws(3), Some(SwitchWindowTarget::Window(30))));

    assert_eq!(status.active, vec![ws(1), sec_ws(3)]);
    assert_eq!(rt.backend.focused, Some(sec_window(30)));
    assert!(!rt.parked.contains_key(&sec_window(30)));
}

#[test]
fn switch_target_number_means_the_focused_display_and_the_switcher_stays_exact() {
    let mut rt = desks(&sec_window(20));

    let status = act(&mut rt, ctl(ws(3), None));
    assert_eq!(status.active, vec![ws(1), sec_ws(3)]);

    // The Desk Switcher's own Workspace 2 of Main stays Main's.
    let status = act(
        &mut rt,
        WorkerAction::SwitchTarget {
            workspace: ws(2),
            target: None,
            display: None,
            from_control: false,
        },
    );
    assert_eq!(status.active, vec![ws(2), sec_ws(3)]);
}

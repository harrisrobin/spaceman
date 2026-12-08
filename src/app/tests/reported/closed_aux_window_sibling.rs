//! #906: closing an app's floating (or ignored) auxiliary window on the shown
//! workspace made macOS hand focus to the app's main window parked on a hidden
//! workspace, and focus follow switched there. The #876 guard read the focus
//! history, which never holds an ignored window and drops a float once it
//! closes, so by the time the main window took focus the history pointed at
//! nothing on the shown workspace and the guard let the follow through.
//! Reported by @0froq.

use super::super::*;

/// One worker cycle the way the runtime runs it, focus history reconciled after.
fn retile(rt: &mut WorkspaceRuntime<FakeBackend>, cancelled: &AtomicBool) {
    match rt.execute(
        WorkerCommand::Action(WorkerAction::Retile, outputs()),
        cancelled,
    ) {
        Some(WorkerResult::Status { result: Ok(_), .. }) => {}
        _ => panic!("expected a successful retile"),
    }
}

fn app_win(pid: i32, id: u32) -> crate::PhysicalWindowId {
    crate::PhysicalWindowId {
        app: AppInstanceId {
            pid,
            launched_at: 1,
        },
        window_id: id,
    }
}

fn app_obs(
    bundle_id: &str,
    app: &AppInstanceId,
    focused: Option<&crate::PhysicalWindowId>,
    windows: &[(&crate::PhysicalWindowId, crate::Rect, &str)],
) -> crate::AppObservation {
    crate::AppObservation::Complete {
        app: crate::ObservedApplication {
            id: app.clone(),
            bundle_id: bundle_id.into(),
        },
        focused: focused.cloned(),
        windows: windows
            .iter()
            .map(|(window, frame, title)| crate::ObservedWindow {
                id: (*window).clone(),
                frame: *frame,
                resizable: true,
                title: Some((*title).into()),
                document: None,
            })
            .collect(),
    }
}

/// Opens the auxiliary window on workspace 1 under a rule with `action`,
/// closes it while macOS hands focus to the main window parked on workspace 2,
/// and checks the display stays on workspace 1.
fn closing_aux_window_stays_on_its_workspace(action: &str, floats: bool) {
    let aux = app_win(1, 10);
    let main = app_win(1, 11);
    let other = app_win(2, 20);
    let ws1 = WorkspaceId::ONE;
    let ws2 = WorkspaceId::new(2).unwrap();
    let observe = |focused: Option<&crate::PhysicalWindowId>,
                   aux_frame: Option<crate::Rect>,
                   other_frame: crate::Rect| {
        // The app stays running once its window closes, listing none.
        let aux_windows: Vec<_> = aux_frame
            .map(|aux_frame| (&aux, aux_frame, "Aux"))
            .into_iter()
            .collect();
        crate::NativeObservation {
            cycle: 0,
            mouse_down: false,
            applications: vec![
                app_obs("com.example.AppA", &aux.app, focused, &aux_windows),
                app_obs(
                    "com.example.AppB",
                    &other.app,
                    None,
                    &[(&other, other_frame, "Other")],
                ),
            ],
        }
    };

    let backend = FakeBackend {
        frames: [
            (aux.clone(), frame(50)),
            (other.clone(), frame(500)),
            (main.clone(), main_parked_frame(frame(50))),
        ]
        .into(),
        focused: Some(aux.clone()),
        frontmost: Some(aux.app.clone()),
        observation: Some(observe(Some(&aux), Some(frame(50)), frame(500))),
        ..FakeBackend::default()
    };
    let mut rt = runtime_with_parked(backend, [(main.clone(), frame(50))]);
    rt.replace_config(
        Config::parse(&format!(
            "version = 1\n[[rules]]\nbundle_id = 'com.example.AppA'\ntitle = 'Aux'\n\
             action = '{action}'\n"
        ))
        .unwrap(),
    );
    bind(&mut rt, ws1, &other);
    bind(&mut rt, ws2, &main);
    let cancelled = AtomicBool::new(false);

    for _ in 0..2 {
        let aux_frame = rt.backend.frames[&aux];
        let other_frame = rt.backend.frames[&other];
        rt.backend.observation = Some(observe(Some(&aux), Some(aux_frame), other_frame));
        retile(&mut rt, &cancelled);
    }
    assert!(rt.is_visible(ws1, &outputs()));
    assert!(!rt.is_visible(ws2, &outputs()));
    assert_eq!(rt.workspaces.workspace_of(&aux), None);
    let expected_float = floats.then_some(ws1);
    assert_eq!(rt.workspaces.floating_workspace_of(&aux), expected_float);

    // The user closes the auxiliary window: it is gone everywhere while its app
    // stays frontmost with no focused window. A float leaves the focus history here.
    let other_frame = rt.backend.frames[&other];
    rt.backend.frames.remove(&aux);
    rt.backend.server_frames.remove(&aux);
    rt.backend.focused = None;
    rt.backend.frontmost = Some(aux.app.clone());
    rt.backend.observation = Some(observe(None, None, other_frame));
    retile(&mut rt, &cancelled);
    assert!(rt.is_visible(ws1, &outputs()));
    assert!(!rt.is_visible(ws2, &outputs()));
    assert_eq!(rt.workspaces.floating_workspace_of(&aux), None);

    // Then macOS makes the parked main window key.
    let other_frame = rt.backend.frames[&other];
    rt.backend.focused = Some(main.clone());
    rt.backend.frontmost = Some(main.app.clone());
    rt.backend.observation = Some(observe(None, None, other_frame));
    retile(&mut rt, &cancelled);

    assert!(rt.is_visible(ws1, &outputs()));
    assert!(!rt.is_visible(ws2, &outputs()));
    assert_eq!(rt.workspaces.workspace_of(&main), Some(ws2));
    assert!(rt.parked.contains_key(&main));
    assert_eq!(rt.backend.focused.as_ref(), Some(&other));

    // An explicit later activation of the main window still reveals workspace 2.
    rt.backend.focused = Some(other.clone());
    rt.backend.frontmost = Some(other.app.clone());
    retile(&mut rt, &cancelled);
    assert!(rt.is_visible(ws1, &outputs()));
    rt.backend.focused = Some(main.clone());
    rt.backend.frontmost = Some(main.app.clone());
    retile(&mut rt, &cancelled);
    assert!(rt.is_visible(ws2, &outputs()));
}

#[test]
fn closing_floating_aux_window_does_not_switch_to_parked_main_windows_workspace() {
    closing_aux_window_stays_on_its_workspace("float", true);
}

#[test]
fn closing_ignored_aux_window_does_not_switch_to_parked_main_windows_workspace() {
    closing_aux_window_stays_on_its_workspace("ignore", false);
}

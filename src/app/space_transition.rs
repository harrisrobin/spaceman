//! macOS Space slides (Mission Control desktops, native fullscreen). While one
//! runs, windows from the outgoing and incoming Spaces are on screen together
//! and Accessibility writes to the incoming Space's windows can fail, so
//! background cycles wait for the slide to settle instead of laying out a mix
//! of both Spaces (#334, #745) or rolling back a focus follow and re-homing the
//! window it revealed (#329), and a parked window macOS puts back on screen
//! when an app leaves its fullscreen Space is parked again, not re-homed (#489),
//! as is one an app with a native fullscreen window focused moves on screen (#795).

use super::focus::FAILED_FOLLOW_RETRY_WINDOW;
use super::*;

/// How long after a Space slide settles the windows it brought on screen are
/// taken as the display's whole desktop (#431).
const SLIDE_ARRIVAL_WINDOW: Duration = Duration::from_secs(2);
/// How recently `NSWorkspaceDidUnhideApplicationNotification` must have fired
/// to explain an off-screen app returning on the current Space (`⌘H` unhide).
const APP_UNHIDE_GRACE: Duration = Duration::from_secs(1);

/// Window-server continuity across settled cycles: detects activation-started
/// cross-Space slides before macOS posts `NSWorkspaceActiveSpaceDidChangeNotification`
/// (#745) and tracks pre-existing `.optionAll` window IDs for native-tab proof (#615).
#[derive(Default)]
pub(super) struct SpaceTransitionState {
    settled_at: Option<Instant>,
    settled_frontmost: Option<AppInstanceId>,
    settled_focused: Option<crate::PhysicalWindowId>,
    settled_onscreen: HashSet<u32>,
    settled_offscreen: HashSet<u32>,
    /// Last `(frontmost, focused)` pair evaluated for an activation hold since
    /// the last settled cycle, so an expired probe never re-arms on the same
    /// activation when macOS stays on the current Space.
    probed: Option<(Option<AppInstanceId>, Option<crate::PhysicalWindowId>)>,
    /// Start of a pre-notification cross-Space activation hold and its app.
    activation_hold: Option<(Instant, AppInstanceId)>,
    /// Whether the latest Mission Control / Exposé / Show Desktop check saw an
    /// active overlay on screen, and when the worker last observed it open.
    pub(super) mission_control_active: bool,
    mission_control_seen_at: Option<Instant>,
    /// Until when Mission Control / Exposé / Show Desktop (or its exit zoom)
    /// holds background cycles and gestures.
    mission_control_until: Option<Instant>,
    /// Ordinary WindowServer IDs (`.optionAll`) alive at the end of the last
    /// settled cycle, inactive native tabs included (#615).
    known_server_windows: Option<HashSet<u32>>,
    /// In-memory layouts released by a macOS Space departure, keyed by
    /// `(workspace, display_id)` (#826).
    pub(super) departed_layouts: cycle::DepartedSpaces,
    /// When the running background cycle started. A slow Accessibility
    /// snapshot must not push that cycle's arrival decisions past
    /// [`SLIDE_ARRIVAL_WINDOW`] (#860).
    pub(super) cycle_started_at: Option<Instant>,
    /// Full cycles run so far, so a command can tell whether it ran one.
    pub(super) cycles_run: u64,
}

impl SpaceTransitionState {
    fn activation_until(&self, now: Instant) -> Option<Instant> {
        let (started, _) = self.activation_hold.as_ref()?;
        let until = *started + SPACE_TRANSITION_SETTLE;
        (now < until).then_some(until)
    }

    fn mission_control_until(&self, now: Instant) -> Option<Instant> {
        self.mission_control_until.filter(|&until| now < until)
    }
}

impl<B: WorkspaceBackend> WorkspaceRuntime<B> {
    /// When a reported macOS Space change or trackpad swipe settles, while one
    /// is known. A trackpad swipe between desktops brings the arriving desktop's
    /// windows on screen while the fingers move, before macOS reports the change
    /// and even when the swipe is reversed, so three or four fingers on the
    /// trackpad hold layout too, until a settle after they lift (#513). macOS
    /// reports the change about a second after they lift, so that settle is
    /// longer than the one after a reported change (#572).
    fn space_transition_settled_at(&mut self) -> Option<Instant> {
        let changed = self
            .backend
            .active_space_changed_at()
            .map(|at| at + SPACE_TRANSITION_SETTLE);
        let gesture = self
            .backend
            .space_gesture_at()
            .map(|at| at + SPACE_GESTURE_SETTLE);
        changed.max(gesture)
    }

    pub(super) fn space_transition_until(&mut self) -> Option<Instant> {
        let now = self.backend.now();
        let reported_or_gesture = self.space_transition_settled_at();
        let activation = self.space_transition.activation_until(now);
        let mission_control = self.space_transition.mission_control_until(now);
        let until = reported_or_gesture.max(activation).max(mission_control)?;
        (now < until).then_some(until)
    }

    /// Updates the Mission Control / App Exposé / Show Desktop hold from the
    /// live overlay surface and any main-thread sighting, holding while the
    /// overview is up and for [`MISSION_CONTROL_SETTLE`] after it closes.
    pub(super) fn probe_mission_control(&mut self, outputs: &macos::DisplayOutputs) {
        let now = self.backend.now();
        if self.backend.mission_control_active(outputs) {
            self.space_transition.mission_control_active = true;
            self.space_transition.mission_control_seen_at = Some(now);
            self.space_transition.mission_control_until = Some(now + MISSION_CONTROL_RECHECK);
            return;
        }
        if std::mem::take(&mut self.space_transition.mission_control_active)
            && let Some(seen_at) = self.space_transition.mission_control_seen_at.take()
        {
            // While open, rechecks run every `MISSION_CONTROL_RECHECK`, so exit
            // happened no later than `seen_at + MISSION_CONTROL_RECHECK`: a fast
            // exit still gets its full `MISSION_CONTROL_SETTLE`, while a longer
            // Space slide (700 ms) has already outlasted it.
            let exit_at = now.min(seen_at + MISSION_CONTROL_RECHECK);
            self.space_transition.mission_control_until = Some(exit_at + MISSION_CONTROL_SETTLE);
        }
        if let Some(seen_at) = self.backend.mission_control_at() {
            let settle_until = seen_at + MISSION_CONTROL_SETTLE;
            if now < settle_until {
                self.space_transition.mission_control_until = Some(
                    self.space_transition
                        .mission_control_until
                        .map_or(settle_until, |until| until.max(settle_until)),
                );
            }
        }
        if self
            .space_transition
            .mission_control_until
            .is_some_and(|until| now >= until)
        {
            self.space_transition.mission_control_until = None;
        }
    }

    pub(super) fn mission_control_until(
        &mut self,
        outputs: &macos::DisplayOutputs,
    ) -> Option<Instant> {
        self.probe_mission_control(outputs);
        self.space_transition
            .mission_control_until(self.backend.now())
    }

    pub(super) fn active_space_hold(&mut self, outputs: &macos::DisplayOutputs) -> Option<Instant> {
        self.probe_mission_control(outputs);
        if !self.space_transition.mission_control_active {
            self.probe_activation_space_transition(outputs);
        }
        self.space_transition_until()
    }

    /// Probes whether an application activation has begun a cross-Space desktop
    /// slide that macOS has not yet reported via `NSWorkspace` (#745). Normal
    /// same-Space switches (`⌘Tab`, clicking a visible window, focus-following a
    /// parked workspace, opening a brand-new window, or unhiding with `⌘H`) never
    /// arm a hold.
    pub(super) fn probe_activation_space_transition(&mut self, outputs: &macos::DisplayOutputs) {
        let Some(settled_at) = self.space_transition.settled_at else {
            return;
        };
        if self
            .backend
            .active_space_changed_at()
            .is_some_and(|at| at >= settled_at)
            || self
                .backend
                .space_gesture_at()
                .is_some_and(|at| at >= settled_at)
        {
            // macOS already reported a Space change (or saw a swipe gesture)
            // since the last settled cycle; its own settle governs the slide.
            self.space_transition.activation_hold = None;
            return;
        }
        let now = self.backend.now();
        if let Some((started, held_app)) = self.space_transition.activation_hold.clone() {
            if now >= started + SPACE_TRANSITION_SETTLE {
                self.space_transition.activation_hold = None;
            } else {
                let frontmost = self.backend.frontmost_application();
                let focused = self.backend.focused_window();
                if frontmost.as_ref() == Some(&held_app)
                    && let Some(win) = focused.as_ref().filter(|w| w.app == held_app)
                {
                    self.space_transition.probed = Some((frontmost, focused.clone()));
                    if !self
                        .space_transition
                        .settled_offscreen
                        .contains(&win.window_id)
                    {
                        self.space_transition.activation_hold = None;
                    }
                }
                return;
            }
        }
        if self.space_transition.settled_offscreen.is_empty() {
            return;
        }
        let frontmost = self.backend.frontmost_application();
        let focused = self.backend.focused_window();
        let pair = (frontmost.clone(), focused.clone());
        if self.space_transition.probed.as_ref() == Some(&pair) {
            return;
        }
        let frontmost_changed =
            frontmost.is_some() && frontmost != self.space_transition.settled_frontmost;
        let focused_changed = focused.is_some() && focused != self.space_transition.settled_focused;
        if !frontmost_changed && !focused_changed {
            return;
        }
        let Some(app) = frontmost else {
            return;
        };
        if self
            .focus
            .in_flight(now)
            .is_some_and(|req| req.target.app == app || Some(&req.target) == focused.as_ref())
        {
            return;
        }
        if self.app_recently_set_aside(&app)
            || self
                .backend
                .application_unhidden_at()
                .is_some_and(|at| now.saturating_duration_since(at) < APP_UNHIDE_GRACE)
        {
            return;
        }
        if self
            .space_transition
            .settled_focused
            .clone()
            .is_some_and(|prev| prev.app == app && self.backend.confirms_set_aside(&prev))
        {
            return;
        }
        if let Some(win) = focused.as_ref().filter(|w| w.app == app).cloned() {
            if !self
                .space_transition
                .settled_offscreen
                .contains(&win.window_id)
                || self
                    .space_transition
                    .settled_onscreen
                    .contains(&win.window_id)
            {
                return;
            }
            let off_desktop_float = self
                .omitted_windows
                .get(&win)
                .is_some_and(cycle::Omission::is_off_desktop);
            if !off_desktop_float
                && (self.workspaces.workspace_of_any(&win).is_some()
                    || self.workspaces.scratchpad().contains(&win)
                    || self.parked.contains_key(&win))
            {
                return;
            }
            let visible = self.visible_workspaces(outputs);
            let visible_app_windows: Vec<_> = visible
                .iter()
                .flat_map(|r| self.workspaces.windows(r.workspace))
                .filter(|w| w.app == app)
                .collect();
            if !visible_app_windows.is_empty()
                && let Some(onscreen) = self.backend.onscreen_window_frames()
                && onscreen.contains_key(&win.window_id)
                && visible_app_windows
                    .iter()
                    .any(|existing| !onscreen.contains_key(&existing.window_id))
            {
                // Native tab replacing an ordered-out visible window on this Space.
                return;
            }
        } else {
            if !frontmost_changed {
                return;
            }
            let visible = self.visible_workspaces(outputs);
            if visible.iter().any(|r| {
                self.workspaces
                    .windows(r.workspace)
                    .iter()
                    .any(|w| w.app == app)
            }) || self.workspaces.workspace_for_app(&app).is_some()
            {
                return;
            }
            let offscreen_owners = self
                .backend
                .window_owners(&self.space_transition.settled_offscreen);
            if !offscreen_owners.values().any(|owner| *owner == app) {
                return;
            }
            if !self.space_transition.settled_onscreen.is_empty()
                && self
                    .backend
                    .window_owners(&self.space_transition.settled_onscreen)
                    .values()
                    .any(|owner| *owner == app)
            {
                return;
            }
        }
        self.space_transition.probed = Some(pair);
        self.space_transition.activation_hold = Some((now, app));
    }

    /// Records the settled desktop's frontmost app, focus, on-screen/off-screen
    /// WindowServer partitions (#745), and known `.optionAll` window IDs (#615).
    pub(super) fn record_settled_window_server(
        &mut self,
        frontmost: Option<AppInstanceId>,
        focused: Option<crate::PhysicalWindowId>,
        server_frames: Option<&HashMap<u32, crate::Rect>>,
        onscreen_frames: Option<&HashMap<u32, crate::Rect>>,
        observation: &crate::NativeObservation,
    ) {
        if let Some(frames) = server_frames {
            let mut known: HashSet<u32> = frames.keys().copied().collect();
            known.extend(
                live::observed_frames(observation)
                    .into_keys()
                    .map(|window| window.window_id),
            );
            self.space_transition.known_server_windows = Some(known);
        }
        self.space_transition.settled_at = Some(self.backend.now());
        self.space_transition.settled_frontmost = frontmost;
        self.space_transition.settled_focused = focused;
        self.space_transition.probed = None;
        self.space_transition.activation_hold = None;
        if let (Some(server), Some(onscreen)) = (server_frames, onscreen_frames) {
            self.space_transition.settled_onscreen = onscreen.keys().copied().collect();
            self.space_transition.settled_offscreen = server
                .keys()
                .copied()
                .filter(|id| !onscreen.contains_key(id))
                .collect();
        } else {
            self.space_transition.settled_onscreen.clear();
            self.space_transition.settled_offscreen.clear();
        }
    }

    /// Whether `window` has positive WindowServer or native-tab-group evidence
    /// of continuing an existing tab group rather than being a freshly opened
    /// standalone window (#615).
    ///
    /// An inactive native tab already has a `CGWindowID` in `.optionAll` before
    /// it is selected or survives a sibling-tab close; a brand-new tab added
    /// with `⌘T` makes its key window multi-tabbed (`moveTabToNewWindow:`
    /// enabled). Synthetic test backends that do not supply full `.optionAll`
    /// tracking remain permissive.
    pub(super) fn has_positive_tab_evidence(
        &mut self,
        window: &crate::PhysicalWindowId,
        focused: Option<&crate::PhysicalWindowId>,
    ) -> bool {
        if !self.backend.tracks_all_window_ids() {
            return true;
        }
        let Some(known) = &self.space_transition.known_server_windows else {
            return true;
        };
        if known.contains(&window.window_id) {
            return true;
        }
        focused == Some(window) && self.backend.window_has_multiple_tabs(window)
    }

    /// Whether the last settled cycle saw `window_id` known to the window
    /// server but off screen, on another desktop or hidden.
    pub(super) fn settled_offscreen(&self, window_id: u32) -> bool {
        self.space_transition.settled_offscreen.contains(&window_id)
    }

    /// Runs one background cycle, judging its Space-arrival decisions at the
    /// time it started rather than after its Accessibility snapshot (#860).
    pub(super) fn cycle(
        &mut self,
        outputs: macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Result<CycleStatus, WorkerError> {
        let started = Some(self.backend.now());
        let outer = std::mem::replace(&mut self.space_transition.cycle_started_at, started);
        let status = self.run_cycle(outputs, cancelled);
        self.space_transition.cycle_started_at = outer;
        self.space_transition.cycles_run += 1;
        status
    }

    /// Whether a macOS Space slide settled moments ago. The first cycles after
    /// it see the desktop it brought on screen; a window it ordered out is on
    /// the desktop it left, not a flaky snapshot (#431). Inside a cycle this is
    /// judged at the cycle's start, so one that began within the arrival window
    /// keeps treating its observation as the arrival however long the
    /// Accessibility snapshot took (#860).
    pub(super) fn space_slide_just_settled(&mut self) -> bool {
        let Some(settled) = self.space_transition_settled_at() else {
            return false;
        };
        let at = self
            .space_transition
            .cycle_started_at
            .unwrap_or_else(|| self.backend.now());
        at < settled + SLIDE_ARRIVAL_WINDOW
    }

    /// Whether a parked window of the frontmost app that is back on screen was
    /// put there by macOS or the app rather than summoned by the user. Leaving an
    /// app's native fullscreen Space moves its other windows back to their last
    /// on-screen frames (#489); the window the user lands on is the focused one.
    /// An app whose focused window is in native fullscreen (often on another
    /// display, with no Space slide at all) moves its other windows on screen
    /// when it is activated; the user is in the fullscreen window, not
    /// summoning those (#795). While a window is still entering fullscreen this
    /// holds only once macOS already reports it as fullscreen.
    pub(super) fn returned_by_space_slide(&mut self, window: &crate::PhysicalWindowId) -> bool {
        let focused = self.backend.focused_window();
        if focused.as_ref() == Some(window) {
            return false;
        }
        self.space_slide_just_settled()
            || focused.is_some_and(|focused| {
                focused.app == window.app && self.backend.confirms_native_fullscreen(&focused)
            })
    }

    /// The status of a background cycle held back by a Space slide. Nothing
    /// was observed or written; the app loop retiles once the slide settles.
    pub(super) fn defer_for_space_transition(
        &self,
        until: Instant,
        outputs: &macos::DisplayOutputs,
    ) -> CycleStatus {
        log_event!(
            "space transition: holding layout for {}ms",
            until
                .saturating_duration_since(self.backend.now())
                .as_millis()
        );
        let mut status = self.status(0, outputs);
        status.close_recheck = Some(until);
        status.space_hold_until = Some(until);
        status
    }

    /// A focus follow that failed while macOS was sliding between Spaces
    /// (Cmd+Tab out of a native fullscreen app) failed because of the slide,
    /// not the workspace. Lift the focus suppression its rollback set so the
    /// next cycle follows again, instead of leaving the revealed window for
    /// heal to re-home onto the workspace on screen. Returns whether it did.
    pub(super) fn retry_follow_after_space_change(&mut self) -> bool {
        let Some(started) = self.focus.failed_follow_at() else {
            return false;
        };
        if self.backend.now().saturating_duration_since(started) >= FAILED_FOLLOW_RETRY_WINDOW {
            self.focus.forget_failed_follow();
            return false;
        }
        let Some(changed) = self.backend.active_space_changed_at() else {
            return false;
        };
        if changed + SPACE_TRANSITION_SETTLE <= started {
            // That slide had settled before the follow began.
            return false;
        }
        self.focus.forget_failed_follow();
        log_event!("focus follow: retrying after a macOS Space change interrupted it");
        self.clear_suppressed_focus();
        true
    }
}

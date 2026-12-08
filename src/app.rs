use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, Sender, TryRecvError, channel},
    },
    thread,
    time::{Duration, Instant},
};

use crate::{
    AppInstanceId, BindingState, Decision, Direction, DisplaySelector, DisplayTarget,
    NavigationTile, ResizeDirection, Settings, WorkspaceId, Workspaces,
    config::Config,
    control::{self, Command as ControlCommand, Request as ControlRequest},
    deep_link::OpenTarget,
    hotkeys::{HotkeyPlan, HotkeyWake, Hotkeys},
    live, login_item, macos, permission_guide, status_item,
    swipe::{Fingers, ScrubEvent, Swipe, SwipeThreshold},
    termination, url_handler,
};

/// Timestamped diagnostic line on stderr (redirected to `agent.log` in bundle
/// launches). Never include window titles or other user content.
///
/// Unlike `eprintln!`, a failed write (such as a full disk) is ignored rather
/// than panicking the calling thread, each line is written in one call, and a
/// redirected log stays capped while the agent runs (`crate::agent_log`).
macro_rules! log_event {
    ($($arg:tt)*) => {{
        let now = $crate::config::now();
        $crate::agent_log::write_line(&format!(
            "[{}.{:03}] {}\n",
            now.as_secs(),
            now.subsec_millis(),
            format_args!($($arg)*)
        ));
    }};
}

mod app_loop;
mod arrange;
mod backend;
mod bridge;
mod commands;
mod cycle;
mod detach_tab;
mod displays;
mod focus;
mod frame_state;
mod hud_event;
mod input;
mod journal;
mod memory;
mod minimums;
mod move_workspace;
mod parking;
mod pins;
mod runtime;
mod scratchpad;
mod space_transition;
mod stale_parked;
mod state_writer;
mod switcher;
mod switching;
mod window_overlay;
mod worker;

pub use app_loop::{MainThreadAgent, TickOutcome};
pub use arrange::undo_partial_restore_message;
pub use bridge::{
    HUD_MAX_DISPLAYS, HUD_MAX_FLOATING, HUD_MAX_TILES, HUD_PORTRAIT_PREVIEW_RECT, HUD_PREVIEW_RECT,
    UiAction, UiAgentSnapshot, UiBridge, UiDragOutline, UiFocusBorder, UiFocusCues, UiHudDisplay,
    UiHudEvent, UiHudKind, UiHudLayout, UiHudScrub, UiHudTile, UiHudToast, UiHudWorkspace,
    UiLaunchAtLogin, UiNews, UiSecureInput, UiUpdateStatus, UiWindowOverlayNews, hud_preview_rect,
};
pub use switcher::{
    UiSwitcherApp, UiSwitcherDisplay, UiSwitcherDrop, UiSwitcherFloat, UiSwitcherSelection,
    UiSwitcherSnapshot, UiSwitcherState, UiSwitcherTile, UiSwitcherWindow, UiSwitcherWorkspace,
};
pub use window_overlay::{
    UiWindowOverlay, UiWindowOverlayDisplay, UiWindowOverlayWindow, UiWindowOverlayWorkspace,
    WindowOverlayCommand,
};

pub struct HostCallbacks {
    pub open_settings: Box<dyn FnMut() -> Result<(), String>>,
    pub open_target: Box<dyn FnMut(OpenTarget) -> Result<(), String>>,
    pub open_setup: Box<dyn FnMut() -> Result<(), String>>,
    pub open_arrange: Box<dyn FnMut() -> Result<(), String>>,
    pub save_hud: Box<dyn FnMut(bool) -> Result<(), String>>,
    /// Signals the main run loop's fast-path `CFRunLoopSource` when a global hotkey fires.
    pub wake_main_loop: Arc<dyn Fn() + Send + Sync>,
}

use app_loop::AppLoopInit;
use backend::*;
use input::{
    GestureTracker, InputQueue, QueuedInput, held_by_space_change, is_focused_command,
    switch_target,
};
use journal::JournalState;
use memory::MemoryState;
use parking::{ParkRecord, ParkTable};
use runtime::*;
use worker::spawn_worker;

pub const TICK_INTERVAL: Duration = Duration::from_millis(25);
/// Prefix on `UiAgentSnapshot::last_error` when installing a staged update fails.
pub const UPDATE_FAILED_PREFIX: &str = "Update failed: ";

/// The menu and `ctl status` text for a cycle that left `failed` window operations failed.
pub fn window_operations_failed_status(failed: usize) -> String {
    format!(
        "{failed} window operation{} failed",
        if failed == 1 { "" } else { "s" },
    )
}

/// Whether a `UiAgentSnapshot::last_error` is a cycle's transient window-operation failure
/// (see [`window_operations_failed_status`]) rather than a lasting agent error.
pub fn is_window_operations_failed_error(error: &str) -> bool {
    error.split_once(' ').is_some_and(|(count, rest)| {
        !count.is_empty()
            && count.bytes().all(|byte| byte.is_ascii_digit())
            && matches!(rest, "window operation failed" | "window operations failed")
    })
}

/// Retile without an event this often while the user is active...
const FALLBACK_REFRESH_INTERVAL: Duration = Duration::from_secs(1);
/// ...and this often once nothing has happened for `RECENT_ACTIVITY`. Each
/// retile sends Accessibility queries to every app, so idle ones stay rare.
const IDLE_FALLBACK_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const RECENT_ACTIVITY: Duration = Duration::from_secs(5);
/// `NSWorkspace` reports activations as they happen; this re-check only
/// covers a missed notification (lock screen, notification centre hiccups).
const FRONTMOST_FALLBACK_INTERVAL: Duration = Duration::from_secs(2);
const APPLICATION_REFRESH_INTERVAL: Duration = Duration::from_secs(1);
const ACCESSIBILITY_POLL_INTERVAL: Duration = Duration::from_millis(120);
const RESTORE_RETRY_INTERVAL: Duration = Duration::from_secs(1);
const APPLICATION_ACTIVATION_SETTLE: Duration = Duration::from_millis(50);
/// How long after macOS changes the active Space background cycles hold
/// layout: the desktop and fullscreen slides finish well within it.
const SPACE_TRANSITION_SETTLE: Duration = Duration::from_millis(700);
/// How long after three or four fingers last touch the trackpad background
/// cycles hold layout. macOS reports the Space change a swipe makes about a
/// second after the fingers lift, and the arriving desktop's windows are on
/// screen the whole time, so this outlasts that delay (#572).
const SPACE_GESTURE_SETTLE: Duration = Duration::from_millis(1500);
/// Recheck cadence while Mission Control, App Exposé, or Show Desktop stays open.
const MISSION_CONTROL_RECHECK: Duration = Duration::from_millis(250);
/// How long after Mission Control, App Exposé, or Show Desktop leaves the
/// screen background cycles hold layout while WindowServer finishes zooming
/// thumbnails and edge-pushed windows back to their real frames.
const MISSION_CONTROL_SETTLE: Duration = Duration::from_millis(350);

// AX creation and app activation can both precede the first on-screen frame.
const WINDOW_OPENING_SETTLE: Duration = Duration::from_millis(500);
const WINDOW_OPENING_RECHECK: Duration = Duration::from_millis(40);
/// A cancelled cycle may have been a focus follow (Cmd+Tab, Dock, a
/// notification) interrupted by the activation it answers. Accessibility can
/// still report the old focus on the cycle right after, and no further event
/// arrives once it catches up, so retile at the opening cadence for this long.
const CANCELLED_CYCLE_RETRY: Duration = Duration::from_millis(500);

fn opening_recheck(
    now: Instant,
    until: Option<Instant>,
    frontmost: Option<&AppInstanceId>,
    missing: Option<&AppInstanceId>,
) -> Option<Instant> {
    let deadline = until?;
    let next = now + WINDOW_OPENING_RECHECK;
    (frontmost? == missing? && next <= deadline).then_some(next)
}

/// The next retile while a cancelled cycle's retry window is open.
fn cancelled_cycle_recheck(now: Instant, until: Option<Instant>) -> Option<Instant> {
    let next = now + WINDOW_OPENING_RECHECK;
    (next <= until?).then_some(next)
}

/// How long since the last refresh a retile without an event waits.
fn fallback_refresh_interval(since_activity: Duration) -> Duration {
    if since_activity < RECENT_ACTIVITY {
        FALLBACK_REFRESH_INTERVAL
    } else {
        IDLE_FALLBACK_REFRESH_INTERVAL
    }
}

const fn refresh_due(
    window_created: bool,
    event_dirty: bool,
    fallback_due: bool,
    activation_ready: bool,
) -> bool {
    window_created || (activation_ready && (event_dirty || fallback_due))
}

#[derive(Clone, Copy)]
enum ManagementScope {
    Both,
    Main,
    Secondary,
}

impl ManagementScope {
    fn initial_workspaces(self) -> &'static [WorkspaceId] {
        match self {
            Self::Both => &[WorkspaceId::ONE, WorkspaceId::SIX],
            Self::Main => &[WorkspaceId::ONE],
            Self::Secondary => &[WorkspaceId::SIX],
        }
    }

    fn automatic_status(self) -> &'static str {
        match self {
            Self::Both => "Automatic tiling enabled · Workspaces 1 / 6",
            Self::Main => "Automatic tiling enabled · Workspace 1",
            Self::Secondary => "Automatic tiling enabled · Workspace 6",
        }
    }

    fn from_environment() -> Result<Self, String> {
        match crate::config::managed_display_env()? {
            Some(value) => Self::parse(&value),
            None => Ok(Self::Both),
        }
    }

    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "main" => Ok(Self::Main),
            "secondary" => Ok(Self::Secondary),
            "both" => Ok(Self::Both),
            _ => Err(format!(
                "SPACEMAN_MANAGED_DISPLAY must be main, secondary, or both; got {value:?}"
            )),
        }
    }

    fn manages_selector(self, display: &DisplaySelector) -> bool {
        matches!(
            (self, display),
            (Self::Both, _)
                | (Self::Main, DisplaySelector::Main)
                | (Self::Secondary, DisplaySelector::Secondary)
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Action {
    Worker(WorkerAction),
    /// Actions originating from the Settings window, HUD, overlays, or shared menu/CLI actions.
    Ui(UiAction),
    /// Interactive finger-tracked workspace scrub event (`[labs] swipe_scrub`, #831).
    SwipeScrub(ScrubEvent, (i32, i32)),
    /// Carbon delivered the hotkey with this ID.
    Hotkey(u32),
    /// What the passive key tap heard: an Option chord, Option going down (heard even under
    /// Secure Event Input), or macOS turning the tap off.
    Key(crate::macos::KeyEvent),
    /// Carbon delivered `⌘Tab` (`backward`: `⌘⇧Tab`) for the `⌘Tab` switcher Lab.
    CommandTab {
        backward: bool,
    },
    /// What the `⌘Tab` switcher's scoped key tap heard while the switcher showed.
    SwitcherTap(crate::macos::switcher_tap::SwitcherTapEvent),
    /// Explicit headless resume (`spaceman ctl resume`), clearing any post-skip pause marker.
    ResumeAutomatic,
    OpenTarget(OpenTarget),
    OpenSetup,
    ToggleHud,
    Terminate,
    Restart,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum WorkerAction {
    Retile,
    SwitchWorkspace(WorkspaceId),
    /// The Desk Switcher's commit: show `workspace` and focus exactly `target` on it in one
    /// worker turn, so no other window of it takes focus on the way; no target focuses the
    /// workspace's entry window as a switch does.
    SwitchTarget {
        workspace: WorkspaceId,
        target: Option<crate::window_mru::SwitchWindowTarget>,
        /// `ctl switch-target --display`: the display, by the id `ctl debug` reports, whose
        /// workspace of that number to show, even an empty one.
        display: Option<String>,
        /// `ctl switch-target`: with per-display workspaces a number names the focused
        /// display's workspace (as `ctl switch`'s does), or the display whose workspace of that
        /// number holds `target`. The Desk Switcher names its exact workspace.
        from_control: bool,
    },
    /// The `⌘Tab` switcher's `M`: move `target` from `workspace` to `to` and focus it there.
    SwitcherBring {
        workspace: WorkspaceId,
        target: crate::window_mru::SwitchWindowTarget,
        to: WorkspaceId,
    },
    /// The open `⌘Tab` switcher's drop or `F`: put `target` from `workspace` on `to`,
    /// floating (`Some(true)`), tiled (`Some(false)`) or as it is, without switching.
    SwitcherPlace(UiSwitcherDrop),
    /// Pointer-initiated workspace selection from the status menu or Workspace HUD:
    /// switches and focuses without triggering mouse-follows-focus warping.
    SelectWorkspace(WorkspaceId),
    WorkspaceBackAndForth,
    MoveWorkspaceToDisplay(DisplayTarget),
    /// A trackpad swipe and its finger count, stepping through the occupied
    /// workspaces of the display under the pointer.
    Swipe(Swipe, Fingers, (i32, i32)),
    /// The Workspace Steps Lab's `switch next|prev`: the swipe's step, on the focused display.
    StepWorkspace(crate::WorkspaceStep),
    MoveFocused(WorkspaceId),
    MoveFocusedFollow(WorkspaceId),
    /// The Workspace Steps Lab's `move next|prev [--follow]`: the focused window one step
    /// along every enabled workspace of its display.
    MoveFocusedStep {
        step: crate::WorkspaceStep,
        follow: bool,
    },
    MoveApp(String, WorkspaceId),
    /// `ctl move-window`: move the window with this window id, focused or not, shown or
    /// parked, to `workspace` without switching any display. A number names the workspace on
    /// the window's own display, or on `display` when given. Focus stays where it is unless
    /// the window had it and left the screen; `follow` lets focus follow it onto a workspace
    /// on screen, as the Desk Switcher's move does. The pointer never moves.
    MoveWindow {
        window: u32,
        workspace: WorkspaceId,
        display: Option<String>,
        follow: bool,
    },
    /// Send the focused window's active tab to a workspace through the app's
    /// own "Move Tab to New Window"; a single-tab window moves whole.
    MoveTab {
        target: WorkspaceId,
        follow: bool,
    },
    CycleFocus,
    /// Option-Shift-backtick: the same ring as `CycleFocus`, walked backward.
    CycleFocusPrevious,
    Focus(Direction),
    Reorder(Direction),
    ToggleLayout,
    Resize(ResizeDirection),
    /// Resize the focused window to this width (`Horizontal`) or height (`Vertical`) in points.
    ResizeTo(crate::Axis, i32),
    /// Equalize the focused tile's immediate split.
    Balance,
    ToggleFullscreenLayout,
    /// Float the focused window above the workspace's tiles, or tile it again.
    ToggleFloat,
    /// Pin the focused window (floating it first) on every workspace, or unpin it.
    TogglePin,
    /// Kit noticed something wrong: mark the journal and snapshot it. The
    /// main thread fills in what the screen held as it accepts the mark.
    MarkWrong(Option<Box<journal::WrongMoment>>),
    /// Move the open windows onto the workspaces the setup tour's plan gives them.
    Arrange(crate::onboarding_plan::Arrangement),
    /// The Scratchpad Lab: summon or hide, or send a window to or from it.
    Scratchpad(crate::scratchpad::ScratchpadCommand),
    /// The Focus follows mouse Lab: the pointer rested at `point` on the window-server
    /// window `window_id`; a visible tile there takes focus. Never moves the pointer.
    FocusHovered {
        window_id: u32,
        point: (i32, i32),
    },
    /// The Window overlay Lab: read what it shows, or act on one of its windows.
    WindowOverlay(WindowOverlayCommand),
}

impl WorkerAction {
    fn queued_acknowledgement(&self) -> String {
        match self {
            Self::Retile => "retile queued".into(),
            Self::SwitchWorkspace(workspace) | Self::SelectWorkspace(workspace) => {
                format!("switch to workspace {workspace} queued")
            }
            Self::SwitchTarget {
                workspace,
                target: Some(target),
                ..
            } => format!("switch to {target} on workspace {workspace} queued"),
            Self::SwitchTarget {
                workspace,
                target: None,
                display: Some(display),
                ..
            } => format!("switch to workspace {workspace} on display {display} queued"),
            Self::SwitchTarget {
                workspace,
                target: None,
                ..
            } => format!("switch to workspace {workspace} queued"),
            Self::SwitcherBring { target, to, .. } => {
                format!("bring {target} to workspace {to} queued")
            }
            Self::SwitcherPlace(UiSwitcherDrop {
                target, to, float, ..
            }) => match float {
                Some(true) => format!("float {target} on workspace {to} queued"),
                Some(false) => format!("tile {target} on workspace {to} queued"),
                None => format!("move {target} to workspace {to} queued"),
            },
            Self::WorkspaceBackAndForth => "workspace back-and-forth queued".into(),
            Self::MoveWorkspaceToDisplay(_) => "move workspace to display queued".into(),
            Self::Swipe(..) => "swipe queued".into(),
            Self::StepWorkspace(step) => format!("switch {} queued", step.as_str()),
            Self::MoveFocused(workspace) => format!("move to workspace {workspace} queued"),
            Self::MoveFocusedFollow(workspace) => {
                format!("move and switch to workspace {workspace} queued")
            }
            Self::MoveFocusedStep { step, follow } => {
                let follow = if *follow { " and follow" } else { "" };
                format!("move {}{follow} queued", step.as_str())
            }
            Self::MoveApp(_, workspace) => format!("move app to workspace {workspace} queued"),
            Self::MoveWindow {
                window,
                workspace,
                display,
                follow,
            } => {
                let display = display
                    .as_ref()
                    .map(|display| format!(" on display {display}"))
                    .unwrap_or_default();
                let follow = if *follow { " and follow" } else { "" };
                format!("move window {window} to workspace {workspace}{display}{follow} queued")
            }
            Self::MoveTab {
                target,
                follow: false,
            } => format!("move tab to workspace {target} queued"),
            Self::MoveTab {
                target,
                follow: true,
            } => format!("move tab and switch to workspace {target} queued"),
            Self::CycleFocus => "focus cycle queued".into(),
            Self::CycleFocusPrevious => "reverse focus cycle queued".into(),
            Self::Focus(_) => "focus queued".into(),
            Self::Reorder(_) => "directional move queued".into(),
            Self::ToggleLayout => "layout toggle queued".into(),
            Self::Resize(_) => "resize queued".into(),
            Self::ResizeTo(..) => "resize queued".into(),
            Self::Balance => "balance queued".into(),
            Self::ToggleFullscreenLayout => "fullscreen layout toggle queued".into(),
            Self::ToggleFloat => "float toggle queued".into(),
            Self::TogglePin => "pin toggle queued".into(),
            Self::MarkWrong(_) => "marking the journal".into(),
            Self::Arrange(_) => "arrangement queued".into(),
            Self::Scratchpad(command) => format!("scratchpad {} queued", command.as_str()),
            Self::FocusHovered { .. } => "hover focus queued".into(),
            Self::WindowOverlay(_) => "window overlay queued".into(),
        }
    }
}

enum WorkerCommand {
    Action(WorkerAction, macos::DisplayOutputs),
    Gesture(FinalGesture, bool, macos::DisplayOutputs),
    /// Restore every parked window, onto these displays when they are known.
    RestoreAll(Option<macos::DisplayOutputs>),
    /// Restore every parked window, then put back the frames the last arrangement changed.
    UndoArrangement(Option<macos::DisplayOutputs>),
    /// Read the open windows, title-free, for the setup tour's plan.
    Inventory(macos::DisplayOutputs),
    /// On-demand `spaceman ctl debug` snapshot.
    Debug(Option<macos::DisplayOutputs>),
    Stop,
}

/// Worker commands slower than this are logged; long Accessibility stalls
/// otherwise look like Spaceman silently doing nothing.
const SLOW_WORKER_COMMAND: Duration = Duration::from_secs(2);

impl WorkerCommand {
    const fn label(&self) -> &'static str {
        match self {
            Self::Action(WorkerAction::Retile, _) => "retile",
            Self::Action(..) => "action",
            Self::Gesture(..) => "gesture",
            Self::RestoreAll(_) => "restore all",
            Self::UndoArrangement(_) => "undo arrangement",
            Self::Inventory(_) => "inventory",
            Self::Debug(_) => "debug",
            Self::Stop => "stop",
        }
    }

    fn interruptible(&self) -> bool {
        matches!(
            self,
            Self::Action(WorkerAction::Retile, _) | Self::Gesture(_, true, _)
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum FinalGesture {
    Drop {
        window: crate::PhysicalWindowId,
        point: (i32, i32),
        bounds: Option<input::PointerBounds>,
        /// When the main thread saw the button go down, so a Fullscreen
        /// Layout exit the worker ran mid-press still owns the drag (#619).
        pressed_at: Option<std::time::Instant>,
    },
    Resize(crate::PhysicalWindowId, crate::Rect),
}

impl FinalGesture {
    #[cfg(test)]
    const fn drop(window: crate::PhysicalWindowId, point: (i32, i32)) -> Self {
        Self::Drop {
            window,
            point,
            bounds: None,
            pressed_at: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ExitIntent {
    Quit,
    Restart,
    Update,
    Terminate,
}

impl ExitIntent {
    fn mode_label(self) -> &'static str {
        match self {
            Self::Quit => "quitting",
            Self::Restart => "restarting",
            Self::Update => "updating",
            Self::Terminate => "terminating",
        }
    }
}

/// Failure returned by a worker cycle or command: either a routine cancellation
/// triggered by pause or superseding input, or a genuine operational failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::app) enum WorkerError {
    Cancelled,
    Message(String),
}

#[cfg(test)]
impl WorkerError {
    pub(in crate::app) const fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }

    pub(in crate::app) fn as_message(&self) -> Option<&str> {
        match self {
            Self::Cancelled => None,
            Self::Message(message) => Some(message.as_str()),
        }
    }
}

impl std::fmt::Display for WorkerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("workspace operation cancelled"),
            Self::Message(message) => f.write_str(message),
        }
    }
}

impl From<String> for WorkerError {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

impl From<&str> for WorkerError {
    fn from(message: &str) -> Self {
        Self::Message(message.to_owned())
    }
}

#[cfg(test)]
impl WorkerError {
    pub(in crate::app) fn contains(&self, needle: &str) -> bool {
        self.as_message()
            .is_some_and(|message| message.contains(needle))
    }
}

#[cfg(test)]
impl PartialEq<&str> for WorkerError {
    fn eq(&self, other: &&str) -> bool {
        self.as_message() == Some(*other)
    }
}

enum WorkerResult {
    Status {
        result: Result<CycleStatus, WorkerError>,
        /// The Desk Switcher's view after the command, present only while
        /// `[labs] command_tab` or `[labs] swipe_scrub` is enabled (and omitted
        /// during drag previews).
        switcher: Option<Box<UiSwitcherSnapshot>>,
        /// Visual focus cues for `[labs] focus_border` and `[labs] dim_inactive_displays`.
        focus_cues: Box<UiFocusCues>,
        /// A command (not a retile) ran a full observation cycle of its own, such as
        /// `ctl move-window` looking once more for a window id it did not know.
        observed: bool,
    },
    Restored {
        failed: usize,
    },
    Inventory(Box<crate::onboarding_plan::Inventory>),
    Debug(Option<Box<RuntimeDebug>>),
}

/// Startup state initialized before the Rune event loop starts: single-agent
/// lock, control socket, signal handler, and the window-management worker.
pub struct PreparedAgent {
    actions: Receiver<Action>,
    actions_sender: Sender<Action>,
    commands: Sender<WorkerCommand>,
    results: Receiver<WorkerResult>,
    cancelled: Arc<AtomicBool>,
    scope: ManagementScope,
    hotkey_workspaces: Vec<WorkspaceId>,
    settings: app_loop::RuntimeSettingsSnapshot,
    controls: Receiver<ControlRequest>,
    control_server: control::Server,
    bridge: UiBridge,
}

pub fn prepare() -> Result<(PreparedAgent, UiBridge), String> {
    macos::redirect_stderr_to_log();
    log_event!(
        "agent started (pid {}, version {})",
        std::process::id(),
        crate::updater::build_version()
    );
    let scope = ManagementScope::from_environment()?;
    let (control_requests, controls) = channel();
    let control_server = control::listen(control_requests)?;
    match crate::config::seed_first_run_config() {
        Ok(true) => log_event!(
            "shortcuts: defaulted base modifier to ctrl+alt on first run (keyboard layout types ASCII punctuation with Option)"
        ),
        Ok(false) => {}
        Err(error) => log_event!("shortcuts: could not write first-run config: {error}"),
    }
    let parked = load_parked()?;
    let (config, workspace_state) =
        recover_startup_metadata(Config::load(), load_workspace_state());
    let settings = app_loop::RuntimeSettingsSnapshot::from_config(&config);
    let mut configured_workspaces = Workspaces::default();
    config.configure_workspaces(&mut configured_workspaces);
    let mut hotkey_workspaces = WorkspaceId::numbered()
        .chain(config.named_workspaces())
        .chain(
            workspace_state
                .as_ref()
                .into_iter()
                .flat_map(crate::workspace::WorkspaceState::named_workspaces_in_use),
        )
        .filter(|workspace| scope.manages_selector(configured_workspaces.assignment(*workspace)))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    hotkey_workspaces.sort();
    let (commands, worker_commands) = channel();
    let (worker_results, results) = channel();
    let (actions_sender, actions) = channel();
    // Only the one agent holding the lock: a ⌘Tab an earlier agent left off comes back on,
    // whatever the Lab says.
    macos::symbolic_hotkeys::install_panic_hook();
    if let Some(line) = macos::symbolic_hotkeys::recover_at_startup() {
        log_event!("{line}");
    }
    let signal_actions = actions_sender.clone();
    ctrlc::set_handler(move || {
        // Receiver disconnection means the main loop has already exited.
        drop(signal_actions.send(Action::Ui(UiAction::Quit)));
    })
    .map_err(|error| format!("failed to install app signal handler: {error}"))?;
    let cancelled = Arc::new(AtomicBool::new(false));
    let bridge = UiBridge::new(actions_sender.clone());
    let initial_outputs = if workspace_state.is_none() && !parked.is_empty() {
        macos::outputs().ok()
    } else {
        None
    };
    spawn_worker(
        worker_commands,
        worker_results,
        Arc::clone(&cancelled),
        scope,
        parked,
        config,
        workspace_state,
        initial_outputs,
        bridge.clone(),
    );
    Ok((
        PreparedAgent {
            actions,
            actions_sender,
            commands,
            results,
            cancelled,
            scope,
            hotkey_workspaces,
            settings,
            controls,
            control_server,
            bridge: bridge.clone(),
        },
        bridge,
    ))
}

impl PreparedAgent {
    /// Installs main-thread AppKit hooks (termination gate, status item, updater,
    /// AX event monitor) once winit's `NSApplication` delegate is active.
    /// `setup_tour_open` holds automatic tiling until the first-run setup tour
    /// finishes, so a new install is never retiled behind the setup window.
    pub fn start_main_thread(
        self,
        mut callbacks: HostCallbacks,
        setup_tour_open: bool,
    ) -> Result<MainThreadAgent, String> {
        if let Err(error) = termination::install(self.actions_sender.clone()) {
            log_event!("failed to install application termination gate: {error}");
            return Err(format!(
                "failed to install application termination gate: {error}"
            ));
        }
        if let Err(error) = url_handler::install(self.actions_sender.clone()) {
            log_event!("could not install application:openURLs: handler: {error}");
        }
        if let Err(error) = status_item::install(self.actions_sender.clone()) {
            log_event!("failed to install Spaceman status item: {error}");
            termination::allow_next();
            return Err(format!("failed to install Spaceman status item: {error}"));
        }
        status_item::set_hud(self.settings.hud);
        status_item::set_visible(self.settings.menu_bar_icon != crate::config::MenuBarIcon::Off);
        let launch_status = login_item::status();
        match &launch_status {
            Ok(status) => status_item::set_launch_at_login(*status),
            Err(error) => {
                status_item::set_status(&format!("Launch at Login unavailable: {error}"));
            }
        }
        let workspace_numbers = self
            .scope
            .initial_workspaces()
            .iter()
            .filter_map(|workspace| workspace.number())
            .collect::<Vec<_>>();
        status_item::set_workspace_numbers(&workspace_numbers);
        let trusted = macos::accessibility_trusted();
        status_item::set_accessibility(trusted);
        let events = macos::WindowEventMonitor::new();
        let hotkey_wake = Arc::clone(&callbacks.wake_main_loop);
        let mut agent = MainThreadAgent::new(
            AppLoopInit {
                actions: self.actions,
                actions_sender: self.actions_sender,
                hotkey_wake: Arc::clone(&hotkey_wake),
                commands: self.commands,
                results: self.results,
                cancelled: self.cancelled,
                scope: self.scope,
                events,
                hotkey_workspaces: self.hotkey_workspaces,
                settings: self.settings,
                trusted,
                setup_tour_open,
                paused_after_skip: crate::config::paused_after_skip(),
                controls: self.controls,
                control_server: self.control_server,
                bridge: self.bridge,
                callbacks: HostCallbacks {
                    open_settings: Box::new(|| Ok(())),
                    open_target: Box::new(|_| Ok(())),
                    open_setup: Box::new(|| Ok(())),
                    open_arrange: Box::new(|| Ok(())),
                    save_hud: Box::new(|_| Ok(())),
                    wake_main_loop: hotkey_wake,
                },
            },
            launch_status,
        );
        if !trusted {
            status_item::set_status(&permission_guide::paused_status());
            if let Err(error) = (callbacks.open_settings)() {
                status_item::set_status(&format!("Could not open Settings: {error}"));
            }
        }
        agent.set_callbacks(callbacks);
        Ok(agent)
    }
}

pub fn allow_immediate_termination() {
    termination::allow_next();
}

pub fn finish_appkit_termination() {
    termination::finish();
}

#[cfg(test)]
mod tests;

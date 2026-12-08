use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    os::unix::{
        fs::{OpenOptionsExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{Sender, channel},
    },
    thread,
    time::Duration,
};

use crate::{
    DisplaySelector, DisplayTarget, ResizeDirection, WorkspaceId, WorkspaceStep,
    app::{Action, WorkerAction},
    deep_link::{self, DeepLink},
    scratchpad::ScratchpadCommand,
    window_mru::SwitchWindowTarget,
};

const MAX_REQUEST_BYTES: u64 = 4 * 1024;
const REQUEST_READ_TIMEOUT: Duration = Duration::from_millis(250);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);
const CLIENT_TIMEOUT: Duration = Duration::from_secs(6);

pub const COMMAND_USAGE: &str = "status|debug|settings|open TARGET|open-settings|open-accessibility|check-for-updates|toggle-launch-at-login|switch WORKSPACE|switch next|prev|switch-target WORKSPACE [--slot ID|--window ID|--display ID]|back-and-forth|move-workspace [next|prev|DISPLAY]|move WORKSPACE [--follow]|move next|prev [--follow]|move-tab WORKSPACE [--follow]|move-app ID WORKSPACE|move-window --window ID WORKSPACE [--display ID] [--follow]|focus DIR|focus next|focus prev|move-direction DIR|layout|fullscreen|float|pin|resize shrink|resize grow|resize width|height POINTS|balance|scratchpad toggle|scratchpad mark|pause|resume|retile|wrong|restore-command-tab|restart|quit";

/// What `ctl status` lists under `capabilities`, so a client can tell, without changing
/// anything, which commands newer than it expects this agent takes.
pub(crate) const CAPABILITIES: &[&str] = &["move-window", "switch-target-display"];

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Command {
    Status,
    Debug,
    /// What the settings window shows that only the agent knows.
    Settings,
    /// Open Settings to a validated `spaceman://` deep-link target.
    Open(DeepLink),
    App(crate::app::Action),
    Queue(WorkerAction),
    Pause,
    Resume,
    Restart,
    Quit,
    /// Give native `⌘Tab` back, whatever the `⌘Tab` switcher Lab says.
    RestoreCommandTab,
}

pub(crate) struct Request {
    pub(crate) command: Command,
    response: Sender<Result<String, String>>,
}

impl Request {
    pub(crate) fn respond(self, response: Result<String, String>) {
        // Client timed out or closed its socket before the reply was ready.
        drop(self.response.send(response));
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        command: Command,
    ) -> (Self, std::sync::mpsc::Receiver<Result<String, String>>) {
        let (response, rx) = channel();
        (Self { command, response }, rx)
    }
}

pub(crate) struct Server {
    path: PathBuf,
    _lock: File,
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(fs::remove_file(&self.path));
    }
}

pub(crate) fn listen(requests: Sender<Request>) -> Result<Server, String> {
    let path = socket_path()?;
    listen_at(path, requests)
}

fn listen_at(path: PathBuf, requests: Sender<Request>) -> Result<Server, String> {
    let parent = path.parent().ok_or("control socket path has no parent")?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("failed to create control socket directory: {error}"))?;
    fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("failed to secure control socket directory: {error}"))?;
    let lock_path = path.with_extension("lock");
    let lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .map_err(|error| format!("failed to open control socket lock: {error}"))?;
    lock.try_lock()
        .map_err(|_| "another Spaceman agent is already starting or running".to_string())?;
    fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("failed to secure control socket lock: {error}"))?;
    if UnixStream::connect(&path).is_ok() {
        return Err("another Spaceman agent is already running".into());
    }
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("failed to remove stale control socket: {error}")),
    }
    let listener = UnixListener::bind(&path)
        .map_err(|error| format!("failed to bind control socket: {error}"))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("failed to secure control socket: {error}"))?;
    if let Err(error) = thread::Builder::new()
        .name("spaceman-control".into())
        .spawn(move || serve(listener, requests))
    {
        drop(fs::remove_file(&path));
        return Err(format!("failed to start control server: {error}"));
    }
    Ok(Server { path, _lock: lock })
}

pub fn send(arguments: &[String]) -> Result<String, String> {
    let command = arguments.join(" ");
    parse_line(&command)?;
    let path = socket_path()?;
    let mut stream =
        UnixStream::connect(&path).map_err(|_| "Spaceman agent is not running".to_string())?;
    stream
        .set_write_timeout(Some(CLIENT_TIMEOUT))
        .map_err(|error| format!("failed to configure control command: {error}"))?;
    stream
        .set_read_timeout(Some(CLIENT_TIMEOUT))
        .map_err(|error| format!("failed to configure control response: {error}"))?;
    writeln!(stream, "{command}")
        .map_err(|error| format!("failed to send control command: {error}"))?;
    stream
        .shutdown(std::net::Shutdown::Write)
        .map_err(|error| format!("failed to finish control command: {error}"))?;
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .map_err(|error| format!("failed to read control response: {error}"))?;
    if let Some(value) = response.strip_prefix("ok\n") {
        Ok(value.trim_end().to_string())
    } else if let Some(error) = response.strip_prefix("error\n") {
        Err(error.trim_end().to_string())
    } else {
        Err("Spaceman returned an invalid control response".into())
    }
}

/// Maximum simultaneous control socket clients so a stalled reader or slow command
/// never blocks `spaceman ctl status` while bounding thread creation.
const MAX_CONCURRENT_CLIENTS: usize = 4;

struct ClientPermit(Arc<AtomicUsize>);

impl ClientPermit {
    fn try_acquire(active: &Arc<AtomicUsize>) -> Option<Self> {
        let mut current = active.load(Ordering::Acquire);
        loop {
            if current >= MAX_CONCURRENT_CLIENTS {
                return None;
            }
            match active.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self(Arc::clone(active))),
                Err(observed) => current = observed,
            }
        }
    }
}

impl Drop for ClientPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn serve(listener: UnixListener, requests: Sender<Request>) {
    let active = Arc::new(AtomicUsize::new(0));
    for connection in listener.incoming() {
        let Ok(mut stream) = connection else {
            continue;
        };
        let Some(permit) = ClientPermit::try_acquire(&active) else {
            drop(stream.set_write_timeout(Some(REQUEST_READ_TIMEOUT)));
            drop(writeln!(
                stream,
                "error\nSpaceman control server is busy; retry shortly"
            ));
            continue;
        };
        let requests = requests.clone();
        if thread::Builder::new()
            .name("spaceman-control-client".into())
            .spawn(move || handle_client(stream, &requests, permit))
            .is_err()
        {
            continue;
        }
    }
}

fn handle_client(mut stream: UnixStream, requests: &Sender<Request>, permit: ClientPermit) {
    drop(stream.set_read_timeout(Some(REQUEST_READ_TIMEOUT)));
    drop(stream.set_write_timeout(Some(REQUEST_READ_TIMEOUT)));
    let response = read_command(&stream).and_then(|line| {
        let command = parse_line(line.trim())?;
        let (response, receiver) = channel();
        requests
            .send(Request { command, response })
            .map_err(|_| "Spaceman agent is stopping".to_string())?;
        receiver
            .recv_timeout(RESPONSE_TIMEOUT)
            .map_err(|_| "Spaceman did not respond to the control command".to_string())?
    });
    let (prefix, message) = match response {
        Ok(message) => ("ok", message),
        Err(error) => ("error", error),
    };
    drop(writeln!(stream, "{prefix}\n{message}"));
    // Release the concurrency permit strictly before closing `stream` (which delivers EOF to
    // the client), so a client immediately reconnecting after EOF never sees a spurious busy error.
    drop(permit);
    drop(stream);
}

fn read_command(reader: impl Read) -> Result<String, String> {
    let mut bytes = Vec::new();
    BufReader::new(reader)
        .take(MAX_REQUEST_BYTES + 1)
        .read_until(b'\n', &mut bytes)
        .map_err(|error| format!("failed to read control command: {error}"))?;
    if bytes.len() as u64 > MAX_REQUEST_BYTES {
        return Err("control command is too large".into());
    }
    if !bytes.ends_with(b"\n") {
        return Err("control command must end with a newline".into());
    }
    String::from_utf8(bytes).map_err(|_| "control command is not valid UTF-8".into())
}

fn socket_path() -> Result<PathBuf, String> {
    crate::config::application_support_path("control.sock").ok_or("HOME is unavailable".into())
}

fn parse_line(line: &str) -> Result<Command, String> {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix("move-workspace")
        && (rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        let target = match rest.trim() {
            "" | "next" => DisplayTarget::Next,
            "prev" => DisplayTarget::Prev,
            display => DisplayTarget::Selector(DisplaySelector::parse(display)),
        };
        return Ok(Command::Queue(WorkerAction::MoveWorkspaceToDisplay(target)));
    }
    let parts = trimmed.split_whitespace().collect::<Vec<_>>();
    let action = match parts.as_slice() {
        ["status"] => return Ok(Command::Status),
        ["debug"] => return Ok(Command::Debug),
        ["settings"] => return Ok(Command::Settings),
        ["open", target] => {
            let link = deep_link::parse_input(target).map_err(|error| error.to_string())?;
            return Ok(Command::Open(link));
        }
        ["open-settings"] => {
            return Ok(Command::App(Action::Ui(crate::app::UiAction::OpenSettings)));
        }
        ["open-accessibility"] => {
            return Ok(Command::App(Action::Ui(
                crate::app::UiAction::OpenAccessibility,
            )));
        }
        ["check-for-updates"] => {
            return Ok(Command::App(Action::Ui(
                crate::app::UiAction::CheckForUpdates,
            )));
        }
        ["toggle-launch-at-login"] => {
            return Ok(Command::App(Action::Ui(
                crate::app::UiAction::ToggleLaunchAtLogin,
            )));
        }
        ["pause"] => return Ok(Command::Pause),
        ["resume"] => return Ok(Command::Resume),
        ["restart"] => return Ok(Command::Restart),
        ["quit"] => return Ok(Command::Quit),
        ["restore-command-tab"] => return Ok(Command::RestoreCommandTab),
        ["switch", target] => match WorkspaceStep::parse(target) {
            Some(step) => WorkerAction::StepWorkspace(step),
            None => WorkerAction::SwitchWorkspace(WorkspaceId::parse(target)?),
        },
        ["switch-target", workspace, rest @ ..] => {
            let (target, display) = parse_switch_target(rest)?;
            WorkerAction::SwitchTarget {
                workspace: WorkspaceId::parse(workspace)?,
                target,
                display,
                from_control: true,
            }
        }
        ["back-and-forth"] => WorkerAction::WorkspaceBackAndForth,
        ["move", target] => match WorkspaceStep::parse(target) {
            Some(step) => WorkerAction::MoveFocusedStep {
                step,
                follow: false,
            },
            None => WorkerAction::MoveFocused(WorkspaceId::parse(target)?),
        },
        ["move", target, "--follow"] | ["move", "--follow", target] => {
            match WorkspaceStep::parse(target) {
                Some(step) => WorkerAction::MoveFocusedStep { step, follow: true },
                None => WorkerAction::MoveFocusedFollow(WorkspaceId::parse(target)?),
            }
        }
        ["move-tab", workspace] => WorkerAction::MoveTab {
            target: WorkspaceId::parse(workspace)?,
            follow: false,
        },
        ["move-tab", workspace, "--follow"] | ["move-tab", "--follow", workspace] => {
            WorkerAction::MoveTab {
                target: WorkspaceId::parse(workspace)?,
                follow: true,
            }
        }
        ["move-app", bundle_id, workspace] => {
            WorkerAction::MoveApp((*bundle_id).into(), WorkspaceId::parse(workspace)?)
        }
        ["move-window", rest @ ..] => parse_move_window(rest)?,
        ["focus", "next"] => WorkerAction::CycleFocus,
        ["focus", "prev"] => WorkerAction::CycleFocusPrevious,
        ["focus", direction] => WorkerAction::Focus(direction.parse()?),
        ["move-direction", direction] => WorkerAction::Reorder(direction.parse()?),
        ["layout"] => WorkerAction::ToggleLayout,
        ["fullscreen"] => WorkerAction::ToggleFullscreenLayout,
        ["float"] => WorkerAction::ToggleFloat,
        ["pin"] => WorkerAction::TogglePin,
        ["resize", "shrink"] => WorkerAction::Resize(ResizeDirection::Shrink),
        ["resize", "grow"] => WorkerAction::Resize(ResizeDirection::Grow),
        ["resize", dimension, points] => {
            let (axis, points) = crate::parse_resize_to(dimension, points)?;
            WorkerAction::ResizeTo(axis, points)
        }
        ["balance"] => WorkerAction::Balance,
        ["scratchpad", command] => WorkerAction::Scratchpad(
            ScratchpadCommand::parse(command).ok_or("expected scratchpad toggle|mark")?,
        ),
        ["retile"] => WorkerAction::Retile,
        ["wrong"] => WorkerAction::MarkWrong(None),
        _ => return Err(format!("expected {COMMAND_USAGE}")),
    };
    Ok(Command::Queue(action))
}

/// A number option's value, such as `--window`'s or `--slot`'s.
fn number(value: &str) -> Result<u64, String> {
    value
        .parse::<u64>()
        .map_err(|_| format!("expected a number, got {value:?}"))
}

fn window_number(value: &str) -> Result<u32, String> {
    u32::try_from(number(value)?).map_err(|_| format!("window number out of range: {value}"))
}

/// `switch-target`'s optional window (`--slot ID` for a tile, `--window ID` for any window) or
/// display (`--display ID`, as `ctl debug` reports it, to name a workspace on that display even
/// when it is empty). A window or slot already says which display, so the two do not combine.
fn parse_switch_target(
    arguments: &[&str],
) -> Result<(Option<SwitchWindowTarget>, Option<String>), String> {
    match arguments {
        [] => Ok((None, None)),
        ["--slot", slot] => Ok((
            Some(SwitchWindowTarget::Slot(crate::SlotId(number(slot)?))),
            None,
        )),
        ["--window", window] => Ok((
            Some(SwitchWindowTarget::Window(window_number(window)?)),
            None,
        )),
        ["--display", display] if !display.starts_with("--") => Ok((None, Some((*display).into()))),
        _ => {
            Err("expected switch-target WORKSPACE [--slot ID | --window ID | --display ID]".into())
        }
    }
}

/// `move-window --window ID WORKSPACE [--display ID] [--follow]`, its options in any order.
fn parse_move_window(arguments: &[&str]) -> Result<WorkerAction, String> {
    const USAGE: &str = "expected move-window --window ID WORKSPACE [--display ID] [--follow]";
    let (mut window, mut workspace, mut display, mut follow) = (None, None, None, false);
    let mut arguments = arguments.iter();
    while let Some(&argument) = arguments.next() {
        match argument {
            "--window" if window.is_none() => {
                window = Some(window_number(arguments.next().ok_or(USAGE)?)?);
            }
            "--display" if display.is_none() => {
                let value = arguments.next().filter(|value| !value.starts_with("--"));
                display = Some((*value.ok_or(USAGE)?).to_string());
            }
            "--follow" if !follow => follow = true,
            value if workspace.is_none() && !value.starts_with("--") => {
                workspace = Some(WorkspaceId::parse(value)?);
            }
            _ => return Err(USAGE.into()),
        }
    }
    match (window, workspace) {
        (Some(window), Some(workspace)) => Ok(WorkerAction::MoveWindow {
            window,
            workspace,
            display,
            follow,
        }),
        _ => Err(USAGE.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Direction;

    #[test]
    fn parses_switch_target() {
        let parsed = |line| match parse_line(line).unwrap() {
            Command::Queue(action) => action,
            command => panic!("{line:?} parsed as {command:?}"),
        };
        let three = WorkspaceId::THREE;
        assert_eq!(
            parsed("switch-target 3"),
            WorkerAction::SwitchTarget {
                workspace: three,
                target: None,
                display: None,
                from_control: true,
            }
        );
        assert_eq!(
            parsed("switch-target 3 --slot 12"),
            WorkerAction::SwitchTarget {
                workspace: three,
                target: Some(SwitchWindowTarget::Slot(crate::SlotId(12))),
                display: None,
                from_control: true,
            }
        );
        assert_eq!(
            parsed("switch-target D --window 4021"),
            WorkerAction::SwitchTarget {
                workspace: WorkspaceId::named('D').unwrap(),
                target: Some(SwitchWindowTarget::Window(4021)),
                display: None,
                from_control: true,
            }
        );
        assert!(parse_line("switch-target").is_err());
        assert!(parse_line("switch-target 11").is_err());
        assert!(parse_line("switch-target 3 --slot").is_err());
        assert!(parse_line("switch-target 3 --slot x").is_err());
        assert!(parse_line("switch-target 3 --window 99999999999").is_err());
        assert!(parse_line("switch-target 3 --slot 1 --window 2").is_err());
        assert_eq!(
            parsed("switch-target 3 --display AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE"),
            WorkerAction::SwitchTarget {
                workspace: three,
                target: None,
                display: Some("AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE".into()),
                from_control: true,
            }
        );
        assert!(parse_line("switch-target 3 --display").is_err());
        assert!(parse_line("switch-target 3 --display --follow").is_err());
        assert!(parse_line("switch-target 3 --display A --window 2").is_err());
        assert!(parse_line("switch-target 3 --window 2 --display A").is_err());
        assert!(parse_line("switch-target 3 --slot 1 --display A").is_err());
    }

    #[test]
    fn parses_move_window() {
        let parsed = |line| match parse_line(line).unwrap() {
            Command::Queue(action) => action,
            command => {
                panic!("{line:?} parsed as {command:?}")
            }
        };
        let move_window = |workspace, display: Option<&str>, follow| WorkerAction::MoveWindow {
            window: 4021,
            workspace,
            display: display.map(Into::into),
            follow,
        };
        let three = WorkspaceId::THREE;
        assert_eq!(
            parsed("move-window --window 4021 3"),
            move_window(three, None, false)
        );
        assert_eq!(
            parsed("move-window 3 --window 4021"),
            move_window(three, None, false)
        );
        assert_eq!(
            parsed("move-window --window 4021 D --follow"),
            move_window(WorkspaceId::named('D').unwrap(), None, true)
        );
        assert_eq!(
            parsed("move-window --follow --display ABC --window 4021 3"),
            move_window(three, Some("ABC"), true)
        );
        assert_eq!(
            parsed("move-window --window 4021 3 --display ABC"),
            move_window(three, Some("ABC"), false)
        );
        for refused in [
            "move-window",
            "move-window 3",
            "move-window --window 4021",
            "move-window --window 3",
            "move-window --window x 3",
            "move-window --window 99999999999 3",
            "move-window --window 4021 11",
            "move-window --window 4021 next",
            "move-window --window 4021 3 4",
            "move-window --window 4021 --window 4022 3",
            "move-window --window 4021 3 --display",
            "move-window --window 4021 3 --display --follow",
            "move-window --window 4021 3 --display A --display B",
            "move-window --window 4021 3 --follow --follow",
            "move-window --window 4021 3 --slot 2",
        ] {
            assert!(parse_line(refused).is_err(), "{refused:?} parsed");
        }
        assert!(COMMAND_USAGE.contains("move-window --window ID WORKSPACE"));
    }

    #[test]
    fn parses_control_commands() {
        let queued = |line| match parse_line(line).unwrap() {
            Command::Queue(action) => action,
            command => panic!("{line:?} parsed as {command:?}"),
        };
        assert_eq!(parse_line("status").unwrap(), Command::Status);
        assert_eq!(queued("wrong"), WorkerAction::MarkWrong(None));
        assert_eq!(
            queued("back-and-forth"),
            WorkerAction::WorkspaceBackAndForth
        );
        assert_eq!(
            queued("move-workspace"),
            WorkerAction::MoveWorkspaceToDisplay(DisplayTarget::Next)
        );
        assert_eq!(
            queued("move-workspace next"),
            WorkerAction::MoveWorkspaceToDisplay(DisplayTarget::Next)
        );
        assert_eq!(
            queued("move-workspace prev"),
            WorkerAction::MoveWorkspaceToDisplay(DisplayTarget::Prev)
        );
        assert_eq!(
            queued("move-workspace main"),
            WorkerAction::MoveWorkspaceToDisplay(DisplayTarget::Selector(DisplaySelector::Main))
        );
        assert_eq!(
            queued("move-workspace secondary"),
            WorkerAction::MoveWorkspaceToDisplay(DisplayTarget::Selector(
                DisplaySelector::Secondary
            ))
        );
        assert_eq!(
            queued("move-workspace Studio Display"),
            WorkerAction::MoveWorkspaceToDisplay(DisplayTarget::Selector(
                DisplaySelector::Preferred("Studio Display".into())
            ))
        );
        assert!(parse_line("move-workspace-extra").is_err());
        assert_eq!(
            queued("switch 10"),
            WorkerAction::SwitchWorkspace(WorkspaceId::new(10).unwrap())
        );
        assert!(parse_line("move 11").is_err());
        assert_eq!(
            queued("switch next"),
            WorkerAction::StepWorkspace(WorkspaceStep::Next)
        );
        assert_eq!(
            queued("switch prev"),
            WorkerAction::StepWorkspace(WorkspaceStep::Prev)
        );
        assert_eq!(
            queued("move next"),
            WorkerAction::MoveFocusedStep {
                step: WorkspaceStep::Next,
                follow: false,
            }
        );
        assert_eq!(
            queued("move --follow prev"),
            WorkerAction::MoveFocusedStep {
                step: WorkspaceStep::Prev,
                follow: true,
            }
        );
        assert!(parse_line("switch previous").is_err());
        assert!(parse_line("move-tab next").is_err());
        assert_eq!(
            queued("move 2 --follow"),
            WorkerAction::MoveFocusedFollow(WorkspaceId::new(2).unwrap())
        );
        assert_eq!(
            queued("move --follow D"),
            WorkerAction::MoveFocusedFollow(WorkspaceId::named('D').unwrap())
        );
        assert_eq!(
            queued("switch D"),
            WorkerAction::SwitchWorkspace(WorkspaceId::named('D').unwrap())
        );
        assert_eq!(
            queued("move-tab 2"),
            WorkerAction::MoveTab {
                target: WorkspaceId::new(2).unwrap(),
                follow: false,
            }
        );
        assert_eq!(
            queued("move-tab 2 --follow"),
            WorkerAction::MoveTab {
                target: WorkspaceId::TWO,
                follow: true,
            }
        );
        assert_eq!(
            queued("move-tab --follow D"),
            WorkerAction::MoveTab {
                target: WorkspaceId::named('D').unwrap(),
                follow: true,
            }
        );
        assert!(parse_line("move-tab 11").is_err());
        assert!(parse_line("move-tab").is_err());
        assert_eq!(
            queued("move-app com.example.App 3"),
            WorkerAction::MoveApp("com.example.App".into(), WorkspaceId::new(3).unwrap())
        );
        assert!(parse_line("resume now").is_err());
        assert_eq!(parse_line("restart").unwrap(), Command::Restart);
        assert_eq!(queued("focus left"), WorkerAction::Focus(Direction::Left));
        assert_eq!(
            queued("move-direction right"),
            WorkerAction::Reorder(Direction::Right)
        );
        assert_eq!(queued("layout"), WorkerAction::ToggleLayout);
        assert_eq!(
            queued("resize shrink"),
            WorkerAction::Resize(ResizeDirection::Shrink)
        );
        assert_eq!(
            queued("resize grow"),
            WorkerAction::Resize(ResizeDirection::Grow)
        );
        assert_eq!(
            queued("resize width 1200"),
            WorkerAction::ResizeTo(crate::Axis::Horizontal, 1200)
        );
        assert_eq!(
            queued("resize height 600"),
            WorkerAction::ResizeTo(crate::Axis::Vertical, 600)
        );
        assert!(parse_line("resize width").is_err());
        assert!(parse_line("resize width 0").is_err());
        assert!(parse_line("resize width wide").is_err());
        assert!(parse_line("resize depth 600").is_err());
        assert_eq!(queued("balance"), WorkerAction::Balance);
        assert!(parse_line("balance now").is_err());
        assert_eq!(queued("focus next"), WorkerAction::CycleFocus);
        assert_eq!(queued("focus prev"), WorkerAction::CycleFocusPrevious);
        assert_eq!(queued("fullscreen"), WorkerAction::ToggleFullscreenLayout);
        assert_eq!(queued("float"), WorkerAction::ToggleFloat);
        assert_eq!(queued("pin"), WorkerAction::TogglePin);
        assert_eq!(
            queued("scratchpad toggle"),
            WorkerAction::Scratchpad(ScratchpadCommand::Toggle)
        );
        assert_eq!(
            queued("scratchpad mark"),
            WorkerAction::Scratchpad(ScratchpadCommand::Mark)
        );
        assert!(parse_line("scratchpad").is_err());
        assert!(parse_line("scratchpad show").is_err());
        assert_eq!(
            parse_line("open spaceman://settings/workspaces").unwrap(),
            Command::Open(DeepLink::Settings {
                pane: Some(deep_link::DeepLinkPane::Workspaces),
                unknown_pane: None,
                focus: None,
            })
        );
        assert_eq!(
            parse_line("open labs/scrolling-strip").unwrap(),
            Command::Open(DeepLink::Labs {
                slug: Some("scrolling-strip".into()),
            })
        );
        assert!(parse_line("open https://evil.example/labs").is_err());
        assert!(parse_line("open labs/%2e%2e").is_err());
    }

    #[test]
    fn control_socket_lock_prevents_a_second_server_from_removing_the_first_socket() {
        let path = temporary_socket_path("lock");
        let (requests, _receiver) = channel();
        let server = listen_at(path.clone(), requests).unwrap();
        let (requests, _receiver) = channel();

        assert!(listen_at(path.clone(), requests).is_err());
        assert!(UnixStream::connect(&path).is_ok());
        let lock_path = path.with_extension("lock");
        assert_eq!(
            fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        for secured in [&path, &lock_path] {
            assert_eq!(
                fs::metadata(secured).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        drop(server);
        drop(fs::remove_file(lock_path));
        drop(fs::remove_dir(path.parent().unwrap()));
    }

    #[test]
    fn partial_request_read_is_bounded() {
        let (mut client, server) = UnixStream::pair().unwrap();
        server
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        client.write_all(b"sta").unwrap();
        let error = read_command(server).unwrap_err();

        assert!(error.contains("failed to read control command"));
    }

    #[test]
    fn command_input_requires_a_newline_and_has_a_fixed_limit() {
        assert_eq!(read_command(&b"status\n"[..]).unwrap(), "status\n");
        assert_eq!(
            read_command(&b"status"[..]).unwrap_err(),
            "control command must end with a newline"
        );
        let oversized = vec![b'x'; usize::try_from(MAX_REQUEST_BYTES + 1).unwrap()];
        assert_eq!(
            read_command(oversized.as_slice()).unwrap_err(),
            "control command is too large"
        );
    }

    fn temporary_socket_path(label: &str) -> PathBuf {
        let nonce = crate::config::now().as_nanos();
        std::env::temp_dir()
            .join(format!("spaceman-{label}-{}-{nonce}", std::process::id()))
            .join("control.sock")
    }

    #[test]
    fn slow_client_does_not_block_concurrent_status_request() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;

        let dir =
            std::env::temp_dir().join(format!("spaceman-ctl-concurrent-{}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("control.sock");
        let (tx, rx) = channel::<Request>();
        let _server = listen_at(sock.clone(), tx).unwrap();

        // Client 1 sends a request whose response is held open (simulating a slow worker command).
        let mut slow = UnixStream::connect(&sock).unwrap();
        slow.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        writeln!(slow, "debug").unwrap();
        slow.shutdown(std::net::Shutdown::Write).unwrap();
        let held = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(held.command, Command::Debug));

        // Client 2 sends `status` while Client 1 is still blocked waiting on its response.
        let mut fast = UnixStream::connect(&sock).unwrap();
        fast.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        writeln!(fast, "status").unwrap();
        fast.shutdown(std::net::Shutdown::Write).unwrap();
        let second = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(second.command, Command::Status));
        drop(second.response.send(Ok("alive".to_owned())));

        let mut out = String::new();
        fast.read_to_string(&mut out).unwrap();
        assert_eq!(out.trim(), "ok\nalive");

        // Now complete Client 1 cleanly.
        drop(held.response.send(Ok("done".to_owned())));
        let mut slow_out = String::new();
        slow.read_to_string(&mut slow_out).unwrap();
        assert_eq!(slow_out.trim(), "ok\ndone");

        drop(fs::remove_dir_all(&dir));
    }

    #[test]
    fn control_server_rejects_excess_concurrent_clients_and_releases_permits() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;

        let dir = std::env::temp_dir().join(format!("spaceman-ctl-busy-{}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("control.sock");
        let (tx, rx) = channel::<Request>();
        let _server = listen_at(sock.clone(), tx).unwrap();

        // Deterministically occupy all MAX_CONCURRENT_CLIENTS permits by waiting on each
        // request to arrive over `rx` (blocking each worker thread on `RESPONSE_TIMEOUT`).
        let mut streams = Vec::new();
        let mut held = Vec::new();
        for _ in 0..MAX_CONCURRENT_CLIENTS {
            let mut client = UnixStream::connect(&sock).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            writeln!(client, "status").unwrap();
            client.shutdown(std::net::Shutdown::Write).unwrap();
            held.push(rx.recv_timeout(Duration::from_secs(2)).unwrap());
            streams.push(client);
        }

        // The 5th client receives the immediate busy error instead of hanging.
        let mut overflow = UnixStream::connect(&sock).unwrap();
        overflow
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut busy_reply = String::new();
        overflow.read_to_string(&mut busy_reply).unwrap();
        assert!(
            busy_reply.starts_with("error\n") && busy_reply.contains("busy"),
            "expected busy error, got: {busy_reply:?}"
        );

        // Answer all held requests and read their EOFs so every worker drops its ClientPermit.
        for (req, mut stream) in held.into_iter().zip(streams) {
            drop(req.response.send(Ok("ok".to_owned())));
            let mut reply = String::new();
            stream.read_to_string(&mut reply).unwrap();
            assert_eq!(reply.trim(), "ok\nok");
        }

        // Permits are released: a subsequent client succeeds cleanly.
        let mut after = UnixStream::connect(&sock).unwrap();
        after
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        writeln!(after, "status").unwrap();
        after.shutdown(std::net::Shutdown::Write).unwrap();
        let next = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(next.response.send(Ok("recovered".to_owned())));
        let mut ok_reply = String::new();
        after.read_to_string(&mut ok_reply).unwrap();
        assert_eq!(ok_reply.trim(), "ok\nrecovered");

        drop(fs::remove_dir_all(&dir));
    }
}

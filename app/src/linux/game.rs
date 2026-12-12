//! Linux side of `game`: finding the game process and its window.
//!
//! Read-only, like the Windows side: process names come from `/proc/*/cmdline`
//! and windows from Hyprland's own query socket; nothing is opened inside the
//! game and no `hyprctl` is spawned.
//!
//! The engine polls these about once a second, so each public call costs at
//! most one `/proc` scan or a round trip or two on a local socket.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;

/// A top-level window of the game: the compositor's window address (Hyprland
/// reports it as `0x...`). Plain data, `Copy`, comparable, like an `HWND`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowId(pub u64);

// ---------------------------------------------------------------- processes

/// The executable name of a process from its raw `/proc/<pid>/cmdline`.
///
/// Under Proton `comm` is a thread name (`GameThread`) and `exe` is the Wine
/// loader, so the only place the game's name appears is `argv[0]`, as a
/// Windows path (`S:\...\Win64\Discovery-d.exe`). Wrapper processes carry the
/// name in later arguments, which must not count, so only `argv[0]` is read.
/// Both `/` and `\` separate its parts.
fn exe_name(cmdline: &[u8]) -> Option<String> {
    let argv0 = cmdline.split(|&b| b == 0).next()?;
    let argv0 = String::from_utf8_lossy(argv0);
    let name = argv0.rsplit(['/', '\\']).next()?;
    (!name.is_empty()).then(|| name.to_string())
}

/// Every running process whose executable name matches the pattern list (see
/// `name_matches`).
pub fn find_processes(exe_pattern: &str) -> Vec<u32> {
    let Ok(dir) = std::fs::read_dir("/proc") else { return Vec::new() };
    let mut found = Vec::new();
    for entry in dir.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
        // Processes come and go while scanning, and kernel threads have no cmdline.
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else { continue };
        if exe_name(&cmdline).is_some_and(|n| super::name_matches(exe_pattern, &n)) {
            found.push(pid);
        }
    }
    found.sort_unstable();
    found
}

// ------------------------------------------------------------ Hyprland IPC

/// Longest wait for the compositor; a hung one must not stall the engine loop.
const IPC_TIMEOUT: Duration = Duration::from_millis(750);

/// The command socket of the running Hyprland: `$XDG_RUNTIME_DIR/hypr/<signature>/.socket.sock`.
///
/// The signature comes from the environment. If it is missing (a session
/// manager that didn't pass it on to an autostarted app), the most recently
/// created instance directory is used instead.
fn hypr_socket() -> Result<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).ok_or_else(|| anyhow!("XDG_RUNTIME_DIR is not set"))?;
    let hypr = runtime.join("hypr");
    if let Some(sig) = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").filter(|s| !s.is_empty()) {
        return Ok(hypr.join(sig).join(".socket.sock"));
    }
    std::fs::read_dir(&hypr)
        .with_context(|| format!("no Hyprland instance in {}", hypr.display()))?
        .flatten()
        .map(|e| e.path().join(".socket.sock"))
        .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
        .max()
        .map(|(_, p)| p)
        .ok_or_else(|| anyhow!("no Hyprland instance in {}", hypr.display()))
}

/// Sends one command and reads the reply to EOF (Hyprland closes the
/// connection after answering).
fn hypr_request(command: &str) -> Result<String> {
    let path = hypr_socket()?;
    let mut s = UnixStream::connect(&path).with_context(|| format!("connecting to {}", path.display()))?;
    s.set_read_timeout(Some(IPC_TIMEOUT))?;
    s.set_write_timeout(Some(IPC_TIMEOUT))?;
    s.write_all(command.as_bytes())?;
    let mut reply = String::new();
    s.read_to_string(&mut reply).with_context(|| format!("reading the reply to {command}"))?;
    Ok(reply)
}

/// Runs a query and parses its JSON reply. Failures are logged at debug level
/// only: the engine polls, and a compositor that isn't Hyprland would
/// otherwise fill the log.
fn hypr_query<T: for<'de> Deserialize<'de>>(command: &str) -> Option<T> {
    let reply = hypr_request(command).and_then(|r| serde_json::from_str(&r).with_context(|| format!("parsing the reply to {command}")));
    match reply {
        Ok(v) => Some(v),
        Err(e) => {
            log::debug!("hyprland {command}: {e:#}");
            None
        }
    }
}

fn default_true() -> bool {
    true
}

/// The fields of `j/clients` (and `j/activewindow`) that are used. Unknown
/// fields are ignored and missing ones default, as Hyprland's output changes
/// between versions (`j/activewindow` is `{}` with nothing focused).
#[derive(Debug, Default, Deserialize)]
struct Client {
    #[serde(default)]
    address: String,
    #[serde(default = "default_true")]
    mapped: bool,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    pid: i64,
    #[serde(default)]
    size: [i64; 2],
    #[serde(default)]
    monitor: i64,
    #[serde(default)]
    workspace: Workspace,
}

#[derive(Debug, Default, Deserialize)]
struct Workspace {
    #[serde(default)]
    id: i64,
}

#[derive(Debug, Default, Deserialize)]
struct Monitor {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    width: i64,
    #[serde(default)]
    height: i64,
    #[serde(default, rename = "specialWorkspace")]
    special_workspace: Workspace,
}

impl Client {
    fn id(&self) -> Option<WindowId> {
        u64::from_str_radix(self.address.strip_prefix("0x")?, 16).ok().map(WindowId)
    }

    /// Special (scratchpad) workspaces have negative ids.
    fn on_special_workspace(&self) -> bool {
        self.workspace.id < 0
    }
}

fn clients() -> Option<Vec<Client>> {
    hypr_query("j/clients")
}

fn monitors() -> Option<Vec<Monitor>> {
    hypr_query("j/monitors")
}

fn client(window: WindowId) -> Option<Client> {
    clients()?.into_iter().find(|c| c.id() == Some(window))
}

// ----------------------------------------------------------------- windows

/// Largest visible top-level window of the process, on any workspace or
/// monitor (the game is recorded wherever the user keeps it).
pub fn find_main_window(pid: u32) -> Option<WindowId> {
    main_window(&clients()?, pid)
}

/// Windows smaller than this are not the game (same bar as the Windows side).
const MIN_AREA: i64 = 200 * 200;

fn main_window(clients: &[Client], pid: u32) -> Option<WindowId> {
    clients
        .iter()
        .filter(|c| c.pid == i64::from(pid) && c.mapped && !c.hidden)
        .filter_map(|c| Some((c.id()?, c.size[0].max(0) * c.size[1].max(0))))
        .filter(|&(_, area)| area > MIN_AREA)
        .max_by_key(|&(_, area)| area)
        .map(|(id, _)| id)
}

/// Whether the window is out of sight in a way the user would call minimized.
///
/// Hyprland has no minimize, so this is the nearest equivalents: the window is
/// not mapped, is hidden by the compositor (a background tab of a group), or
/// sits on a special workspace (scratchpad) that is not currently shown.
/// Being on another normal workspace does not count: the game is recorded on
/// any workspace, and the portal capture keeps delivering frames there. A
/// window that can't be found at all is not reported as minimized.
pub fn is_minimized(window: WindowId) -> bool {
    let Some(c) = client(window) else { return false };
    if !c.mapped || c.hidden {
        return true;
    }
    if !c.on_special_workspace() {
        return false;
    }
    let Some(monitors) = monitors() else { return false };
    special_workspace_hidden(&c, &monitors)
}

fn special_workspace_hidden(c: &Client, monitors: &[Monitor]) -> bool {
    c.on_special_workspace() && !monitors.iter().any(|m| m.special_workspace.id == c.workspace.id)
}

/// Whether the window has keyboard focus.
pub fn is_foreground(window: WindowId) -> bool {
    hypr_query::<Client>("j/activewindow").is_some_and(|c| c.id() == Some(window))
}

/// Size of the window in pixels (width, height).
///
/// Hyprland's `size` is the window's own rectangle, which for an XWayland game
/// in borderless fullscreen can briefly be wrong: a client size of 3908x1460
/// was seen on a 3440x1440 monitor while the game rendered 3440x1440. The
/// engine only compares these sizes to pick the biggest window, and the
/// capture takes its real frame size from the stream, so the value is clamped
/// to the monitor the window is on: what the window can actually show.
pub fn window_size(window: WindowId) -> Option<(u32, u32)> {
    let c = client(window)?;
    let monitor = monitors().and_then(|ms| ms.into_iter().find(|m| m.id == c.monitor));
    Some(clamped_size(&c, monitor.as_ref()))
}

fn clamped_size(c: &Client, monitor: Option<&Monitor>) -> (u32, u32) {
    let (mut w, mut h) = (c.size[0].max(0), c.size[1].max(0));
    if let Some(m) = monitor.filter(|m| m.width > 0 && m.height > 0) {
        w = w.min(m.width);
        h = h.min(m.height);
    }
    (w as u32, h as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENTS: &str = include_str!("fixtures/hypr_clients.json");
    const MONITORS: &str = include_str!("fixtures/hypr_monitors.json");
    const GAME_PID: u32 = 3431363;

    fn clients_fixture() -> Vec<Client> {
        serde_json::from_str(CLIENTS).expect("fixture parses")
    }

    fn monitors_fixture() -> Vec<Monitor> {
        serde_json::from_str(MONITORS).expect("fixture parses")
    }

    #[test]
    fn exe_name_is_the_basename_of_argv0_only() {
        let game = br"S:\steamapps\common\The Finals\Discovery\Binaries\Win64\Discovery-d.exe";
        assert_eq!(exe_name(game).as_deref(), Some("Discovery-d.exe"));
        // Arguments after the first NUL are ignored.
        let mut with_args = game.to_vec();
        with_args.extend(b"\0-windowed\0");
        assert_eq!(exe_name(&with_args).as_deref(), Some("Discovery-d.exe"));
        assert_eq!(exe_name(b"/usr/bin/python3\0x").as_deref(), Some("python3"));
        assert_eq!(exe_name(b""), None);
    }

    #[test]
    fn only_the_game_process_matches_discovery() {
        let matches = |cmdline: &[u8]| exe_name(cmdline).is_some_and(|n| crate::game::name_matches("Discovery*.exe", &n));
        assert!(matches(b"S:\\steamapps\\common\\The Finals\\Discovery\\Binaries\\Win64\\Discovery-d.exe\0"));
        assert!(!matches(b"c:\\windows\\system32\\steam.exe\0/home/u/.local/share/Steam/steamapps/common/The Finals/Discovery/Binaries/Win64/Discovery.exe\0"));
        assert!(!matches(b"python3\0/home/u/proton\0waitforexitandrun\0/home/u/Discovery.exe\0"));
    }

    #[test]
    fn clients_fixture_parses_and_ids_come_from_the_address() {
        let cs = clients_fixture();
        assert_eq!(cs.len(), 2);
        assert_eq!(cs[0].id(), Some(WindowId(0x55f7841b88a0)));
        assert_eq!(cs[0].pid, i64::from(GAME_PID));
    }

    #[test]
    fn main_window_matches_the_pid_and_ignores_others() {
        let cs = clients_fixture();
        assert_eq!(main_window(&cs, GAME_PID), Some(WindowId(0x55f7841b88a0)));
        assert_eq!(main_window(&cs, 1), None);
    }

    #[test]
    fn main_window_skips_hidden_unmapped_and_tiny_windows_and_takes_the_largest() {
        let json = r#"[
            {"address":"0x1","pid":7,"size":[100,100]},
            {"address":"0x2","pid":7,"size":[800,600],"hidden":true},
            {"address":"0x3","pid":7,"size":[800,600],"mapped":false},
            {"address":"0x4","pid":7,"size":[800,600]},
            {"address":"0x5","pid":7,"size":[1920,1080]},
            {"address":"0x6","pid":8,"size":[3000,3000]}
        ]"#;
        let cs: Vec<Client> = serde_json::from_str(json).expect("parses");
        assert_eq!(main_window(&cs, 7), Some(WindowId(5)));
    }

    #[test]
    fn size_is_clamped_to_its_monitor() {
        let cs = clients_fixture();
        let ms = monitors_fixture();
        let mon = ms.iter().find(|m| m.id == cs[0].monitor);
        assert_eq!(clamped_size(&cs[0], mon), (3440, 1440));

        // The oversized client rectangle seen on the real machine.
        let mut wide = Client { size: [3908, 1460], monitor: cs[0].monitor, ..Default::default() };
        assert_eq!(clamped_size(&wide, mon), (3440, 1440));
        // Smaller windows keep their size, and an unknown monitor leaves it as is.
        wide.size = [1280, 720];
        assert_eq!(clamped_size(&wide, mon), (1280, 720));
        wide.size = [3908, 1460];
        assert_eq!(clamped_size(&wide, None), (3908, 1460));
    }

    #[test]
    fn special_workspaces_hide_only_when_not_shown() {
        let mut ms = monitors_fixture();
        let scratch = Client { workspace: Workspace { id: -98 }, ..Default::default() };
        assert!(special_workspace_hidden(&scratch, &ms));
        ms[0].special_workspace.id = -98;
        assert!(!special_workspace_hidden(&scratch, &ms));
        // A normal workspace is never "hidden", visible or not.
        let normal = Client { workspace: Workspace { id: 13 }, ..Default::default() };
        assert!(!special_workspace_hidden(&normal, &monitors_fixture()));
    }

    #[test]
    fn replies_with_missing_or_extra_fields_still_parse() {
        let none: Client = serde_json::from_str("{}").expect("empty activewindow parses");
        assert_eq!(none.id(), None);
        assert!(none.mapped);
        let extra: Client = serde_json::from_str(r#"{"address":"0xff","somethingNew":{"a":1}}"#).expect("parses");
        assert_eq!(extra.id(), Some(WindowId(255)));
    }

    /// Needs the game running under Hyprland: `cargo test live_game -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_game_window() {
        let found = crate::game::find_game_window("Discovery*.exe");
        println!("find_game_window = {found:?}");
        if let Some((pid, w)) = found {
            println!("pid {pid}: window_size = {:?}, is_foreground = {}, is_minimized = {}", window_size(w), is_foreground(w), is_minimized(w));
        }
    }
}

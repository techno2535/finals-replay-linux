//! Find the game process and its main window. Read-only queries only: nothing
//! is injected into or opened inside the game process (anti-cheat friendly).

#[cfg(windows)]
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
#[cfg(windows)]
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetWindow, GetWindowRect, GetWindowThreadProcessId, GW_OWNER, IsIconic,
    IsWindowVisible,
};
#[cfg(windows)]
use windows::core::BOOL;

/// A top-level window of the game, as the platform names it: an `HWND` on
/// Windows (the Linux one is in `linux/game.rs`).
#[cfg(windows)]
pub type WindowId = HWND;

/// First running process with this executable name.
pub fn find_process(exe_name: &str) -> Option<u32> {
    find_processes(exe_name).into_iter().next()
}

/// The process (of possibly several with this name) that owns the largest window.
pub fn find_game_window(exe_name: &str) -> Option<(u32, WindowId)> {
    find_processes(exe_name).into_iter().filter_map(|pid| find_main_window(pid).map(|h| (pid, h))).max_by_key(|(_, h)| {
        window_size(*h).map(|(w, hh)| w as u64 * hh as u64).unwrap_or(0)
    })
}

/// Match an executable name against a pattern list: comma-separated, case
/// insensitive, `*` wildcards (e.g. "Discovery*.exe").
pub fn name_matches(pattern: &str, name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    pattern.split(',').map(|p| p.trim().to_ascii_lowercase()).filter(|p| !p.is_empty()).any(|p| glob(&p, &name))
}

fn glob(p: &str, s: &str) -> bool {
    let parts: Vec<&str> = p.split('*').collect();
    if parts.len() == 1 {
        return p == s;
    }
    let mut rest = s;
    for (i, part) in parts.iter().enumerate() {
        if i == 0 {
            match rest.strip_prefix(part) {
                Some(r) => rest = r,
                None => return false,
            }
        } else if i == parts.len() - 1 {
            return rest.ends_with(part);
        } else {
            match rest.find(part) {
                Some(k) => rest = &rest[k + part.len()..],
                None => return false,
            }
        }
    }
    true
}

#[cfg(windows)]
pub fn find_processes(exe_pattern: &str) -> Vec<u32> {
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return Vec::new() };
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut found = Vec::new();
        if Process32FirstW(snap, &mut e).is_ok() {
            loop {
                let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
                let name = String::from_utf16_lossy(&e.szExeFile[..len]);
                if name_matches(exe_pattern, &name) {
                    found.push(e.th32ProcessID);
                }
                if Process32NextW(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
        found
    }
}

#[cfg(windows)]
struct Search {
    pid: u32,
    best: Option<(HWND, i64)>,
}

#[cfg(windows)]
unsafe extern "system" fn enum_cb(hwnd: HWND, lp: LPARAM) -> BOOL {
    unsafe {
        let s = &mut *(lp.0 as *mut Search);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == s.pid && IsWindowVisible(hwnd).as_bool() && GetWindow(hwnd, GW_OWNER).map(|h| h.is_invalid()).unwrap_or(true) {
            let mut r = RECT::default();
            if GetWindowRect(hwnd, &mut r).is_ok() {
                let area = ((r.right - r.left) as i64) * ((r.bottom - r.top) as i64);
                if area > 200 * 200 && s.best.map(|b| area > b.1).unwrap_or(true) {
                    s.best = Some((hwnd, area));
                }
            }
        }
        BOOL(1)
    }
}

#[cfg(windows)]
/// Largest visible top-level window of the process.
pub fn find_main_window(pid: u32) -> Option<HWND> {
    let mut s = Search { pid, best: None };
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut s as *mut _ as isize));
    }
    s.best.map(|b| b.0)
}

#[cfg(windows)]
pub fn is_minimized(hwnd: HWND) -> bool {
    unsafe { IsIconic(hwnd).as_bool() }
}

#[cfg(windows)]
pub fn is_foreground(hwnd: HWND) -> bool {
    unsafe { GetForegroundWindow() == hwnd }
}

#[cfg(windows)]
pub fn window_size(hwnd: HWND) -> Option<(u32, u32)> {
    let mut r = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut r).ok()? };
    Some(((r.right - r.left).max(0) as u32, (r.bottom - r.top).max(0) as u32))
}

#[cfg(test)]
mod tests {
    use super::name_matches;
    #[test]
    fn patterns() {
        assert!(name_matches("Discovery*.exe", "Discovery-d.exe"));
        assert!(name_matches("Discovery*.exe", "discovery.exe"));
        assert!(!name_matches("Discovery*.exe", "DiscoveryLauncher.dll"));
        assert!(name_matches("foo.exe, Discovery*.exe", "Discovery-d.exe"));
        assert!(name_matches("powershell.exe", "PowerShell.exe"));
        assert!(!name_matches("Discovery.exe", "Discovery-d.exe"));
    }
}

#[cfg(target_os = "linux")]
#[path = "linux/game.rs"]
mod platform;
#[cfg(target_os = "linux")]
pub use platform::*;

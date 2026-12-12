//! Start with Windows: a per-user `Run` entry (no admin needed) that launches
//! the app hidden in the tray. Windows' own Startup apps switch (Task Manager,
//! Settings) keeps working on top of it, since it keys off the same value name.

use std::path::Path;

pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub const VALUE_NAME: &str = "Finals Replay";
/// Passed by the Run entry: start in the tray without opening the window.
pub const TRAY_ARG: &str = "--tray";

/// The command line stored in the Run entry for this executable.
pub fn command_line(exe: &Path) -> String {
    format!("\"{}\" {TRAY_ARG}", exe.display())
}

/// Whether the launch arguments ask for a tray-only start.
pub fn started_in_tray<I: IntoIterator<Item = S>, S: AsRef<str>>(args: I) -> bool {
    args.into_iter().any(|a| a.as_ref() == TRAY_ARG)
}

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
/// Adds (pointing at the running executable) or removes the Run entry.
pub fn apply(enabled: bool) -> anyhow::Result<()> {
    use windows::Win32::System::Registry::{HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW};
    use windows::core::PCWSTR;
    let key_name = wide(RUN_KEY);
    let value = wide(VALUE_NAME);
    let mut key = HKEY::default();
    unsafe {
        RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(key_name.as_ptr()), None, KEY_SET_VALUE, &mut key).ok()?;
        let r = if enabled {
            let cmd = wide(&command_line(&std::env::current_exe()?));
            let bytes = std::slice::from_raw_parts(cmd.as_ptr() as *const u8, cmd.len() * 2);
            RegSetValueExW(key, PCWSTR(value.as_ptr()), None, REG_SZ, Some(bytes)).ok()
        } else {
            match RegDeleteValueW(key, PCWSTR(value.as_ptr())).ok() {
                Err(e) if e.code() == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND.to_hresult() => Ok(()),
                r => r,
            }
        };
        let _ = RegCloseKey(key);
        r?;
    }
    Ok(())
}

/// The platform's start-at-login entry: `apply`.
#[cfg(target_os = "linux")]
#[path = "linux/autostart.rs"]
mod platform;
#[cfg(target_os = "linux")]
pub use platform::apply;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_entry_quotes_the_path_and_asks_for_the_tray() {
        let cmd = command_line(Path::new(r"C:\Users\A B\AppData\Local\Finals Replay\finals-replay.exe"));
        assert_eq!(cmd, r#""C:\Users\A B\AppData\Local\Finals Replay\finals-replay.exe" --tray"#);
        assert!(started_in_tray(["x.exe", "--tray"]));
        assert!(!started_in_tray(["x.exe", "--overhead-test"]));
    }
}

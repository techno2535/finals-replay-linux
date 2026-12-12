//! Linux side of `autostart`: start at login, hidden in the tray.
//!
//! An XDG autostart entry (`~/.config/autostart/finals-replay.desktop`). Plain
//! desktop sessions and uwsm-managed ones (Omarchy: systemd's
//! `xdg-autostart-generator` turns the entry into a user unit) both honour it.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::TRAY_ARG;

const ENTRY_NAME: &str = "finals-replay.desktop";

fn entry_path() -> Result<PathBuf> {
    Ok(dirs::config_dir().context("no config folder")?.join("autostart").join(ENTRY_NAME))
}

/// One `Exec=` argument, quoted as the Desktop Entry spec asks: arguments with
/// reserved characters go in double quotes with `"`, `` ` ``, `$` and `\`
/// backslash-escaped; `%` is doubled so it isn't taken for a field code. The
/// whole value is then a string-escaped key file value, where each `\` must be
/// doubled again.
fn exec_arg(arg: &str) -> String {
    const RESERVED: &[char] = &[' ', '\t', '\n', '"', '\'', '\\', '>', '<', '~', '|', '&', ';', '$', '*', '?', '#', '(', ')', '`'];
    let arg = arg.replace('%', "%%");
    if !arg.contains(RESERVED) {
        return arg;
    }
    let mut quoted = String::from("\"");
    for c in arg.chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    quoted.replace('\\', "\\\\")
}

/// The text of the entry that starts `exe` in the tray.
fn desktop_entry(exe: &Path) -> Result<String> {
    let exe = exe.to_str().context("the executable's path isn't valid UTF-8")?;
    if exe.contains(['\n', '\r']) {
        bail!("the executable's path contains a line break");
    }
    Ok(format!(
        "[Desktop Entry]\nType=Application\nName=Finals Replay\nComment=Records THE FINALS and reports your matches\nExec={} {TRAY_ARG}\nTerminal=false\nX-GNOME-Autostart-enabled=true\n",
        exec_arg(exe)
    ))
}

/// Adds or removes the start-at-login entry for the running executable, which
/// starts hidden in the tray (`TRAY_ARG`). Idempotent: the entry is only
/// rewritten when its text differs, which also repoints it when the binary has
/// moved.
pub fn apply(enabled: bool) -> Result<()> {
    let path = entry_path()?;
    if enabled {
        let exe = installed_exe(std::env::current_exe().context("finding the running executable")?);
        write_entry(&path, &desktop_entry(&exe)?)
    } else {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).with_context(|| format!("removing {}", path.display())),
            _ => Ok(()),
        }
    }
}

/// The path to start at login. After a package upgrade replaces the binary
/// under a running copy, Linux reports `current_exe()` as "<path> (deleted)";
/// the path without that suffix is the new file.
fn installed_exe(exe: PathBuf) -> PathBuf {
    match exe.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(p) => PathBuf::from(p),
        None => exe,
    }
}

fn write_entry(path: &Path, text: &str) -> Result<()> {
    if std::fs::read_to_string(path).is_ok_and(|current| current == text) {
        return Ok(());
    }
    let dir = path.parent().context("entry path has no folder")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    // Written beside it and renamed, so the session never reads half an entry.
    let tmp = path.with_extension("desktop.tmp");
    std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_paths_are_not_quoted() {
        assert_eq!(exec_arg("/opt/finals-replay/finals-replay"), "/opt/finals-replay/finals-replay");
    }

    #[test]
    fn spaces_and_special_characters_are_quoted_and_escaped() {
        assert_eq!(exec_arg("/home/a b/finals replay"), "\"/home/a b/finals replay\"");
        // $ and " are escaped inside the quotes, then every backslash doubled.
        assert_eq!(exec_arg("/x/$y\"z"), r#""/x/\\$y\\"z""#);
        assert_eq!(exec_arg(r"/x/a\b"), r#""/x/a\\\\b""#);
        assert_eq!(exec_arg("/x/50%/app"), "/x/50%%/app");
    }

    #[test]
    fn a_replaced_binary_keeps_its_path() {
        assert_eq!(installed_exe(PathBuf::from("/usr/bin/finals-replay (deleted)")), PathBuf::from("/usr/bin/finals-replay"));
        assert_eq!(installed_exe(PathBuf::from("/usr/bin/finals-replay")), PathBuf::from("/usr/bin/finals-replay"));
    }

    #[test]
    fn entry_starts_the_exe_in_the_tray() {
        let text = desktop_entry(Path::new("/home/a b/finals-replay")).expect("entry");
        assert!(text.starts_with("[Desktop Entry]\n"));
        assert!(text.contains("\nExec=\"/home/a b/finals-replay\" --tray\n"));
        assert!(text.contains("\nTerminal=false\n"));
        assert!(desktop_entry(Path::new("/x\ny")).is_err());
    }

    #[test]
    fn writing_is_idempotent_and_follows_a_moved_binary() {
        let dir = std::env::temp_dir().join(format!("frl-autostart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("autostart").join(ENTRY_NAME);
        let old = desktop_entry(Path::new("/old/finals-replay")).expect("entry");
        write_entry(&path, &old).expect("write");
        let first = std::fs::metadata(&path).expect("meta").modified().expect("mtime");
        std::thread::sleep(std::time::Duration::from_millis(20));
        write_entry(&path, &old).expect("rewrite");
        assert_eq!(std::fs::metadata(&path).expect("meta").modified().expect("mtime"), first);
        let new = desktop_entry(Path::new("/new/finals-replay")).expect("entry");
        write_entry(&path, &new).expect("update");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), new);
        assert!(!path.with_extension("desktop.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

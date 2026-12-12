//! The global clip key on Hyprland, chosen in Settings.
//!
//! The app owns `~/.config/hypr/finals-replay.lua`, which holds one bind:
//! the chosen key runs `finals-replay-clip <fallback>`. The user's
//! `hyprland.lua` gets one guarded `dofile` line (added once, after the user
//! agrees) and is never edited otherwise. Applying a key rewrites the file,
//! runs `hyprctl reload` and looks for new `hyprctl configerrors`; on any the
//! previous files are put back.
//!
//! Hyprland here is configured in Lua (Omarchy). `o` is a global that
//! Omarchy's `default/hypr/helpers.lua` creates (`o = o or {}`) while
//! `hyprland.lua` loads `default.hypr.omarchy`, so a file `dofile`d at the end
//! of `hyprland.lua` can call `o.bind` with no `require`.
//!
//! Everything that touches the system goes through [`Hypr`] (config folder and
//! a `hyprctl` runner), so tests use a temp folder and a fake `hyprctl`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

/// Description of our bind, to tell it from the user's own binds.
pub const BIND_DESCRIPTION: &str = "Finals Replay: clip";
/// The wrapper the bind runs.
const WRAPPER: &str = "finals-replay-clip";
const LUA_FILE: &str = "finals-replay.lua";
const LOADER_COMMENT: &str = "-- Added by Finals Replay: loads the clip key chosen in its Settings (the app rewrites finals-replay.lua).";

// Hyprland's modifier bits, as `hyprctl binds -j` reports them
// (`eHyprlandModifiers`: SHIFT, CAPS, CTRL, ALT, MOD2, MOD3, SUPER, MOD5).
const MOD_SHIFT: u64 = 1;
const MOD_CTRL: u64 = 1 << 2;
const MOD_ALT: u64 = 1 << 3;
const MOD_SUPER: u64 = 1 << 6;

/// What a settings page needs to know before showing the clip key.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Status {
    /// Running under Hyprland (`HYPRLAND_INSTANCE_SIGNATURE` is set).
    pub hyprland: bool,
    /// `hyprland.lua` exists (a `hyprland.conf` setup isn't handled).
    pub lua_config: bool,
    /// `hyprland.lua` already loads `finals-replay.lua`.
    pub loader: bool,
}

/// Runs `hyprctl`; a fake in tests.
pub trait Ctl: Send + Sync {
    fn run(&self, args: &[&str]) -> Result<String>;
}

pub struct RealCtl;

impl Ctl for RealCtl {
    fn run(&self, args: &[&str]) -> Result<String> {
        let out = std::process::Command::new("hyprctl")
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .context("couldn't run hyprctl")?;
        if !out.status.success() {
            bail!("hyprctl {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

/// Hyprland's config folder and a way to run `hyprctl`.
pub struct Hypr {
    pub dir: PathBuf,
    pub ctl: Box<dyn Ctl>,
}

impl Hypr {
    /// `$XDG_CONFIG_HOME/hypr`, which is where Hyprland looks.
    pub fn real() -> Self {
        Self { dir: dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("hypr"), ctl: Box::new(RealCtl) }
    }

    fn config(&self) -> PathBuf {
        self.dir.join("hyprland.lua")
    }

    fn bind_file(&self) -> PathBuf {
        self.dir.join(LUA_FILE)
    }

    pub fn status(&self, hyprland: bool) -> Status {
        let config = std::fs::read_to_string(self.config());
        Status { hyprland, lua_config: config.is_ok(), loader: config.map(|c| has_loader(&c)).unwrap_or(false) }
    }

    /// The binding already holding `key`, if it isn't ours (a description).
    pub fn conflict(&self, key: &str) -> Result<Option<String>> {
        let json = self.ctl.run(&["binds", "-j"])?;
        find_conflict(&json, key)
    }

    /// Writes the bind file for `key`, adds the loader line first when
    /// `add_loader` (backing `hyprland.lua` up), reloads Hyprland and checks
    /// for new config errors. On any error the previous files are restored and
    /// Hyprland reloaded again.
    pub fn apply(&self, key: &str, fallback: &str, add_loader: bool, now_unix: u64) -> Result<()> {
        let key = normalize_key(key)?;
        validate_fallback(fallback)?;
        let config_path = self.config();
        let config_before = std::fs::read(&config_path).map_err(|_| anyhow!("Hyprland isn't using a hyprland.lua here, so the key can't be set up automatically."))?;
        let loader = has_loader(&String::from_utf8_lossy(&config_before));
        if !loader && !add_loader {
            bail!("hyprland.lua doesn't load finals-replay.lua yet.");
        }
        let file_before = std::fs::read(self.bind_file()).ok();
        let errors_before = self.ctl.run(&["configerrors"]).unwrap_or_default();

        if !loader {
            std::fs::write(self.dir.join(format!("hyprland.lua.bak.{now_unix}")), &config_before).context("couldn't back up hyprland.lua")?;
            append_loader(&config_path)?;
        }
        write_atomic(&self.bind_file(), render_lua(&key, fallback).as_bytes())?;

        let outcome = self.ctl.run(&["reload"]).and_then(|_| {
            let after = self.ctl.run(&["configerrors"])?;
            let new = new_errors(&errors_before, &after);
            if new.is_empty() { Ok(()) } else { Err(anyhow!(new)) }
        });
        if let Err(e) = outcome {
            if !loader {
                let _ = std::fs::write(&config_path, &config_before);
            }
            match &file_before {
                Some(old) => {
                    let _ = write_atomic(&self.bind_file(), old);
                }
                None => {
                    let _ = std::fs::remove_file(self.bind_file());
                }
            }
            let _ = self.ctl.run(&["reload"]);
            return Err(e);
        }
        Ok(())
    }
}

/// Error lines in `after` that weren't in `before`, one per line.
fn new_errors(before: &str, after: &str) -> String {
    let old: Vec<&str> = before.lines().map(str::trim).collect();
    after.lines().map(str::trim).filter(|l| !l.is_empty() && !old.contains(l)).collect::<Vec<_>>().join("\n")
}

// ------------------------------------------------------------------ loader

/// The line added to `hyprland.lua`: loads the bind file if it exists, so
/// deleting it never breaks the config. Follows XDG_CONFIG_HOME like Hyprland.
pub fn loader_line() -> String {
    format!(
        "do local base = os.getenv(\"XDG_CONFIG_HOME\"); if not base or base == \"\" then base = os.getenv(\"HOME\") .. \"/.config\" end; local path = base .. \"/hypr/{LUA_FILE}\"; local file = io.open(path, \"r\"); if file then file:close(); dofile(path) end end"
    )
}

/// Whether a code line (not a comment) of `hyprland.lua` already loads our file.
pub fn has_loader(config: &str) -> bool {
    config.lines().any(|l| !l.trim_start().starts_with("--") && l.contains(LUA_FILE))
}

/// Appends the comment and loader line to the end of `hyprland.lua`, in place
/// (a symlinked config stays a symlink), starting a new line if needed.
fn append_loader(config: &Path) -> Result<()> {
    use std::io::Write;
    let old = std::fs::read_to_string(config)?;
    let mut f = std::fs::OpenOptions::new().append(true).open(config).context("couldn't write hyprland.lua")?;
    let lead = if old.ends_with('\n') || old.is_empty() { "\n" } else { "\n\n" };
    write!(f, "{lead}{LOADER_COMMENT}\n{}\n", loader_line())?;
    Ok(())
}

fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension("lua.tmp");
    std::fs::write(&tmp, data).with_context(|| format!("couldn't write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("couldn't replace {}", path.display()))?;
    Ok(())
}

// ------------------------------------------------------------------ the bind file

/// A string literal for Lua: backslashes and double quotes escaped. Newlines
/// and other control characters are refused by `validate_fallback` first, but
/// are escaped here too so the result is always one valid literal.
pub fn lua_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\{}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// What `finals-replay.lua` contains for a (valid) key and fallback.
pub fn render_lua(key: &str, fallback: &str) -> String {
    let command = if fallback.trim().is_empty() { WRAPPER.to_string() } else { format!("{WRAPPER} {}", fallback.trim()) };
    format!(
        "-- Managed by Finals Replay. This file is regenerated from the app's Settings;\n-- edits are overwritten. Delete it (and its loader line in hyprland.lua) to remove the bind.\no.bind({}, {}, {})\n",
        lua_string(key),
        lua_string(BIND_DESCRIPTION),
        lua_string(&command)
    )
}

/// The fallback runs through the compositor's shell, after `finals-replay-clip`.
pub fn validate_fallback(s: &str) -> Result<()> {
    if s.chars().any(char::is_control) {
        bail!("The fallback command must be a single line.");
    }
    if s.len() > 500 {
        bail!("The fallback command is too long.");
    }
    Ok(())
}

// ------------------------------------------------------------------ keys

/// Hyprland's name for a `KeyboardEvent.code` (layout-independent), or `None`
/// for keys that can't be a hotkey. Letters and digits are `bare` keys that
/// need a modifier.
fn key_name(code: &str) -> Option<(String, bool)> {
    if let Some(n) = code.strip_prefix('F').and_then(|n| n.parse::<u32>().ok()) {
        return (1..=24).contains(&n).then(|| (format!("F{n}"), false));
    }
    if let Some(l) = code.strip_prefix("Key").filter(|l| l.len() == 1 && l.as_bytes()[0].is_ascii_uppercase()) {
        return Some((l.to_string(), true));
    }
    if let Some(d) = code.strip_prefix("Digit").filter(|d| d.len() == 1 && d.as_bytes()[0].is_ascii_digit()) {
        return Some((d.to_string(), true));
    }
    let name = match code {
        "Space" => "SPACE",
        "Enter" => "RETURN",
        "Tab" => "TAB",
        "Backspace" => "BACKSPACE",
        "Delete" => "DELETE",
        "Insert" => "INSERT",
        "Home" => "HOME",
        "End" => "END",
        "PageUp" => "Prior",
        "PageDown" => "Next",
        "ArrowUp" => "UP",
        "ArrowDown" => "DOWN",
        "ArrowLeft" => "LEFT",
        "ArrowRight" => "RIGHT",
        "PrintScreen" => "PRINT",
        "Pause" => "PAUSE",
        "ScrollLock" => "Scroll_Lock",
        "Backquote" => "grave",
        "Minus" => "minus",
        "Equal" => "equal",
        "BracketLeft" => "bracketleft",
        "BracketRight" => "bracketright",
        "Backslash" => "backslash",
        "Semicolon" => "semicolon",
        "Quote" => "apostrophe",
        "Comma" => "comma",
        "Period" => "period",
        "Slash" => "slash",
        _ => return None,
    };
    Some((name.to_string(), false))
}

/// The reverse, for validating a stored key: its modifier mask and name.
fn parse_key(key: &str) -> Result<(u64, String)> {
    let parts: Vec<&str> = key.split('+').map(str::trim).collect();
    let (name, mods) = parts.split_last().ok_or_else(|| anyhow!("empty key"))?;
    let mut mask = 0;
    for m in mods {
        mask |= match m.to_ascii_uppercase().as_str() {
            "SUPER" => MOD_SUPER,
            "SHIFT" => MOD_SHIFT,
            "CTRL" => MOD_CTRL,
            "ALT" => MOD_ALT,
            other => bail!("unknown modifier {other:?}"),
        };
    }
    let known = (1..=24).map(|n| format!("F{n}")).chain(('A'..='Z').map(String::from)).chain(('0'..='9').map(String::from));
    let named = ["SPACE", "RETURN", "TAB", "BACKSPACE", "DELETE", "INSERT", "HOME", "END", "Prior", "Next", "UP", "DOWN", "LEFT", "RIGHT", "PRINT", "PAUSE", "Scroll_Lock", "grave", "minus", "equal", "bracketleft", "bracketright", "backslash", "semicolon", "apostrophe", "comma", "period", "slash"];
    let canonical = known.chain(named.iter().map(|s| s.to_string())).find(|k| k.eq_ignore_ascii_case(name)).ok_or_else(|| anyhow!("unsupported key {name:?}"))?;
    let bare = canonical.len() == 1;
    if bare && mask == 0 {
        bail!("A letter or digit needs a modifier (Super, Ctrl, Alt or Shift), or typing would break.");
    }
    Ok((mask, canonical))
}

/// The key in the form written to the Lua file (`SUPER + SHIFT + R`), checked.
pub fn normalize_key(key: &str) -> Result<String> {
    let (mask, name) = parse_key(key)?;
    Ok(format_key(mask, &name))
}

fn format_key(mask: u64, name: &str) -> String {
    let mut parts = Vec::new();
    for (bit, n) in [(MOD_SUPER, "SUPER"), (MOD_SHIFT, "SHIFT"), (MOD_CTRL, "CTRL"), (MOD_ALT, "ALT")] {
        if mask & bit != 0 {
            parts.push(n);
        }
    }
    parts.push(name);
    parts.join(" + ")
}

/// A key press (`KeyboardEvent.code` and its modifiers) as a Hyprland key.
/// `Err` is a message for the user; modifier-only presses are `Ok(None)`
/// (the caller keeps waiting for the real key).
pub fn key_from_event(code: &str, sup: bool, shift: bool, ctrl: bool, alt: bool) -> Result<Option<String>> {
    if ["Shift", "Control", "Alt", "Meta", "OS", "AltGraph", "CapsLock"].iter().any(|m| code.starts_with(m)) {
        return Ok(None);
    }
    let (name, bare) = key_name(code).ok_or_else(|| anyhow!("That key can't be used as a hotkey."))?;
    let mask = [(sup, MOD_SUPER), (shift, MOD_SHIFT), (ctrl, MOD_CTRL), (alt, MOD_ALT)].iter().filter(|(on, _)| *on).fold(0, |m, (_, b)| m | b);
    if bare && mask == 0 {
        bail!("A letter or digit needs a modifier (Super, Ctrl, Alt or Shift), or typing would break.");
    }
    Ok(Some(format_key(mask, &name)))
}

// ------------------------------------------------------------------ conflicts

/// Another binding on the same key and modifiers in `hyprctl binds -j`, as a
/// description to show. Our own bind (by description) isn't a conflict, nor
/// are mouse binds or binds in other submaps.
pub fn find_conflict(binds_json: &str, key: &str) -> Result<Option<String>> {
    let (mask, name) = parse_key(key)?;
    let binds: serde_json::Value = serde_json::from_str(binds_json).context("unreadable hyprctl output")?;
    for b in binds.as_array().map(Vec::as_slice).unwrap_or_default() {
        let same = b["modmask"].as_u64() == Some(mask) && b["key"].as_str().is_some_and(|k| k.eq_ignore_ascii_case(&name));
        let ordinary = b["mouse"] != true && b["submap"].as_str().unwrap_or("").is_empty();
        let description = b["description"].as_str().unwrap_or("");
        if same && ordinary && description != BIND_DESCRIPTION {
            let what = if !description.is_empty() { description.to_string() } else { b["dispatcher"].as_str().unwrap_or("another action").to_string() };
            return Ok(Some(what));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn events_map_to_hyprland_keys() {
        let k = |c, s, sh, ct, a| key_from_event(c, s, sh, ct, a).unwrap();
        assert_eq!(k("F8", false, false, false, false).as_deref(), Some("F8"));
        assert_eq!(k("F24", false, false, false, false).as_deref(), Some("F24"));
        assert_eq!(k("KeyR", true, true, false, false).as_deref(), Some("SUPER + SHIFT + R"));
        assert_eq!(k("Digit5", false, false, true, true).as_deref(), Some("CTRL + ALT + 5"));
        assert_eq!(k("Backquote", false, false, true, false).as_deref(), Some("CTRL + grave"));
        assert_eq!(k("PageUp", false, false, false, false).as_deref(), Some("Prior"));
        assert_eq!(k("Enter", false, false, false, true).as_deref(), Some("ALT + RETURN"));
        // Only a modifier: keep waiting.
        for m in ["ShiftLeft", "ControlRight", "AltLeft", "MetaLeft", "OSLeft"] {
            assert_eq!(key_from_event(m, false, true, false, false).unwrap(), None, "{m}");
        }
        // Refused: bare letters and digits, unknown codes, F25.
        assert!(key_from_event("KeyA", false, false, false, false).is_err());
        assert!(key_from_event("Digit1", false, false, false, false).is_err());
        assert!(key_from_event("Numpad1", false, false, false, false).is_err());
        assert!(key_from_event("F25", false, false, false, false).is_err());
        assert!(key_from_event("KeyA", false, true, false, false).is_ok(), "Shift alone counts as a modifier for the app's check");
    }

    #[test]
    fn stored_keys_are_checked_and_normalized() {
        assert_eq!(normalize_key("f8").unwrap(), "F8");
        assert_eq!(normalize_key("shift+super + r").unwrap(), "SUPER + SHIFT + R");
        assert!(normalize_key("R").is_err());
        assert!(normalize_key("HYPER + F8").is_err());
        assert!(normalize_key("F8\"); os.execute(\"x").is_err());
        assert!(normalize_key("").is_err());
    }

    #[test]
    fn lua_strings_are_escaped() {
        assert_eq!(lua_string(r#"say "hi" \ done"#), r#""say \"hi\" \\ done""#);
        assert_eq!(lua_string("a\nb"), "\"a\\nb\"");
        assert_eq!(lua_string("plain"), "\"plain\"");
        assert!(validate_fallback("a\nb").is_err());
        assert!(validate_fallback(&"x".repeat(501)).is_err());
        assert!(validate_fallback("~/.local/bin/clip-save --fast").is_ok());
    }

    #[test]
    fn bind_file_content() {
        let lua = render_lua("F8", "");
        assert_eq!(
            lua,
            "-- Managed by Finals Replay. This file is regenerated from the app's Settings;\n-- edits are overwritten. Delete it (and its loader line in hyprland.lua) to remove the bind.\no.bind(\"F8\", \"Finals Replay: clip\", \"finals-replay-clip\")\n"
        );
        let lua = render_lua("SUPER + SHIFT + R", r#"notify-send "no match" \o/"#);
        assert!(lua.ends_with("o.bind(\"SUPER + SHIFT + R\", \"Finals Replay: clip\", \"finals-replay-clip notify-send \\\"no match\\\" \\\\o/\")\n"), "{lua}");
    }

    #[test]
    fn loader_detection_ignores_comments() {
        assert!(!has_loader("require(\"hypr.monitors\")\n-- finals-replay.lua is handy\n"));
        assert!(has_loader(&format!("x = 1\n{}\n", loader_line())));
        assert!(!has_loader(""));
    }

    #[test]
    fn conflicts_come_from_binds_json() {
        let json = r#"[
          {"modmask":0,"key":"F8","description":"Save game clip","mouse":false,"submap":"","dispatcher":"HL.Dispatcher(exec_cmd)","arg":"366"},
          {"modmask":0,"key":"F9","description":"Finals Replay: clip","mouse":false,"submap":"","dispatcher":"HL.Dispatcher(exec_cmd)","arg":"1"},
          {"modmask":65,"key":"R","description":"","mouse":false,"submap":"","dispatcher":"HL.Dispatcher(exec_cmd)","arg":"2"},
          {"modmask":64,"key":"mouse:272","description":"Move","mouse":true,"submap":"","dispatcher":"x","arg":""},
          {"modmask":0,"key":"F10","description":"In a submap","mouse":false,"submap":"resize","dispatcher":"x","arg":""}
        ]"#;
        assert_eq!(find_conflict(json, "F8").unwrap().as_deref(), Some("Save game clip"));
        assert_eq!(find_conflict(json, "F9").unwrap(), None, "our own bind");
        assert_eq!(find_conflict(json, "SUPER + SHIFT + R").unwrap().as_deref(), Some("HL.Dispatcher(exec_cmd)"));
        assert_eq!(find_conflict(json, "SHIFT + R").unwrap(), None, "other modifiers");
        assert_eq!(find_conflict(json, "F10").unwrap(), None);
        assert_eq!(find_conflict("[]", "F8").unwrap(), None);
        assert!(find_conflict("nope", "F8").is_err());
    }

    /// A fake `hyprctl`: records calls; `configerrors` answers from a queue.
    struct Fake {
        calls: Mutex<Vec<String>>,
        errors: Mutex<Vec<&'static str>>,
    }

    impl Ctl for std::sync::Arc<Fake> {
        fn run(&self, args: &[&str]) -> Result<String> {
            self.calls.lock().unwrap().push(args.join(" "));
            if args == ["configerrors"] {
                let mut q = self.errors.lock().unwrap();
                return Ok(if q.len() > 1 { q.remove(0) } else { q.first().copied().unwrap_or("") }.to_string());
            }
            Ok(String::new())
        }
    }

    /// A fresh folder standing in for ~/.config/hypr, removed when dropped.
    struct TempDir(PathBuf);

    impl TempDir {
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn setup(errors: Vec<&'static str>, config: Option<&str>) -> (TempDir, Hypr, std::sync::Arc<Fake>) {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = TempDir(std::env::temp_dir().join(format!("frl-hotkey-{}-{n}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        std::fs::create_dir_all(&dir.0).unwrap();
        if let Some(c) = config {
            std::fs::write(dir.path().join("hyprland.lua"), c).unwrap();
        }
        let fake = std::sync::Arc::new(Fake { calls: Mutex::new(vec![]), errors: Mutex::new(errors) });
        let hypr = Hypr { dir: dir.path().to_path_buf(), ctl: Box::new(fake.clone()) };
        (dir, hypr, fake)
    }

    #[test]
    fn setup_appends_the_loader_once_with_a_backup() {
        let (dir, hypr, fake) = setup(vec![""], Some("require(\"hypr.monitors\")"));
        assert!(!hypr.status(true).loader);
        hypr.apply("F8", "clip-save", true, 1700000000).unwrap();
        let config = std::fs::read_to_string(dir.path().join("hyprland.lua")).unwrap();
        assert_eq!(config, format!("require(\"hypr.monitors\")\n\n{LOADER_COMMENT}\n{}\n", loader_line()));
        assert_eq!(std::fs::read_to_string(dir.path().join("hyprland.lua.bak.1700000000")).unwrap(), "require(\"hypr.monitors\")");
        assert!(std::fs::read_to_string(dir.path().join(LUA_FILE)).unwrap().contains("finals-replay-clip clip-save"));
        assert!(!dir.path().join("finals-replay.lua.tmp").exists());
        assert!(hypr.status(true).loader);
        assert!(fake.calls.lock().unwrap().contains(&"reload".to_string()));
        // Changing the key later leaves hyprland.lua alone.
        hypr.apply("SUPER + F8", "", false, 1700000001).unwrap();
        assert_eq!(std::fs::read_to_string(dir.path().join("hyprland.lua")).unwrap(), config);
        assert!(!dir.path().join("hyprland.lua.bak.1700000001").exists());
        assert!(std::fs::read_to_string(dir.path().join(LUA_FILE)).unwrap().contains("\"SUPER + F8\""));
    }

    #[test]
    fn apply_needs_the_loader_or_permission_to_add_it() {
        let (dir, hypr, _) = setup(vec![""], Some("x = 1\n"));
        assert!(hypr.apply("F8", "", false, 1).is_err());
        assert!(!dir.path().join(LUA_FILE).exists());
        let (_dir, hypr, _) = setup(vec![""], None);
        assert!(hypr.apply("F8", "", true, 1).is_err(), "no hyprland.lua");
        assert!(!hypr.status(true).lua_config);
    }

    #[test]
    fn new_config_errors_roll_everything_back() {
        // Before: one old error. After the reload: the old one plus a new one.
        let (dir, hypr, fake) = setup(vec!["old problem", "old problem\nbad bind at line 3"], Some("x = 1\n"));
        let err = hypr.apply("F8", "", true, 5).unwrap_err().to_string();
        assert_eq!(err, "bad bind at line 3");
        assert_eq!(std::fs::read_to_string(dir.path().join("hyprland.lua")).unwrap(), "x = 1\n");
        assert!(!dir.path().join(LUA_FILE).exists(), "no file existed before");
        assert_eq!(fake.calls.lock().unwrap().iter().filter(|c| *c == "reload").count(), 2);

        // With a previous bind file, that exact content comes back.
        let (dir, hypr, _) = setup(vec!["", "oops"], Some(&format!("{}\n", loader_line())));
        std::fs::write(dir.path().join(LUA_FILE), "previous").unwrap();
        assert!(hypr.apply("F9", "", false, 6).is_err());
        assert_eq!(std::fs::read_to_string(dir.path().join(LUA_FILE)).unwrap(), "previous");

        // Old errors alone are not new.
        let (_dir, hypr, _) = setup(vec!["old problem"], Some("x = 1\n"));
        hypr.apply("F8", "", true, 7).unwrap();
    }
}

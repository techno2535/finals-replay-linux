//! User settings, persisted as JSON in the app's config folder (`platform::config_dir`).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Quality {
    Low,
    Medium,
    High,
    /// Up to 1440p at 120 fps: big files, and the extra encoding can cost
    /// in-game FPS on a busy machine.
    Max,
}

/// Which games are recorded.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum RecordFilter {
    #[default]
    All,
    Ranked,
    /// The modes in `Settings::record_modes`.
    Custom,
}

/// Game modes as the game's playlist menu lists them (named as `detector`
/// stores them: Ranked Cashout is "Ranked").
pub const GAME_MODES: [&str; 11] = ["Ranked", "Cashout", "Cashout (Bots)", "Quick Cash (Bots)", "Quick Cash", "Solo Showdown", "Point Break", "Power Shift", "Team Deathmatch", "Practice Range", "Private Match"];

/// Which capture/encode pipeline records footage.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum CaptureEngine {
    /// Windows.Media.Transcoding (MediaTranscoder fed by a MediaStreamSource).
    Standard,
    /// IMFSinkWriter sharing the capture's D3D11 device, frames stay on the
    /// GPU end to end. Falls back to Standard on any failure.
    #[default]
    Hardware,
}

#[derive(Debug, Clone, Copy)]
pub struct EncodePreset {
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
}

impl Quality {
    pub fn preset(self) -> EncodePreset {
        match self {
            // ~1.1 GB per hour: plenty to read the killfeed and see fights.
            Quality::Low => EncodePreset { height: 720, fps: 30, bitrate: 2_500_000 },
            // ~2.3 GB per hour
            Quality::Medium => EncodePreset { height: 900, fps: 30, bitrate: 5_000_000 },
            // ~4.5 GB per hour
            Quality::High => EncodePreset { height: 1080, fps: 60, bitrate: 10_000_000 },
            // ~18 GB per hour. Never above the game window's own size.
            Quality::Max => EncodePreset { height: 1440, fps: 120, bitrate: 40_000_000 },
        }
    }
    pub fn gb_per_hour(self) -> f32 {
        let p = self.preset();
        (p.bitrate as f32 + 160_000.0) / 8.0 * 3600.0 / 1e9
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// In-game name (Embark ID); the "#1234" suffix is optional.
    pub player_name: String,
    pub quality: Quality,
    pub record_audio: bool,
    /// Mix a microphone into the recording's audio (with `record_audio`).
    pub record_mic: bool,
    /// The microphone's device id; empty for the default device.
    pub mic_device: String,
    /// Its name when chosen, to show while it's unplugged.
    pub mic_device_name: String,
    /// Microphone volume in the recording, in percent (up to 200).
    #[serde(default = "full_volume")]
    pub mic_volume: u32,
    pub recordings_dir: PathBuf,
    /// Footage of the oldest games is deleted beyond this (stats are kept).
    pub storage_cap_gb: f32,
    /// Executable name of the game.
    pub game_process: String,
    /// Save periodic screenshots + OCR logs for tuning detection.
    pub diagnostics: bool,
    pub diagnostics_cap_gb: f32,
    pub chunk_seconds: u32,
    pub close_to_tray: bool,
    /// In Diamond 1, compare your RS with the public leaderboard to show your
    /// Top 500 position (no personal data is sent).
    pub top500: bool,
    /// Jumping to an event (feed, timeline, Prev/Next) starts playback this
    /// many seconds before it.
    pub lead_in_s: f32,
    /// Capture/encode pipeline; applies from the next chunk.
    pub capture_engine: CaptureEngine,
    /// Version of the engine default applied (1: Hardware became the
    /// default; settings saved before it move to Hardware once).
    #[serde(default)]
    pub engine_default: u32,
    /// Which games are recorded (footage and report).
    pub record_filter: RecordFilter,
    /// The modes recorded with `RecordFilter::Custom`.
    pub record_modes: Vec<String>,
    /// Launch hidden in the tray when Windows starts. On for new installs;
    /// settings saved before it existed stay off until chosen.
    #[serde(default)]
    pub start_with_windows: bool,
    /// The first-run setup has been shown (or skipped). Settings saved
    /// before it existed count as set up.
    #[serde(default = "yes")]
    pub setup_done: bool,
    /// Look for a newer release on GitHub now and then.
    #[serde(default = "yes")]
    pub check_updates: bool,
    /// How much footage a clip (`finals-replay --clip`) keeps, counted back
    /// from the key press.
    pub clip_seconds: u32,
    /// The global clip key on Linux (Hyprland's name for it, e.g. "F8" or
    /// "SUPER + SHIFT + R"); see `linux/hotkey.rs`.
    #[serde(default = "default_clip_key")]
    pub clip_key: String,
    /// Command the clip key runs when no match is being recorded; empty for none.
    #[serde(default)]
    pub clip_fallback: String,
    // PORT: the two Discord fields are Linux-port additions (see `discord.rs`).
    /// Discord webhook the report picture is posted to; empty for off. A
    /// secret: never logged (see `discord.rs`).
    #[serde(default)]
    pub discord_webhook: String,
    /// With a webhook set: post each ranked game's picture by itself (true),
    /// or only when asked with the report's button (false).
    #[serde(default = "yes")]
    pub discord_auto: bool,
}

fn default_clip_key() -> String {
    "F8".into()
}

fn yes() -> bool {
    true
}

fn full_volume() -> u32 {
    100
}

impl Settings {
    /// The microphone to mix in, for `audio::spawn`: none unless both audio
    /// and the mic are on; an empty id is the default device.
    pub fn mic_choice(&self) -> Option<crate::audio::MicSetup> {
        (self.record_audio && self.record_mic)
            .then(|| crate::audio::MicSetup { device: self.mic_device.clone(), volume: self.mic_volume })
    }

    /// Whether a game of this mode is recorded. An unknown mode is (the mode
    /// is often only read partway through; footage is kept until then).
    /// Private matches (scrims) go by "Private Match" whatever their ruleset,
    /// and are never ranked.
    pub fn wants_mode(&self, mode: Option<&str>, private: bool) -> bool {
        if private {
            return match self.record_filter {
                RecordFilter::All => true,
                RecordFilter::Ranked => false,
                RecordFilter::Custom => self.record_modes.iter().any(|m| m.eq_ignore_ascii_case(crate::session::PRIVATE_MATCH)),
            };
        }
        let Some(mode) = mode else { return true };
        let ranked = mode.to_ascii_lowercase().contains("rank");
        match self.record_filter {
            RecordFilter::All => true,
            RecordFilter::Ranked => ranked,
            RecordFilter::Custom => self.record_modes.iter().any(|m| m.eq_ignore_ascii_case(mode) || (ranked && m.eq_ignore_ascii_case("Ranked"))),
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        let videos = crate::platform::videos_dir();
        Self {
            player_name: String::new(),
            quality: Quality::Low,
            record_audio: true,
            record_mic: false,
            mic_device: String::new(),
            mic_device_name: String::new(),
            mic_volume: 100,
            recordings_dir: videos.join("Finals Replay"),
            storage_cap_gb: 40.0,
            game_process: DEFAULT_GAME_PROCESS.into(),
            diagnostics: true,
            diagnostics_cap_gb: 3.0,
            chunk_seconds: 120,
            close_to_tray: true,
            top500: true,
            lead_in_s: 5.0,
            capture_engine: CaptureEngine::Hardware,
            engine_default: ENGINE_DEFAULT,
            record_filter: RecordFilter::All,
            record_modes: vec!["Ranked".into(), "Cashout".into()],
            start_with_windows: true,
            setup_done: false,
            check_updates: true,
            clip_seconds: DEFAULT_CLIP_SECONDS,
            clip_key: default_clip_key(),
            clip_fallback: String::new(),
            discord_webhook: String::new(),
            discord_auto: true,
        }
    }
}

/// `Settings::clip_seconds` default and limits.
pub const DEFAULT_CLIP_SECONDS: u32 = 30;
pub const CLIP_SECONDS_RANGE: (u32, u32) = (10, 120);

/// See `Settings::engine_default`.
pub const ENGINE_DEFAULT: u32 = 1;

/// THE FINALS runs as Discovery-d.exe (allow variants).
pub const DEFAULT_GAME_PROCESS: &str = "Discovery*.exe";

pub fn config_dir() -> PathBuf {
    crate::platform::config_dir()
}

impl Settings {
    pub fn path() -> PathBuf {
        config_dir().join("settings.json")
    }

    pub fn load() -> Self {
        Self::load_from(&Self::path())
    }

    pub fn load_from(p: &Path) -> Self {
        std::fs::read_to_string(p)
            .ok()
            .and_then(|s| serde_json::from_str::<Settings>(&s).ok())
            .map(|s| s.sanitized())
            .unwrap_or_default()
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let p = Self::path();
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d)?;
        }
        crate::store::write_atomic(&p, serde_json::to_string_pretty(self)?.as_bytes())?;
        Ok(())
    }

    pub fn sanitized(mut self) -> Self {
        self.storage_cap_gb = self.storage_cap_gb.clamp(2.0, 10_000.0);
        self.diagnostics_cap_gb = self.diagnostics_cap_gb.clamp(0.2, 100.0);
        self.chunk_seconds = self.chunk_seconds.clamp(30, 600);
        self.clip_seconds = self.clip_seconds.clamp(CLIP_SECONDS_RANGE.0, CLIP_SECONDS_RANGE.1);
        self.mic_volume = self.mic_volume.min(crate::audio_mix::MAX_MIC_VOLUME);
        // World Tour is now called Cashout.
        for m in &mut self.record_modes {
            if m.eq_ignore_ascii_case("World Tour") {
                *m = "Cashout".into();
            }
        }
        let mut seen = std::collections::HashSet::new();
        self.record_modes.retain(|m| seen.insert(m.to_ascii_lowercase()));
        if self.engine_default < ENGINE_DEFAULT {
            self.capture_engine = CaptureEngine::Hardware;
            self.engine_default = ENGINE_DEFAULT;
        }
        self.discord_webhook = self.discord_webhook.trim().to_string();
        self.lead_in_s = if self.lead_in_s.is_finite() { self.lead_in_s.clamp(0.0, 30.0) } else { 5.0 };
        // v0.1 defaulted to "Discovery.exe", but the game runs as Discovery-d.exe.
        if self.game_process.trim().is_empty() || self.game_process.trim().eq_ignore_ascii_case("Discovery.exe") {
            self.game_process = DEFAULT_GAME_PROCESS.into();
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Max stays within H.264 level 5.2 (1440p120 is 1.73M macroblocks/s of
    /// its 2.07M; the encoder picks the level) and the per-hour estimate
    /// matches the UI's.
    #[test]
    fn max_quality_preset() {
        let p = Quality::Max.preset();
        assert_eq!((p.height, p.fps), (1440, 120));
        let mbs = (2560 / 16) * (1440 / 16) * p.fps;
        assert!(mbs <= 2_073_600);
        assert!((Quality::Max.gb_per_hour() - 18.1).abs() < 0.1);
        let q: Quality = serde_json::from_str("\"max\"").unwrap();
        assert_eq!(q, Quality::Max);
    }

    /// Clips keep 30 s by default, settings saved before they existed get that,
    /// and the setting stays within what the UI offers.
    #[test]
    fn clip_length_defaults_and_is_limited() {
        assert_eq!(Settings::default().clip_seconds, 30);
        let old: Settings = serde_json::from_str(r#"{"player_name":"X"}"#).unwrap();
        assert_eq!(old.clip_seconds, 30);
        for (set, got) in [(0, 10), (9, 10), (45, 45), (500, 120)] {
            let s = Settings { clip_seconds: set, ..Settings::default() }.sanitized();
            assert_eq!(s.clip_seconds, got);
        }
    }

    /// The clip key is F8 with no fallback, also for settings saved before it.
    #[test]
    fn clip_key_defaults() {
        let d = Settings::default();
        assert_eq!((d.clip_key.as_str(), d.clip_fallback.as_str()), ("F8", ""));
        let old: Settings = serde_json::from_str(r#"{"player_name":"X"}"#).unwrap();
        assert_eq!((old.clip_key.as_str(), old.clip_fallback.as_str()), ("F8", ""));
    }

    /// A new install shows setup and starts with Windows; settings saved
    /// before either existed skip setup and don't opt in to autostart.
    #[test]
    fn first_run_and_autostart_defaults() {
        let fresh = Settings::default();
        assert!(!fresh.setup_done);
        assert!(fresh.start_with_windows);
        let old: Settings = serde_json::from_str(r#"{"player_name":"X","quality":"low"}"#).unwrap();
        assert!(old.setup_done);
        assert!(!old.start_with_windows);
        let round: Settings = serde_json::from_str(&serde_json::to_string(&fresh).unwrap()).unwrap();
        assert!(!round.setup_done && round.start_with_windows);
        assert!(fresh.check_updates && old.check_updates);
    }

    /// Hardware is the default; settings saved while Standard was move to
    /// it once, and a later choice of Standard stays.
    #[test]
    fn hardware_is_the_default_engine() {
        assert_eq!(Settings::default().capture_engine, CaptureEngine::Hardware);
        let old: Settings = serde_json::from_str(r#"{"capture_engine":"standard"}"#).unwrap();
        assert_eq!(old.sanitized().capture_engine, CaptureEngine::Hardware);
        let chosen: Settings = serde_json::from_str(r#"{"capture_engine":"standard","engine_default":1}"#).unwrap();
        assert_eq!(chosen.sanitized().capture_engine, CaptureEngine::Standard);
    }

    /// The mic is off by default (and for settings saved before it), and
    /// only records along with system audio.
    #[test]
    fn mic_follows_audio() {
        let mut s = Settings::default();
        assert!(!s.record_mic && s.mic_choice().is_none());
        let old: Settings = serde_json::from_str(r#"{"record_audio":true}"#).unwrap();
        assert!(!old.record_mic && old.mic_device.is_empty() && old.mic_volume == 100);
        s.record_mic = true;
        let dev = |s: &Settings| s.mic_choice().map(|m| m.device);
        assert_eq!(dev(&s).as_deref(), Some(""));
        s.mic_device = "{0.0.1.00000000}.{abc}".into();
        assert_eq!(dev(&s).as_deref(), Some("{0.0.1.00000000}.{abc}"));
        s.mic_volume = 500;
        let s2 = s.clone().sanitized();
        assert_eq!(s2.mic_choice().map(|m| m.volume), Some(200), "volume capped");
        s.record_audio = false;
        assert!(s.mic_choice().is_none());
    }

    #[test]
    fn record_filter_picks_modes() {
        let mut s = Settings::default();
        assert!(s.wants_mode(Some("Quick Cash"), false) && s.wants_mode(None, false) && s.wants_mode(Some("Ranked"), true));
        s.record_filter = RecordFilter::Ranked;
        assert!(s.wants_mode(Some("Ranked"), false) && !s.wants_mode(Some("Quick Cash"), false));
        assert!(s.wants_mode(None, false), "unknown mode: keep recording until it's read");
        assert!(!s.wants_mode(Some("Ranked"), true), "a scrim on the ranked ruleset isn't ranked");
        s.record_filter = RecordFilter::Custom;
        s.record_modes = vec!["Quick Cash".into()];
        assert!(s.wants_mode(Some("Quick Cash"), false) && !s.wants_mode(Some("Ranked"), false) && !s.wants_mode(Some("Bank It"), false));
        assert!(!s.wants_mode(Some("Quick Cash"), true), "private matches go by Private Match");
        s.record_modes = vec!["Private Match".into()];
        assert!(s.wants_mode(Some("Ranked"), true) && s.wants_mode(None, true) && !s.wants_mode(Some("Ranked"), false));
    }

    /// Settings saved when Cashout was World Tour pick Cashout.
    #[test]
    fn world_tour_is_cashout() {
        let s = Settings { record_modes: vec!["World Tour".into(), "Cashout".into(), "Ranked".into()], ..Settings::default() }.sanitized();
        assert_eq!(s.record_modes, vec!["Cashout", "Ranked"]);
        assert!(crate::settings::GAME_MODES.contains(&"Cashout") && !crate::settings::GAME_MODES.contains(&"World Tour"));
    }

    /// Settings saved before the Discord options existed load with them off
    /// (no webhook) and automatic posting chosen.
    #[test]
    fn old_settings_load_without_discord() {
        let s: Settings = serde_json::from_str(r#"{"player_name":"x"}"#).unwrap();
        assert!(s.discord_webhook.is_empty() && s.discord_auto);
        let s: Settings = serde_json::from_str(r#"{"discord_webhook":"  https://discord.com/api/webhooks/1/x ","discord_auto":false}"#).unwrap();
        let s = s.sanitized();
        assert_eq!(s.discord_webhook, "https://discord.com/api/webhooks/1/x");
        assert!(!s.discord_auto);
    }
}

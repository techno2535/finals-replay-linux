//! Screen layout: where THE FINALS draws its menus and HUD on a frame of any
//! size, aspect ratio and HUD scale.
//!
//! Everything the app reads is tuned on 16:9 frames at 1080p. The game lays
//! out two layers differently:
//!   * menus (scoreboard, results, death and end screens) sit in a centred
//!     box of the "UI aspect ratio" setting (16:9 by default), scaled to fit;
//!   * the HUD (killfeed, match clock, popups, chat) sits in a box of the
//!     "HUD aspect ratio" setting (Fill by default: the whole screen), each
//!     element pinned to its own corner or edge and sized by "HUD scale".
//! A rect in the 16:9 reference layout maps onto any frame through these
//! boxes, so frames are read as if they were the reference.
//!
//! The settings are read from the game's own save (`EmbarkOptionSaveGame.sav`).
//! A game rendered at another aspect than the frame (stretched 4:3) is read
//! from `GameUserSettings.ini`.

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// The reference layout's aspect ratio.
pub const REF_ASPECT: f32 = 16.0 / 9.0;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HudLayout {
    /// Menu box aspect; None = the whole screen.
    #[serde(default = "ref_aspect")]
    pub ui_aspect: Option<f32>,
    /// HUD box aspect; None = the whole screen.
    #[serde(default)]
    pub hud_aspect: Option<f32>,
    /// HUD element size (1.0 = the game's default).
    #[serde(default = "one")]
    pub hud_scale: f32,
    /// The aspect the game renders at, when the frame is stretched from it.
    #[serde(default)]
    pub render_aspect: Option<f32>,
}
fn ref_aspect() -> Option<f32> {
    Some(REF_ASPECT)
}
fn one() -> f32 {
    1.0
}

impl Default for HudLayout {
    fn default() -> Self {
        Self { ui_aspect: Some(REF_ASPECT), hud_aspect: None, hud_scale: 1.0, render_aspect: None }
    }
}

/// A box in screen units (screen height = 1, width = aspect).
#[derive(Debug, Clone, Copy)]
struct Bx {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

/// The layout worked out for one frame shape.
#[derive(Debug, Clone, Copy)]
pub struct Geometry {
    /// Screen aspect the game lays out for.
    aspect: f32,
    ui: Bx,
    hud: Bx,
    hud_scale: f32,
}

fn fit(aspect: f32, want: Option<f32>) -> Bx {
    let a = want.filter(|a| *a > 0.1).unwrap_or(aspect);
    let (w, h) = if a >= aspect { (aspect, aspect / a) } else { (a, 1.0) };
    Bx { x: (aspect - w) / 2.0, y: (1.0 - h) / 2.0, w, h }
}

impl Geometry {
    pub fn new(layout: &HudLayout, width: u32, height: u32) -> Self {
        let frame = width.max(1) as f32 / height.max(1) as f32;
        let aspect = layout.render_aspect.filter(|a| *a > 0.1).unwrap_or(frame);
        Self { aspect, ui: fit(aspect, layout.ui_aspect), hud: fit(aspect, layout.hud_aspect), hud_scale: layout.hud_scale.clamp(0.3, 3.0) }
    }

    /// Height of the reference layout (1.0) inside a box, in screen units:
    /// the 16:9 reference fitted into it.
    fn unit(b: &Bx) -> f32 {
        b.h.min(b.w / REF_ASPECT)
    }

    /// Map a reference point (fractions of the 16:9 layout) to frame
    /// fractions. `anchor` = None: a menu, centred in the menu box. Some:
    /// a HUD element pinned at that point of the HUD box (0..1 each way).
    pub fn point(&self, p: [f32; 2], anchor: Option<[f32; 2]>) -> [f32; 2] {
        let (b, a, s) = match anchor {
            None => (&self.ui, [0.5, 0.5], 1.0),
            Some(a) => (&self.hud, a, self.hud_scale),
        };
        let u = Self::unit(b) * s;
        let x = b.x + a[0] * b.w + (p[0] - a[0]) * REF_ASPECT * u;
        let y = b.y + a[1] * b.h + (p[1] - a[1]) * u;
        [x / self.aspect, y]
    }

    /// The reference point a frame point shows (inverse of `point`).
    pub fn unpoint(&self, f: [f32; 2], anchor: Option<[f32; 2]>) -> [f32; 2] {
        let (b, a, s) = match anchor {
            None => (&self.ui, [0.5, 0.5], 1.0),
            Some(a) => (&self.hud, a, self.hud_scale),
        };
        let u = Self::unit(b) * s;
        [a[0] + (f[0] * self.aspect - b.x - a[0] * b.w) / (REF_ASPECT * u), a[1] + (f[1] - b.y - a[1] * b.h) / u]
    }

    /// Map a reference rect [x, y, w, h] to frame fractions.
    pub fn rect(&self, r: [f32; 4], anchor: Option<[f32; 2]>) -> [f32; 4] {
        let a = self.point([r[0], r[1]], anchor);
        let b = self.point([r[0] + r[2], r[1] + r[3]], anchor);
        [a[0], a[1], b[0] - a[0], b[1] - a[1]]
    }

    /// Whether this frame is the reference layout already (any 16:9 frame at
    /// the default HUD scale): menus and the HUD both map 1:1.
    pub fn is_reference(&self) -> bool {
        self.hud_matches_ui() && (self.ui.w - self.aspect).abs() < 1e-3 && (self.ui.h - 1.0).abs() < 1e-3
    }

    /// Whether HUD elements land where the menu mapping puts them.
    pub fn hud_matches_ui(&self) -> bool {
        (self.hud_scale - 1.0).abs() < 1e-3 && (self.hud.w - self.ui.w).abs() < 1e-3 && (self.hud.h - self.ui.h).abs() < 1e-3 && (Self::unit(&self.ui) - Self::unit(&self.hud)).abs() < 1e-4
    }
}

// ---- the game's settings ----

fn discovery_dir() -> Option<PathBuf> {
    crate::platform::game_local_data_dir().map(|p| p.join("Discovery").join("Saved"))
}

/// Option values from the game's save: `<key>\0` then `<value>\0`, each as a
/// length-prefixed string.
fn save_value<'a>(data: &'a [u8], key: &str) -> Option<&'a str> {
    let needle = format!("{key}\0");
    let at = data.windows(needle.len()).position(|w| w == needle.as_bytes())? + needle.len();
    let len = u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?) as usize;
    if len == 0 {
        return Some("");
    }
    let s = data.get(at + 4..at + 4 + len)?;
    std::str::from_utf8(s.strip_suffix(&[0]).unwrap_or(s)).ok()
}

/// "EHudAspectRatio::AR_21_9" -> Some(Some(21/9)); "...::Fill" -> Some(None).
fn aspect_value(v: &str) -> Option<Option<f32>> {
    let tail = v.rsplit("::").next()?;
    if tail.eq_ignore_ascii_case("fill") || tail.eq_ignore_ascii_case("native") {
        return Some(None);
    }
    let mut n = tail.trim_start_matches(|c: char| !c.is_ascii_digit()).split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty());
    let (a, b): (f32, f32) = (n.next()?.parse().ok()?, n.next()?.parse().ok()?);
    (a > 0.0 && b > 0.0).then_some(Some(a / b))
}

/// HUD scale as saved: a factor ("0.9") or a percentage ("90.0"); empty is
/// the default.
fn scale_value(v: &str) -> Option<f32> {
    let x: f32 = v.trim().parse().ok()?;
    let x = if x > 3.0 { x / 100.0 } else { x };
    (0.3..=3.0).contains(&x).then_some(x)
}

/// The layout from the game's saved options (missing ones keep defaults).
pub fn parse_save(data: &[u8]) -> HudLayout {
    let mut l = HudLayout::default();
    if let Some(a) = save_value(data, "GameplayOption.Display.UIAspectRatio").and_then(aspect_value) {
        l.ui_aspect = a;
    }
    if let Some(a) = save_value(data, "GameplayOption.Display.HudAspectRatio").and_then(aspect_value) {
        l.hud_aspect = a;
    }
    if let Some(s) = save_value(data, "GameplayOption.Display.HudScale").and_then(scale_value) {
        l.hud_scale = s;
    }
    l
}

/// The render aspect from GameUserSettings.ini, in exclusive fullscreen only
/// (the one mode where the game's resolution can be stretched to the screen).
pub fn parse_ini_render_aspect(ini: &str) -> Option<f32> {
    let get = |k: &str| ini.lines().find_map(|l| l.trim().strip_prefix(k)?.strip_prefix('=')?.trim().parse::<f32>().ok());
    if get("FullscreenMode")? != 0.0 {
        return None;
    }
    let (w, h) = (get("ResolutionSizeX")?, get("ResolutionSizeY")?);
    (w > 0.0 && h > 0.0).then_some(w / h)
}

fn read_layout() -> HudLayout {
    let Some(dir) = discovery_dir() else { return HudLayout::default() };
    let mut l = std::fs::read(dir.join("SaveGames").join("EmbarkOptionSaveGame.sav")).map(|d| parse_save(&d)).unwrap_or_default();
    l.render_aspect = std::fs::read_to_string(dir.join("Config").join("WindowsClient").join("GameUserSettings.ini")).ok().and_then(|s| parse_ini_render_aspect(&s));
    l
}

static CURRENT: Mutex<Option<(Instant, HudLayout)>> = Mutex::new(None);

/// The game's current layout (re-read at most every 20 s).
pub fn current() -> HudLayout {
    let mut g = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, l)) = *g {
        if at.elapsed() < Duration::from_secs(20) {
            return l;
        }
    }
    let l = read_layout();
    *g = Some((Instant::now(), l));
    l
}

/// A stretched render only shows as such when the frame's aspect differs.
pub fn for_frame(mut l: HudLayout, width: u32, height: u32) -> HudLayout {
    let frame = width.max(1) as f32 / height.max(1) as f32;
    if l.render_aspect.is_some_and(|a| (a - frame).abs() / frame < 0.02) {
        l.render_aspect = None;
    }
    l
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: [f32; 4], b: [f32; 4]) -> bool {
        a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-3)
    }

    #[test]
    fn any_16_9_frame_is_the_reference() {
        for (w, h) in [(1920, 1080), (2560, 1440), (3840, 2160), (1280, 720)] {
            let g = Geometry::new(&HudLayout::default(), w, h);
            assert!(g.is_reference());
            assert!(close(g.rect([0.62, 0.014, 0.38, 0.156], Some([1.0, 0.0])), [0.62, 0.014, 0.38, 0.156]));
        }
    }

    #[test]
    fn ultrawide_menus_centre_and_the_hud_fills() {
        // 21:9 (3440x1440): menus in a centred 16:9 box, the killfeed at the
        // right edge, the clock centred at the top, chat at the left.
        let g = Geometry::new(&HudLayout::default(), 3440, 1440);
        let a = 3440.0 / 1440.0;
        let side = (a - REF_ASPECT) / 2.0 / a;
        assert!(close(g.rect([0.0, 0.0, 1.0, 1.0], None), [side, 0.0, REF_ASPECT / a, 1.0]));
        let kf = g.rect([0.62, 0.014, 0.38, 0.156], Some([1.0, 0.0]));
        assert!((kf[0] + kf[2] - 1.0).abs() < 1e-3 && (kf[2] - 0.38 * REF_ASPECT / a).abs() < 1e-3);
        let top = g.rect([0.3, 0.0, 0.4, 0.11], Some([0.5, 0.0]));
        assert!((top[0] + top[2] / 2.0 - 0.5).abs() < 1e-3);
        let chat = g.rect([0.0, 0.55, 0.36, 0.33], Some([0.0, 1.0]));
        assert!(chat[0].abs() < 1e-3 && (chat[1] - 0.55).abs() < 1e-3);
        assert!(!g.hud_matches_ui());
        // The HUD boxed to 16:9 too: one mapping for both.
        let boxed = Geometry::new(&HudLayout { hud_aspect: Some(REF_ASPECT), ..Default::default() }, 3440, 1440);
        assert!(boxed.hud_matches_ui() && !boxed.is_reference());
    }

    #[test]
    fn sixteen_ten_letterboxes_menus_and_spreads_the_hud() {
        let g = Geometry::new(&HudLayout::default(), 1920, 1200);
        // Menu: full width, 1080/1200 tall, centred.
        assert!(close(g.rect([0.0, 0.0, 1.0, 1.0], None), [0.0, 0.05, 1.0, 0.9]));
        // Killfeed pinned top-right at width scale.
        assert!(close(g.rect([0.62, 0.0, 0.38, 0.1], Some([1.0, 0.0])), [0.62, 0.0, 0.38, 0.09]));
        // Chat pinned bottom-left.
        let c = g.rect([0.0, 0.9, 0.2, 0.1], Some([0.0, 1.0]));
        assert!(close(c, [0.0, 0.91, 0.2, 0.09]));
    }

    /// The death card hugs the right screen edge and the respawn bar the
    /// bottom one (HUD layer), where the menu mapping puts them in the
    /// centred 16:9 box. Card measured on 2580x1080 footage: its header bar
    /// spans 0.8411..0.9841 of the frame width, 0.2519 down.
    #[test]
    fn the_death_card_and_bar_are_pinned_to_the_screen() {
        let card = [0.786, 0.2519, 0.1926, 0.03];
        let (card_anchor, bar_anchor) = (Some([1.0, 0.5]), Some([0.5, 1.0]));
        let bar = [0.2, 0.9, 0.6, 0.1];
        // 16:9: both layers are the reference, same rect either way.
        for (w, h) in [(1920, 1080), (2560, 1440)] {
            let g = Geometry::new(&HudLayout::default(), w, h);
            assert!(close(g.rect(card, card_anchor), g.rect(card, None)));
            assert!(close(g.rect(bar, bar_anchor), g.rect(bar, None)));
            assert!(close(g.rect(card, card_anchor), card));
        }
        // 21:9: the card sits where it was measured, mostly outside the
        // centred box (x 0.1275..0.8725).
        let g = Geometry::new(&HudLayout::default(), 2580, 1080);
        let c = g.rect(card, card_anchor);
        assert!((c[0] - 0.8411).abs() < 2e-3 && (c[0] + c[2] - 0.9841).abs() < 2e-3, "{c:?}");
        assert!(g.rect(card, None)[0] < 0.8411 - 0.01 && g.rect(card, None)[0] + g.rect(card, None)[2] > 0.99 - 0.2 && g.rect(card, None)[0] + g.rect(card, None)[2] < 0.9);
        // The bar is centred and unscaled, so the same either way.
        assert!(close(g.rect(bar, bar_anchor), g.rect(bar, None)));
        // 32:9: the card is wholly outside the box (0.25..0.75).
        let g = Geometry::new(&HudLayout::default(), 3840, 1080);
        let c = g.rect(card, card_anchor);
        assert!(c[0] > 0.89 && c[0] + c[2] > 0.98 && c[0] + c[2] < 1.0, "{c:?}");
        assert!(g.rect(card, None)[0] + g.rect(card, None)[2] <= 0.76);
        // 16:10 with HUD Fill: the bar hugs the bottom edge, 5% of the
        // screen below where the menu box maps it.
        let g = Geometry::new(&HudLayout::default(), 1920, 1200);
        let (hud, menu) = (g.rect(bar, bar_anchor), g.rect(bar, None));
        assert!((hud[1] + hud[3] - 1.0).abs() < 1e-3 && (menu[1] + menu[3] - 0.95).abs() < 1e-3);
        // With the HUD boxed to 16:9 as well, one mapping again.
        let boxed = Geometry::new(&HudLayout { hud_aspect: Some(REF_ASPECT), ..Default::default() }, 1920, 1200);
        assert!(close(boxed.rect(bar, bar_anchor), boxed.rect(bar, None)));
    }

    #[test]
    fn hud_scale_shrinks_elements_towards_their_corner() {
        let g = Geometry::new(&HudLayout { hud_scale: 0.8, ..Default::default() }, 1920, 1080);
        assert!(close(g.rect([0.62, 0.0, 0.38, 0.2], Some([1.0, 0.0])), [1.0 - 0.38 * 0.8, 0.0, 0.38 * 0.8, 0.16]));
        let c = g.rect([0.4, 0.4, 0.2, 0.2], Some([0.5, 0.5]));
        assert!(close(c, [0.42, 0.42, 0.16, 0.16]));
        // Menus don't scale with the HUD.
        assert!(close(g.rect([0.1, 0.1, 0.5, 0.5], None), [0.1, 0.1, 0.5, 0.5]));
    }

    #[test]
    fn stretched_four_three_is_read_in_its_own_layout() {
        let l = for_frame(HudLayout { render_aspect: Some(4.0 / 3.0), ..Default::default() }, 1920, 1080);
        let g = Geometry::new(&l, 1920, 1080);
        // 4:3 render: the 16:9 menu box is letterboxed in it, then stretched.
        let m = g.rect([0.0, 0.0, 1.0, 1.0], None);
        assert!(close(m, [0.0, 0.125, 1.0, 0.75]));
        // A real 4:3 frame is not stretched.
        assert_eq!(for_frame(l, 1440, 1080).render_aspect, None);
        assert_eq!(for_frame(HudLayout { render_aspect: Some(16.0 / 9.0), ..Default::default() }, 2560, 1440).render_aspect, None);
    }

    #[test]
    fn the_games_saved_options_are_read() {
        let mut d = Vec::new();
        let mut put = |s: &str| {
            let b = format!("{s}\0");
            d.extend((b.len() as u32).to_le_bytes());
            d.extend(b.as_bytes());
        };
        put("GameplayOption.Display.UIAspectRatio");
        put("EUIAspectRatio::AR_16_9");
        put("GameplayOption.Display.HudAspectRatio");
        put("EHudAspectRatio::AR_21_9");
        put("GameplayOption.Display.HudScale");
        put("85.0");
        let l = parse_save(&d);
        assert_eq!(l.ui_aspect, Some(16.0 / 9.0));
        assert_eq!(l.hud_aspect, Some(21.0 / 9.0));
        assert!((l.hud_scale - 0.85).abs() < 1e-6);
        // Defaults: Fill and an empty scale.
        let mut d = Vec::new();
        for s in ["GameplayOption.Display.HudAspectRatio", "EHudAspectRatio::Fill"] {
            let b = format!("{s}\0");
            d.extend((b.len() as u32).to_le_bytes());
            d.extend(b.as_bytes());
        }
        d.extend(b"\x20\0\0\0GameplayOption.Display.HudScale\0\0\0\0\0");
        let l = parse_save(&d);
        assert_eq!((l.hud_aspect, l.hud_scale), (None, 1.0));
        assert_eq!(scale_value("1.1"), Some(1.1));
        assert_eq!(aspect_value("EUIAspectRatio::AR_32_9"), Some(Some(32.0 / 9.0)));
    }

    #[test]
    fn exclusive_fullscreen_resolution_gives_the_render_aspect() {
        let ini = "[x]\nFullscreenMode=0\nResolutionSizeX=1440\nResolutionSizeY=1080\n";
        assert_eq!(parse_ini_render_aspect(ini), Some(4.0 / 3.0));
        assert_eq!(parse_ini_render_aspect(&ini.replace("FullscreenMode=0", "FullscreenMode=1")), None);
    }
}

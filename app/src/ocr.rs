//! Windows' built-in OCR engine (Windows.Media.Ocr): no bundled models, fast on
//! small crops. Includes crop/upscale preprocessing for small HUD text.

#[cfg(windows)]
use anyhow::{Context, anyhow};
use anyhow::Result;
#[cfg(windows)]
use windows::Globalization::Language;
#[cfg(windows)]
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
#[cfg(windows)]
use windows::Media::Ocr::OcrEngine;
#[cfg(windows)]
use windows::Security::Cryptography::CryptographicBuffer;
#[cfg(windows)]
use windows::core::HSTRING;

use crate::types::{OcrLine, OcrWord};

/// The size every frame is read at: the reference layout (16:9, 1080p).
pub const REF_W: u32 = 1920;
pub const REF_H: u32 = 1080;

thread_local! {
    /// The frame as captured, its layout, and the prepared (reference) frame
    /// made from it (by address): crops of the prepared frame are cut from
    /// the captured one, at its full detail, through the layout.
    static RAW: std::cell::RefCell<Option<(std::sync::Arc<Image>, crate::layout::Geometry, usize)>> = const { std::cell::RefCell::new(None) };
}

/// A frame of any size and aspect as the reference frame the reading is
/// tuned on (menus where a 16:9 1080p frame has them). HUD regions read after
/// this on the same thread follow the HUD's own layout.
pub fn prepare(raw: &std::sync::Arc<Image>, layout: &crate::layout::HudLayout) -> std::sync::Arc<Image> {
    let l = crate::layout::for_frame(*layout, raw.width, raw.height);
    let g = crate::layout::Geometry::new(&l, raw.width, raw.height);
    if g.is_reference() && raw.width == REF_W && raw.height == REF_H {
        clear_prepared();
        return raw.clone();
    }
    let canon = std::sync::Arc::new(raw.resample(g.rect([0.0, 0.0, 1.0, 1.0], None), REF_W, REF_H, false));
    RAW.with(|r| *r.borrow_mut() = Some((raw.clone(), g, canon.bgra.as_ptr() as usize)));
    canon
}

/// A crop of the prepared frame `img` cut from the captured frame instead:
/// the same size as `img.crop_scaled` gives, from the place the layout puts
/// it (`anchor`: a HUD element's corner; None: a menu).
fn crop_from_raw(img: &Image, rect: [f32; 4], scale: f32, anchor: Option<[f32; 2]>) -> Option<Image> {
    RAW.with(|r| {
        let r = r.borrow();
        let (raw, g, ptr) = r.as_ref()?;
        if img.bgra.as_ptr() as usize != *ptr {
            return None;
        }
        // The crop `crop_scaled` would take, to whole reference pixels.
        let (fw, fh) = (img.width as f32, img.height as f32);
        let x0 = (rect[0] * fw).clamp(0.0, fw - 1.0).floor();
        let y0 = (rect[1] * fh).clamp(0.0, fh - 1.0).floor();
        let x1 = ((rect[0] + rect[2]) * fw).clamp(x0 + 1.0, fw).floor();
        let y1 = ((rect[1] + rect[3]) * fh).clamp(y0 + 1.0, fh).floor();
        let ow = (((x1 - x0) * scale).round() as u32).max(1);
        let oh = (((y1 - y0) * scale).round() as u32).max(1);
        let snapped = [x0 / fw, y0 / fh, (x1 - x0) / fw, (y1 - y0) / fh];
        let anchor = anchor.filter(|_| !g.hud_matches_ui());
        Some(raw.resample(g.rect(snapped, anchor), ow, oh, true))
    })
}

/// Forget the captured frame (the next reads aren't of it).
pub fn clear_prepared() {
    RAW.with(|r| *r.borrow_mut() = None);
}

/// Where each HUD region is pinned on screen (fractions of the HUD box);
/// other regions are menus.
pub fn hud_anchor(region: &str) -> Option<[f32; 2]> {
    match region {
        "killfeed" => Some([1.0, 0.0]),
        "top" => Some([0.5, 0.0]),
        "center" => Some([0.5, 0.5]),
        "chat" => Some([0.0, 1.0]),
        // The death screen's killer card hugs the right screen edge and its
        // bar ("RESPAWN AVAILABLE IN") the bottom one, like HUD elements,
        // while the rest of the death screen is menu-centred.
        "card" => Some([1.0, 0.5]),
        "bar" => Some([0.5, 1.0]),
        // PORT: the pre-game RS rewards table hugs the right edge: past the
        // menu box on an ultrawide, where "full" cuts its figures off.
        "rewards" => Some([1.0, 0.0]),
        _ => None,
    }
}

/// Whether the layout puts a region of this anchor somewhere else than the
/// menu mapping does (the "full" read already covers it when it doesn't).
fn hud_moves(img: &Image, rect: [f32; 4], anchor: Option<[f32; 2]>) -> bool {
    RAW.with(|r| match r.borrow().as_ref() {
        Some((_, g, ptr)) if img.bgra.as_ptr() as usize == *ptr => {
            let (a, b) = (g.rect(rect, None), g.rect(rect, anchor));
            !g.hud_matches_ui() && a.iter().zip(b).any(|(x, y)| (x - y).abs() > 2e-3)
        }
        _ => false,
    })
}

/// How long the death-screen text seen in the "center" or "full" read keeps
/// the death card and bar reads going (the card stays up until you respawn,
/// and those reads refresh it every second).
const DEATH_GATE_MS: i64 = 5_000;

/// Decides when the death card and bar are worth an OCR pass: only right after
/// the ordinary reads saw death-screen text. Outside a death they'd cost two
/// reads a second for nothing.
///
/// PORT: the RS rewards table waits the same way for its header, which the
/// killfeed read sees (`rewards_until`).
pub struct DeathGate(i64, i64);

/// How long the "RS REWARDS" header keeps the table's own read going.
const REWARDS_GATE_MS: i64 = 3_000;

impl DeathGate {
    pub fn new() -> Self {
        Self(i64::MIN / 2, i64::MIN / 2)
    }

    /// Whether this region should be read at `t`.
    pub fn allows(&self, name: &str, t: i64) -> bool {
        match name {
            "card" | "bar" => t < self.0,
            "rewards" => t < self.1,
            _ => true,
        }
    }

    /// Note what a read of `name` found.
    pub fn note(&mut self, prof: &crate::hud::HudProfile, name: &str, t: i64, lines: &[OcrLine]) {
        if matches!(name, "center" | "full") && lines.iter().any(|l| crate::hud::any_match(&prof.death_screen, &l.text)) {
            self.0 = t + DEATH_GATE_MS;
        }
        if name == "killfeed" && crate::detector::rewards_header(lines).is_some() {
            self.1 = t + REWARDS_GATE_MS;
        }
    }
}

impl Default for DeathGate {
    fn default() -> Self {
        Self::new()
    }
}

/// A HUD region of a prepared frame, cut from the captured frame where its
/// HUD has its own layout: the same size and place as on the reference.
pub fn hud_crop(img: &Image, rect: [f32; 4], scale: f32, anchor: Option<[f32; 2]>) -> Image {
    crop_from_raw(img, rect, scale, anchor).unwrap_or_else(|| img.crop_scaled(rect, scale))
}

/// A BGRA frame in CPU memory, tightly packed.
#[derive(Clone)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

impl Image {
    /// Crop a normalised rect and resample by `scale` (bilinear when upscaling,
    /// box when downscaling). Also boosts contrast a little for HUD text.
    pub fn crop_scaled(&self, rect: [f32; 4], scale: f32) -> Image {
        if let Some(c) = crop_from_raw(self, rect, scale, None) {
            return c;
        }
        let fw = self.width as f32;
        let fh = self.height as f32;
        let x0 = (rect[0] * fw).clamp(0.0, fw - 1.0) as u32;
        let y0 = (rect[1] * fh).clamp(0.0, fh - 1.0) as u32;
        let x1 = ((rect[0] + rect[2]) * fw).clamp(x0 as f32 + 1.0, fw) as u32;
        let y1 = ((rect[1] + rect[3]) * fh).clamp(y0 as f32 + 1.0, fh) as u32;
        let cw = x1 - x0;
        let ch = y1 - y0;
        let ow = ((cw as f32 * scale).round() as u32).max(1);
        let oh = ((ch as f32 * scale).round() as u32).max(1);
        let mut out = vec![0u8; (ow * oh * 4) as usize];
        let stride = self.width as usize * 4;
        let src = &self.bgra;
        let inv = 1.0 / scale;
        for oy in 0..oh {
            let sy = ((oy as f32 + 0.5) * inv - 0.5).max(0.0);
            let y_a = (sy as u32).min(ch - 1);
            let y_b = (y_a + 1).min(ch - 1);
            let fy = sy - y_a as f32;
            for ox in 0..ow {
                let sx = ((ox as f32 + 0.5) * inv - 0.5).max(0.0);
                let x_a = (sx as u32).min(cw - 1);
                let x_b = (x_a + 1).min(cw - 1);
                let fx = sx - x_a as f32;
                let o = ((oy * ow + ox) * 4) as usize;
                for c in 0..3 {
                    let p = |x: u32, y: u32| src[(y0 + y) as usize * stride + (x0 + x) as usize * 4 + c] as f32;
                    let top = p(x_a, y_a) * (1.0 - fx) + p(x_b, y_a) * fx;
                    let bot = p(x_a, y_b) * (1.0 - fx) + p(x_b, y_b) * fx;
                    let v = top * (1.0 - fy) + bot * fy;
                    // mild contrast stretch around mid-grey
                    let v = ((v - 128.0) * 1.15 + 128.0).clamp(0.0, 255.0);
                    out[o + c] = v as u8;
                }
                out[o + 3] = 255;
            }
        }
        Image { width: ow, height: oh, bgra: out }
    }

    /// Resample a normalised rect (may reach past the frame: edges repeat)
    /// to `ow` x `oh`: averaged when shrinking, bilinear otherwise.
    /// `contrast`: the same mild stretch as `crop_scaled`.
    pub fn resample(&self, rect: [f32; 4], ow: u32, oh: u32, contrast: bool) -> Image {
        let (fw, fh) = (self.width as f32, self.height as f32);
        let (ow, oh) = (ow.max(1), oh.max(1));
        let sx = rect[2] * fw / ow as f32;
        let sy = rect[3] * fh / oh as f32;
        let (x0, y0) = (rect[0] * fw, rect[1] * fh);
        let stride = self.width as usize * 4;
        let src = &self.bgra;
        let (wm, hm) = (self.width as i64 - 1, self.height as i64 - 1);
        // Byte offsets of a source column / row, edges repeating.
        let col = |x: i64| x.clamp(0, wm) as usize * 4;
        let row = |y: i64| y.clamp(0, hm) as usize * stride;
        let mut out = vec![0u8; (ow * oh * 4) as usize];
        // Source pixels per output pixel, for averaging.
        let (nx, ny) = (sx.floor().max(1.0) as i64, sy.floor().max(1.0) as i64);
        let shrink = sx > 1.5 || sy > 1.5;
        // Every source position depends on the output column or row alone:
        // work them out once, not per pixel.
        let stretch = |v: f32| if contrast { (v - 128.0) * 1.15 + 128.0 } else { v };
        if shrink {
            let xs: Vec<usize> = (0..ow)
                .flat_map(|ox| {
                    let xa = (x0 + (ox as f32 + 0.5) * sx - nx as f32 / 2.0).round() as i64;
                    (xa..xa + nx).map(col).collect::<Vec<_>>()
                })
                .collect();
            let n = (nx * ny) as f32;
            for oy in 0..oh as usize {
                let ya = (y0 + (oy as f32 + 0.5) * sy - ny as f32 / 2.0).round() as i64;
                let rows: Vec<usize> = (ya..ya + ny).map(row).collect();
                let line = &mut out[oy * ow as usize * 4..(oy + 1) * ow as usize * 4];
                if n == 1.0 && !contrast {
                    // One source pixel per output pixel: a copy.
                    for (px, &x) in line.as_chunks_mut::<4>().0.iter_mut().zip(&xs) {
                        px[..3].copy_from_slice(&src[rows[0] + x..rows[0] + x + 3]);
                        px[3] = 255;
                    }
                    continue;
                }
                for (px, xs) in line.as_chunks_mut::<4>().0.iter_mut().zip(xs.chunks_exact(nx as usize)) {
                    for c in 0..3 {
                        let mut sum = 0.0;
                        for &r in &rows {
                            for &x in xs {
                                sum += src[r + x + c] as f32;
                            }
                        }
                        px[c] = stretch(sum / n).clamp(0.0, 255.0) as u8;
                    }
                    px[3] = 255;
                }
            }
        } else {
            // (left, right, weight of the right one)
            let xs: Vec<(usize, usize, f32)> = (0..ow)
                .map(|ox| {
                    let px = x0 + (ox as f32 + 0.5) * sx - 0.5;
                    let xa = px.floor();
                    (col(xa as i64), col(xa as i64 + 1), px - xa)
                })
                .collect();
            for oy in 0..oh as usize {
                let py = y0 + (oy as f32 + 0.5) * sy - 0.5;
                let ya = py.floor();
                let fy = py - ya;
                let (ra, rb) = (row(ya as i64), row(ya as i64 + 1));
                let line = &mut out[oy * ow as usize * 4..(oy + 1) * ow as usize * 4];
                for (px, &(xa, xb, fx)) in line.as_chunks_mut::<4>().0.iter_mut().zip(&xs) {
                    for c in 0..3 {
                        let at = |r: usize, x: usize| src[r + x + c] as f32;
                        let top = at(ra, xa) * (1.0 - fx) + at(ra, xb) * fx;
                        let bot = at(rb, xa) * (1.0 - fx) + at(rb, xb) * fx;
                        px[c] = stretch(top * (1.0 - fy) + bot * fy).clamp(0.0, 255.0) as u8;
                    }
                    px[3] = 255;
                }
            }
        }
        Image { width: ow, height: oh, bgra: out }
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
/// Average colour of the most saturated bright pixels in a word box: the text
/// colour for coloured HUD text (team colours in the killfeed), else None.
fn word_colour(img: &Image, x: f32, y: f32, w: f32, h: f32) -> Option<[u8; 3]> {
    let x0 = x.max(0.0) as u32;
    let y0 = y.max(0.0) as u32;
    let x1 = ((x + w) as u32).min(img.width);
    let y1 = ((y + h) as u32).min(img.height);
    let mut px: Vec<(f32, [u8; 3])> = Vec::new();
    for yy in y0..y1 {
        for xx in x0..x1 {
            let i = ((yy * img.width + xx) * 4) as usize;
            let c = [img.bgra[i + 2], img.bgra[i + 1], img.bgra[i]];
            let (_, s, v) = crate::text::hsv(c);
            if v > 0.4 && s > 0.3 {
                px.push((s * v, c));
            }
        }
    }
    let area = ((x1 - x0) * (y1 - y0)).max(1) as usize;
    if px.len() < 6 || px.len() * 40 < area {
        return None;
    }
    px.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let top = &px[..(px.len() / 3).max(3)];
    let n = top.len() as u32;
    let sum = top.iter().fold([0u32; 3], |a, (_, c)| [a[0] + c[0] as u32, a[1] + c[1] as u32, a[2] + c[2] as u32]);
    Some([(sum[0] / n) as u8, (sum[1] / n) as u8, (sum[2] / n) as u8])
}

impl Image {
    /// Invert horizontal bands that are mostly near-white within [x0, x1]
    /// (fractions). The scoreboard highlights your own row white with dark
    /// text, which Windows OCR reads badly; inverted it looks like the other rows.
    pub fn invert_bright_rows(&mut self, x0: f32, x1: f32) -> usize {
        let w = self.width as usize;
        let h = self.height as usize;
        let xa = (x0 * w as f32) as usize;
        let xb = ((x1 * w as f32) as usize).min(w);
        if xb <= xa + 10 {
            return 0;
        }
        let bright: Vec<bool> = (0..h)
            .map(|y| {
                let row = &self.bgra[(y * w + xa) * 4..(y * w + xb) * 4];
                let mut n = 0usize;
                for p in row.chunks_exact(4) {
                    if p[0] > 200 && p[1] > 200 && p[2] > 200 {
                        n += 1;
                    }
                }
                n * 10 > (xb - xa) * 6
            })
            .collect();
        let min_run = (h / 70).max(8);
        let mut inverted = 0;
        let mut y = h / 10;
        while y < h * 9 / 10 {
            if bright[y] {
                let start = y;
                while y < h && bright[y] {
                    y += 1;
                }
                if y - start >= min_run {
                    for yy in start.saturating_sub(2)..(y + 2).min(h) {
                        for p in self.bgra[(yy * w + xa) * 4..(yy * w + xb) * 4].chunks_exact_mut(4) {
                            p[0] = 255 - p[0];
                            p[1] = 255 - p[1];
                            p[2] = 255 - p[2];
                        }
                    }
                    inverted += 1;
                }
            }
            y += 1;
        }
        inverted
    }
}

/// OCR the whole frame; if it looks like the scoreboard, invert the
/// highlighted (own) row and OCR again so its numbers are readable.
impl Image {
    /// Narrow vertical strips centred on `xs`, placed side by side with `gap`
    /// pixels between them (filled with each row's background). Windows OCR
    /// won't read a lone digit, but a row of strips reads as "2 2 6 1".
    pub fn strips(&self, xs: &[f32], half_w: f32, y: f32, h: f32, scale: f32, gap: u32) -> Image {
        let parts: Vec<Image> = xs.iter().map(|x| self.crop_scaled([x - half_w, y, 2.0 * half_w, h], scale)).collect();
        let oh = parts.iter().map(|p| p.height).min().unwrap_or(1);
        let ow: u32 = parts.iter().map(|p| p.width).sum::<u32>() + gap * (parts.len() as u32 + 1);
        let mut out = vec![0u8; (ow * oh * 4) as usize];
        for row in 0..oh {
            let mut x = 0u32;
            let mut put = |x: &mut u32, px: &[u8]| {
                let o = ((row * ow + *x) * 4) as usize;
                out[o..o + 4].copy_from_slice(px);
                *x += 1;
            };
            for p in &parts {
                let rs = (row * p.width * 4) as usize;
                let edge = p.bgra[rs..rs + 4].to_vec();
                for _ in 0..gap {
                    put(&mut x, &edge);
                }
                for c in 0..p.width {
                    let o = rs + (c * 4) as usize;
                    put(&mut x, &p.bgra[o..o + 4]);
                }
            }
            if let Some(p) = parts.last() {
                let rs = (row * p.width * 4) as usize + ((p.width - 1) * 4) as usize;
                let edge = p.bgra[rs..rs + 4].to_vec();
                for _ in 0..gap {
                    put(&mut x, &edge);
                }
            }
        }
        Image { width: ow, height: oh, bgra: out }
    }
}

/// Centre of the scoreboard's build-letter column (L/M/H) on the full-width board.
pub const SB_BUILD_X: f32 = 0.1935;

thread_local! {
    /// The scoreboard's place as last measured by a full-screen read on this
    /// (OCR) thread. The full read comes first in a frame (`region_order`),
    /// so the scoreboard crops after it follow where the board really is.
    static BOARD: std::cell::Cell<crate::detector::BoardLayout> = const { std::cell::Cell::new(crate::detector::BoardLayout::REFERENCE) };
    /// How far each team block's rows sit below where `SB_ROW_YS` puts them
    /// (the first block's own offset taken out), from the last full read.
    static BLOCK_DY: std::cell::Cell<[f32; 4]> = const { std::cell::Cell::new([0.0; 4]) };
    /// The last full-screen read on this thread showed the scoreboard.
    static BOARD_ON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The row-by-row read found your row on the last board: the full read
    /// needn't read it again.
    static ROWS_OK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// This thread's next killfeed read is from its team colours.
    static KILLFEED_TURN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// OCR one profile region of a frame. "full" is the whole screen; "sb_core"
/// is the scoreboard's E/A/D/R columns as side-by-side strips (x positions in
/// the result are meaningless; rows keep their y).
pub fn recognize_region(ocr: &Ocr, prof: &crate::hud::HudProfile, name: &str, r: &crate::hud::RegionDef, img: &Image) -> Result<Vec<OcrLine>> {
    if name == "full" {
        let anchors: Vec<String> = prof.def.rules.scoreboard_anchors.iter().map(|a| a.to_uppercase()).collect();
        return recognize_full(ocr, prof, img, &anchors);
    }
    let board = BOARD.with(|b| b.get());
    if name == "sb_rows" {
        if !BOARD_ON.with(|b| b.get()) {
            return Ok(Vec::new());
        }
        return recognize_rows(ocr, prof, img, board);
    }
    if name == "sb_core" {
        let cols = &prof.def.rules.scoreboard_columns;
        // Build letter column (L/M/H) first, then E/A/D/R.
        let xs: Vec<f32> = std::iter::once(board.left(SB_BUILD_X))
            .chain(["elims", "assists", "deaths", "revives"].iter().filter_map(|k| cols.get(*k).map(|x| board.stat(*x))))
            .collect();
        if xs.len() == 5 {
            // Wide enough that OCR keeps the strips apart; columns are 45 px
            // apart even on the squeezed board.
            let hw = 0.008;
            const GAP: u32 = 10;
            let strip = img.strips(&xs, hw, r.rect[1], r.rect[3], r.scale, GAP);
            let lines = ocr.recognize(&strip, [0.0, r.rect[1], 1.0, r.rect[3]], r.scale, img.width, img.height)?;
            // Put each digit back at its real column (from its strip) and row.
            let fw = img.width as f32;
            let sw = (2.0 * hw * fw * r.scale).round().max(1.0);
            let mut words: Vec<OcrWord> = lines
                .into_iter()
                .flat_map(|l| l.words)
                .filter_map(|w| {
                    let strip_of = |px: f32| ((px - GAP as f32) / (sw + GAP as f32)).floor();
                    let x0 = w.x * fw * r.scale;
                    let x1 = x0 + w.w * fw * r.scale;
                    let col = strip_of((x0 + x1) / 2.0);
                    // One word across two strips is two cells read as one
                    // ("1" "1" -> "11"): no column can claim it.
                    if strip_of(x0 + 2.0) != strip_of(x1 - 2.0) {
                        return None;
                    }
                    (0.0..5.0).contains(&col).then(|| OcrWord { x: xs[col as usize] - 0.004, w: 0.008, ..w })
                })
                .collect();
            words.sort_by(|a, b| a.y.partial_cmp(&b.y).unwrap());
            let mut rows: Vec<Vec<OcrWord>> = Vec::new();
            for w in words {
                match rows.last_mut() {
                    Some(row) if (row[0].cy() - w.cy()).abs() < 0.01 => row.push(w),
                    _ => rows.push(vec![w]),
                }
            }
            return Ok(rows
                .into_iter()
                .map(|mut r| {
                    r.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap());
                    OcrLine::from_words(r)
                })
                .collect());
        }
    }
    // The killfeed is read two ways in turn: as it is, and from its team
    // colours. Each catches rows the other misses (busy backgrounds hide
    // names from the first), and a row stays up for many reads.
    if Ocr::WANTS_INK_PASS && name == "killfeed" && KILLFEED_TURN.with(|k| {
        let v = k.get();
        k.set(!v);
        v
    }) {
        return recognize_killfeed_ink(ocr, img, r.rect, r.scale);
    }
    // Other scoreboard crops sit in its left part (the RS column).
    let rect = if name.starts_with("sb_") { [board.left(r.rect[0]).max(0.0), r.rect[1], r.rect[2], r.rect[3]] } else { r.rect };
    // The death screen's pinned parts are read on their own only where they
    // lie outside the menu box's mapping (non-16:9 frames).
    if matches!(name, "card" | "bar" | "rewards") && !hud_moves(img, rect, hud_anchor(name)) {
        return Ok(Vec::new());
    }
    let crop = hud_crop(img, rect, r.scale, hud_anchor(name));
    ocr.recognize(&crop, rect, r.scale, img.width, img.height)
}

/// Regions in OCR order: the scoreboard helper crops first, so a frame's
/// full-screen read can use them.
pub fn region_order(prof: &crate::hud::HudProfile) -> Vec<(String, crate::hud::RegionDef)> {
    let mut v: Vec<(String, crate::hud::RegionDef)> = prof.def.regions.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    v.sort_by_key(|(k, _)| (k != "full", !k.starts_with("sb_"), k.clone()));
    v
}

pub fn recognize_full(ocr: &Ocr, prof: &crate::hud::HudProfile, img: &Image, anchors: &[String]) -> Result<Vec<OcrLine>> {
    let rect = [0.0, 0.0, 1.0, 1.0];
    let lines = ocr.recognize(img, rect, 1.0, img.width, img.height)?;
    let words: std::collections::HashSet<String> =
        lines.iter().flat_map(|l| l.words.iter().map(|w| crate::text::norm_alnum(&w.text))).collect();
    let hits = anchors.iter().filter(|a| words.contains(a.as_str())).count();
    BOARD_ON.with(|b| b.set(hits >= 2));
    if hits < 2 {
        ROWS_OK.with(|r| r.set(false));
    }
    if hits >= 2 && ROWS_OK.with(|r| r.get()) {
        let board = crate::detector::BoardLayout::measure(&prof.def.rules, &lines).unwrap_or(crate::detector::BoardLayout::REFERENCE);
        BOARD.with(|b| b.set(board));
        BLOCK_DY.with(|b| b.set(measure_block_dy(&prof.def.rules, &lines, board)));
        return Ok(lines);
    }
    if hits >= 2 {
        let board = crate::detector::BoardLayout::measure(&prof.def.rules, &lines).unwrap_or(crate::detector::BoardLayout::REFERENCE);
        BOARD.with(|b| b.set(board));
        BLOCK_DY.with(|b| b.set(measure_block_dy(&prof.def.rules, &lines, board)));
        let mut fixed = img.clone();
        // Your own row is drawn white: invert it so its dark text reads.
        if fixed.invert_bright_rows(board.left(0.17), board.stat(0.94).min(1.0)) > 0 {
            // Keep the original words' colours where possible: recolour from the
            // original image (inversion flips hues).
            let mut l2 = ocr.recognize(&fixed, rect, 1.0, img.width, img.height)?;
            let (fw, fh) = (img.width as f32, img.height as f32);
            for l in &mut l2 {
                for w in &mut l.words {
                    w.rgb = word_colour(img, w.x * fw, w.y * fh, w.w * fw, w.h * fh);
                }
            }
            return Ok(l2);
        }
    }
    // The post-match overview: its big numbers (the K/D's "0.7") are often
    // missed at full size; read the stat grid again enlarged.
    let up = |s: &str| lines.iter().any(|l| l.text.to_uppercase().contains(s));
    if up("PERSONAL") && up("OVERVIEW") {
        let rect = [0.24, 0.27, 0.42, 0.44];
        // White text on red: the darkest channel, turned over, is dark text on white.
        let mut crop = img.crop_scaled(rect, 2.0);
        for p in crop.bgra.chunks_exact_mut(4) {
            let v = 255 - p[0].min(p[1]).min(p[2]);
            p[0] = v;
            p[1] = v;
            p[2] = v;
        }
        let mut extra = ocr.recognize(&crop, rect, 2.0, img.width, img.height)?;
        // Its tall condensed italics (the K/D's "0.7") only read shrunk.
        let small_rect = [0.359, 0.278, 0.3125, 0.083];
        let small = img.crop_scaled(small_rect, 0.4).padded(40);
        let pad = 40.0 / 0.4;
        let padded_rect = [small_rect[0] - pad / img.width as f32, small_rect[1] - pad / img.height as f32, 0.0, 0.0];
        let mut extra2 = ocr.recognize(&small, padded_rect, 0.4, img.width, img.height)?;
        let mut out = lines;
        out.append(&mut extra);
        out.append(&mut extra2);
        return Ok(out);
    }
    // The TEAM PERFORMANCE tab: lone digits (a stat of 1 or 5) are often
    // dropped at full size; read the stat rows again enlarged for them.
    if crate::team::tab_shown(&lines) {
        let rect = crate::team::STATS_RECT;
        let extra = ocr.recognize(&img.crop_scaled(rect, 2.0), rect, 2.0, img.width, img.height)?;
        let mut lines = lines;
        crate::team::add_missing(&mut lines, extra);
        return Ok(lines);
    }
    Ok(lines)
}

#[cfg(windows)]
pub struct Ocr {
    engine: OcrEngine,
}

#[cfg(windows)]
impl Ocr {
    /// Whether the killfeed is also read from its team-coloured ink on
    /// alternate reads (see `recognize_region`).
    pub const WANTS_INK_PASS: bool = true;

    pub fn new() -> Result<Self> {
        let engine = OcrEngine::TryCreateFromLanguage(&Language::CreateLanguage(&HSTRING::from("en-US"))?)
            .or_else(|_| OcrEngine::TryCreateFromUserProfileLanguages())
            .context("No Windows OCR language available. Install the English language pack (Settings > Time & language).")?;
        Ok(Self { engine })
    }

    /// OCR `img`, which is a crop of the full frame at `rect` scaled by `scale`.
    /// Returned coordinates are fractions of the full frame.
    pub fn recognize(&self, img: &Image, rect: [f32; 4], scale: f32, full_w: u32, full_h: u32) -> Result<Vec<OcrLine>> {
        let buf = CryptographicBuffer::CreateFromByteArray(&img.bgra)?;
        let bmp = SoftwareBitmap::CreateCopyFromBuffer(&buf, BitmapPixelFormat::Bgra8, img.width as i32, img.height as i32)?;
        let res = self.engine.RecognizeAsync(&bmp)?.join().map_err(|e| anyhow!("OCR failed: {e}"))?;
        let fw = full_w as f32;
        let fh = full_h as f32;
        let ox = rect[0] * fw;
        let oy = rect[1] * fh;
        let mut out = Vec::new();
        for line in res.Lines()? {
            let mut words = Vec::new();
            for w in line.Words()? {
                let r = w.BoundingRect()?;
                words.push(OcrWord {
                    text: w.Text()?.to_string(),
                    x: (ox + r.X / scale) / fw,
                    y: (oy + r.Y / scale) / fh,
                    w: (r.Width / scale) / fw,
                    h: (r.Height / scale) / fh,
                    rgb: word_colour(img, r.X, r.Y, r.Width, r.Height),
                });
            }
            if !words.is_empty() {
                out.push(OcrLine::from_words(words));
            }
        }
        Ok(out)
    }
}

/// The platform's text recognition: `Ocr::new()` and `Ocr::recognize` (see
/// above; the Windows one is Windows.Media.Ocr).
#[cfg(target_os = "linux")]
#[path = "linux/ocr.rs"]
mod platform;
#[cfg(target_os = "linux")]
pub use platform::Ocr;

// ------------------------------------------------------------ scoreboard rows

/// Row centres on the scoreboard (fractions of the height): your team's three
/// rows, then up to three more teams of three. Measured at 1080p: rows are
/// 44 px apart, team blocks 144 px apart.
pub const SB_ROW_YS: [f32; 12] = {
    let mut v = [0.0f32; 12];
    let mut k = 0;
    while k < 3 {
        v[k] = (219.0 + 44.0 * k as f32) / 1080.0;
        k += 1;
    }
    let mut t = 0;
    while t < 3 {
        let mut k = 0;
        while k < 3 {
            v[3 + t * 3 + k] = (430.0 + 144.0 * t as f32 + 44.0 * k as f32) / 1080.0;
            k += 1;
        }
        t += 1;
    }
    v
};
/// The same on the post-match scoreboard tab (drawn lower; the gap between
/// your team and the rest is wider).
pub const SB_POST_ROW_YS: [f32; 12] = {
    let mut v = [0.0f32; 12];
    let mut k = 0;
    while k < 3 {
        v[k] = (252.0 + 44.0 * k as f32) / 1080.0;
        k += 1;
    }
    let mut t = 0;
    while t < 3 {
        let mut k = 0;
        while k < 3 {
            v[3 + t * 3 + k] = (476.0 + 144.0 * t as f32 + 44.0 * k as f32) / 1080.0;
            k += 1;
        }
        t += 1;
    }
    v
};
/// E/A/D/R on the post-match tab, which has no respawn column.
const SB_POST_CORE: [(&str, f32); 4] = [("elims", 0.468), ("assists", 0.515), ("deaths", 0.562), ("revives", 0.609)];
/// Half the height of a row's crop.
const SB_ROW_HALF_H: f32 = 0.0165;
/// Build letter column, and the identity part (RS, club tag, name), on the
/// full-width board.
pub const SB_IDENT: (f32, f32) = (0.2, 0.43);
/// Stats a row is read for, in order.
pub const SB_STATS: [&str; 7] = ["elims", "assists", "deaths", "revives", "combat", "support", "objective"];

/// Where the team blocks really sit, from the names of a full read. The row
/// positions are measured on boards with three players a team and no divider
/// between teams; a tournament board puts "VS" between two teams, so the
/// second block sits lower, and its crops straddle two rows. Each block after
/// the first is moved by how much further down than the first block's own
/// offset its rows are (names read on the same board sit on the same
/// baseline, so the first block's offset cancels out); a shift under a few
/// pixels is left as the tuned position.
fn measure_block_dy(rules: &crate::hud::RulesDef, lines: &[OcrLine], board: crate::detector::BoardLayout) -> [f32; 4] {
    let mut dy = [0.0f32; 4];
    let ys = if board.post { SB_POST_ROW_YS } else { SB_ROW_YS };
    let words: Vec<&OcrWord> = lines.iter().flat_map(|l| l.words.iter()).collect();
    let norm = |w: &OcrWord| crate::text::norm_alnum(&w.text);
    let heads: Vec<f32> = words.iter().filter(|w| rules.scoreboard_anchors.iter().any(|a| a.eq_ignore_ascii_case(&norm(w)))).map(|w| w.cy()).collect();
    if heads.len() < 2 {
        return dy;
    }
    let header_y = heads.iter().sum::<f32>() / heads.len() as f32;
    let first_col = rules.scoreboard_columns.values().map(|x| board.stat(*x)).fold(f32::MAX, f32::min);
    let (x0, x1) = (board.left(0.17), first_col - 0.05);
    // One name per row: letters, left of the stats, of a row's height (the
    // big end-of-match banner is not a row).
    let mut names: Vec<(f32, f32)> = words
        .iter()
        .filter(|w| w.cy() > header_y + 0.015 && w.x > x0 && w.x < x1 && w.h < 0.03)
        .filter(|w| w.text.chars().filter(|c| c.is_alphabetic()).count() >= 3)
        .map(|w| (w.cy(), w.h))
        .collect();
    names.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut rows: Vec<f32> = Vec::new();
    for (y, _) in names {
        if rows.last().is_none_or(|l| y - l >= 0.012) {
            rows.push(y);
        }
    }
    // Your row is the first; where it sits from its slot is the rows' own
    // offset (the name's middle is not the row's). Every other row is
    // matched to the slot nearest to it with that offset.
    let Some(&first) = rows.first() else { return dy };
    let base = first - ys[0];
    let mut per_block: [Vec<f32>; 4] = Default::default();
    for y in rows {
        let Some((j, d)) = ys.iter().enumerate().map(|(j, r)| (j, y - r - base)).min_by(|a, b| a.1.abs().partial_cmp(&b.1.abs()).unwrap_or(std::cmp::Ordering::Equal)) else { continue };
        if d.abs() < 0.015 {
            per_block[j / 3].push(d);
        }
    }
    for (b, mut ds) in per_block.into_iter().enumerate().skip(1) {
        ds.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        if let Some(&d) = ds.get(ds.len() / 2).filter(|d| d.abs() >= 0.006) {
            dy[b] = d;
        }
    }
    dy
}

/// One cell of a row: where it is on the frame and where its words go.
#[derive(Clone, Copy)]
struct Cell {
    /// Frame x range.
    x0: f32,
    x1: f32,
    /// Reference-board x range the words are mapped onto.
    r0: f32,
    r1: f32,
    /// Fixed cell (build letter, a stat): words are centred on it.
    fixed: bool,
}

fn sb_cells(board: crate::detector::BoardLayout, cols: &std::collections::BTreeMap<String, f32>) -> Vec<Cell> {
    // Identity first, then the build letter right beside the E/A/D/R digits:
    // OCR skips a lone character but reads a group ("M 1 0 1 1").
    let first = cols.get("elims").map(|x| board.stat(*x)).unwrap_or(0.45);
    let id_end = board.left(SB_IDENT.1).min(first - 0.02);
    let mut cells = vec![Cell { x0: board.left(SB_IDENT.0), x1: id_end, r0: SB_IDENT.0, r1: SB_IDENT.0 + (id_end - board.left(SB_IDENT.0)), fixed: false }];
    cells.push(Cell { x0: board.left(SB_BUILD_X - 0.0065), x1: board.left(SB_BUILD_X + 0.0065), r0: SB_BUILD_X - 0.004, r1: SB_BUILD_X + 0.004, fixed: true });
    for k in SB_STATS {
        let Some(&rx) = cols.get(k) else { continue };
        let x = match SB_POST_CORE.iter().find(|(n, _)| *n == k).filter(|_| board.post) {
            Some((_, px)) => board.stat(*px),
            None => board.stat(rx),
        };
        let hw = if matches!(k, "elims" | "assists" | "deaths" | "revives") { 0.0065 } else { 0.024 };
        cells.push(Cell { x0: x - hw, x1: x + hw, r0: rx - 0.004, r1: rx + 0.004, fixed: true });
        // The build letter again, a little apart, after the last single
        // digit: OCR drops a digit that ends a group. Its words are dropped.
        if k == "revives" {
            let b = cells[1];
            cells.push(Cell { r0: -1.0, r1: -1.0, ..b });
        }
    }
    cells
}

impl Image {
    /// Pixel (r, g, b) at a frame fraction.
    fn rgb_at(&self, fx: f32, fy: f32) -> [u8; 3] {
        let x = ((fx * self.width as f32) as u32).min(self.width - 1);
        let y = ((fy * self.height as f32) as u32).min(self.height - 1);
        let i = ((y * self.width + x) * 4) as usize;
        [self.bgra[i + 2], self.bgra[i + 1], self.bgra[i]]
    }
}

/// Read the scoreboard row by row: each row's cells (build letter, identity,
/// each stat) are cut out, turned into dark text on white (the darkest
/// channel: white text is bright in all three, team colours are not; your own
/// white row already is), enlarged, and laid out as one image for a single OCR
/// call. Words come back on the reference board (`BoardLayout::REFERENCE`)
/// at their row's centre, one line per row, coloured with the row's team
/// (white for your own highlighted row).
pub fn recognize_rows(ocr: &Ocr, prof: &crate::hud::HudProfile, img: &Image, board: crate::detector::BoardLayout) -> Result<Vec<OcrLine>> {
    // Tuned on hand-checked boards (ranked and Quick Cash): every cell read.
    const SCALE: f32 = 1.75;
    const GAP: u32 = 8;
    let cells = sb_cells(board, &prof.def.rules.scoreboard_columns);
    // Crops per row and cell.
    let mut rows: Vec<Vec<Image>> = Vec::new();
    let mut bgs: Vec<Option<[u8; 3]>> = Vec::new();
    let mut ys = if board.post { SB_POST_ROW_YS } else { SB_ROW_YS };
    let dy = BLOCK_DY.with(|b| b.get());
    for (i, y) in ys.iter_mut().enumerate() {
        *y += dy[i / 3];
    }
    for &y in &ys {
        let id = cells[0];
        let raw: Vec<Image> = cells.iter().map(|c| img.crop_scaled([c.x0, y - SB_ROW_HALF_H, c.x1 - c.x0, 2.0 * SB_ROW_HALF_H], SCALE)).collect();
        // Background: the most common darkest-channel level in the identity cell.
        let mins: Vec<u8> = raw[0].bgra.chunks_exact(4).map(|p| p[0].min(p[1]).min(p[2])).collect();
        let mut hist = [0u32; 32];
        for m in &mins {
            hist[(*m / 8) as usize] += 1;
        }
        let bg_level = hist.iter().enumerate().max_by_key(|(_, n)| **n).map(|(i, _)| i as u32 * 8 + 4).unwrap_or(0);
        let bright = bg_level > 150;
        let sample = img.rgb_at(id.x1 + 0.006, y);
        let (_, s, _) = crate::text::hsv(sample);
        // Your own row is marked white.
        bgs.push(if bright { Some([255, 255, 255]) } else { (s > 0.3).then_some(sample) });
        rows.push(
            raw.into_iter()
                .map(|mut c| {
                    // Stretch so the row's background is white.
                    let bg = if bright { bg_level } else { 255 - bg_level }.max(64) as f32;
                    for p in c.bgra.chunks_exact_mut(4) {
                        let m = p[0].min(p[1]).min(p[2]);
                        let v = if bright { m } else { 255 - m };
                        let v = ((v as f32) * 255.0 / bg).min(255.0) as u8;
                        p[0] = v;
                        p[1] = v;
                        p[2] = v;
                    }
                    c
                })
                .collect::<Vec<_>>(),
        );
    }
    let tag_boxes: Vec<Vec<(usize, usize)>> = rows.iter_mut().map(|row| clean_ident(&mut row[0], SCALE)).collect();
    let rh = rows[0].iter().map(|c| c.height).min().unwrap_or(1);
    let widths: Vec<u32> = rows[0].iter().map(|c| c.width).collect();
    let pad = |ci: usize| if cells[ci].r0 < 0.0 { GAP * 3 } else { 0 };
    let ow: u32 = widths.iter().sum::<u32>() + GAP * (widths.len() as u32 + 1) + (0..cells.len()).map(pad).sum::<u32>();
    let oh: u32 = rows.len() as u32 * (rh + GAP) + GAP;
    let mut out = vec![255u8; (ow * oh * 4) as usize];
    let mut piece_x: Vec<u32> = Vec::new();
    for (ri, row) in rows.iter().enumerate() {
        let top = GAP + ri as u32 * (rh + GAP);
        let mut x = GAP;
        for (ci, c) in row.iter().enumerate() {
            x += pad(ci);
            if ri == 0 {
                piece_x.push(x);
            }
            for yy in 0..rh.min(c.height) {
                let src = (yy * c.width * 4) as usize;
                let dst = (((top + yy) * ow + x) * 4) as usize;
                let n = (c.width.min(widths[ci]) * 4) as usize;
                out[dst..dst + n].copy_from_slice(&c.bgra[src..src + n]);
            }
            x += widths[ci] + GAP;
        }
    }
    let mosaic = Image { width: ow, height: oh, bgra: out };
    if let Ok(p) = std::env::var("FR_DUMP_ROWS") {
        let _ = mosaic.save_bmp(std::path::Path::new(&p));
    }
    // Coordinates in mosaic pixels: pass the mosaic as its own full frame.
    let lines = ocr.recognize(&mosaic, [0.0, 0.0, 1.0, 1.0], 1.0, ow, oh)?;
    let mut per_row: Vec<Vec<OcrWord>> = vec![Vec::new(); rows.len()];
    for w in lines.into_iter().flat_map(|l| l.words) {
        let (px0, px1) = (w.x * ow as f32, (w.x + w.w) * ow as f32);
        let pcy = (w.y + w.h / 2.0) * oh as f32;
        let ri = ((pcy - GAP as f32 / 2.0) / (rh + GAP) as f32).floor();
        if !(0.0..rows.len() as f32).contains(&ri) {
            continue;
        }
        let ri = ri as usize;
        let piece = |px: f32| piece_x.iter().enumerate().rev().find(|(_, s)| px >= **s as f32 - GAP as f32 / 2.0).map(|(i, _)| i);
        let (Some(a), Some(b)) = (piece(px0 + 2.0), piece(px1 - 2.0)) else { continue };
        if a != b {
            continue;
        }
        let c = cells[a];
        if c.r0 < 0.0 {
            continue;
        }
        let (x, wd) = if c.fixed {
            (c.r0, c.r1 - c.r0)
        } else {
            let pw = widths[a] as f32;
            let f0 = ((px0 - piece_x[a] as f32) / pw).clamp(0.0, 1.0);
            let f1 = ((px1 - piece_x[a] as f32) / pw).clamp(0.0, 1.0);
            (c.r0 + f0 * (c.r1 - c.r0), (f1 - f0) * (c.r1 - c.r0))
        };
        let y = SB_ROW_YS[ri];
        // A word inside a club tag box is marked as the tag.
        let mid = (px0 + px1) / 2.0 - piece_x[a] as f32;
        let text = if a == 0 && tag_boxes[ri].iter().any(|(l, r)| mid >= *l as f32 && mid < *r as f32) { format!("[{}]", w.text.trim_matches(|c: char| matches!(c, '[' | ']'))) } else { w.text };
        per_row[ri].push(OcrWord { text, x, y: y - 0.007, w: wd, h: 0.014, rgb: bgs[ri] });
    }
    // A row with numbers but no name: OCR skipped it ("WWW"). Read those
    // identity cells again, larger and with room around them, on their own.
    let name_like = |t: &str| !t.starts_with('[') && t.chars().filter(|c| c.is_alphabetic()).count() >= 2;
    let missing: Vec<usize> = (0..rows.len())
        .filter(|&ri| per_row[ri].iter().any(|w| w.x > SB_IDENT.1) && !per_row[ri].iter().any(|w| w.x >= SB_IDENT.0 - 0.003 && w.x < SB_IDENT.1 && name_like(&w.text)))
        .collect();
    if !missing.is_empty() {
        // As drawn, at full size: wiping the "#1234" left a short name with
        // nothing for OCR to hold on to.
        const UP: f32 = 1.0;
        const PAD: u32 = 30;
        let id0 = cells[0];
        let ys = if board.post { SB_POST_ROW_YS } else { SB_ROW_YS };
        // From just after the club tag box, so the tag can't run into the name.
        let fw = img.width as f32;
        let start = |ri: usize| tag_boxes[ri].iter().min_by_key(|(l, _)| *l).map(|(_, r)| id0.x0 + (*r as f32 + 2.0) / SCALE / fw).unwrap_or(id0.x0);
        let cellsz: Vec<Image> = missing.iter().map(|&ri| img.crop_scaled([start(ri), ys[ri] - SB_ROW_HALF_H, id0.x1 - start(ri), 2.0 * SB_ROW_HALF_H], UP)).collect();
        let starts: Vec<f32> = missing.iter().map(|&ri| start(ri)).collect();
        let cw = cellsz.iter().map(|c| c.width).max().unwrap_or(1) + 2 * PAD;
        let ch = cellsz.iter().map(|c| c.height).max().unwrap_or(1) + PAD;
        let oh2 = ch * cellsz.len() as u32 + PAD;
        let fill = cellsz.first().map(|c| [c.bgra[0], c.bgra[1], c.bgra[2], 255]).unwrap_or([0, 0, 0, 255]);
        let mut out2: Vec<u8> = fill.iter().copied().cycle().take((cw * oh2 * 4) as usize).collect();
        for (k, c) in cellsz.iter().enumerate() {
            let top = PAD + k as u32 * ch;
            for yy in 0..c.height {
                let src = (yy * c.width * 4) as usize;
                let dst = (((top + yy) * cw + PAD) * 4) as usize;
                let n = (c.width * 4) as usize;
                out2[dst..dst + n].copy_from_slice(&c.bgra[src..src + n]);
            }
        }
        let again = Image { width: cw, height: oh2, bgra: out2 };
        let id = cells[0];
        for w in ocr.recognize(&again, [0.0, 0.0, 1.0, 1.0], 1.0, cw, oh2)?.into_iter().flat_map(|l| l.words) {
            let pcy = (w.y + w.h / 2.0) * oh2 as f32;
            let k = ((pcy - PAD as f32) / ch as f32).floor();
            if !(0.0..missing.len() as f32).contains(&k) {
                continue;
            }
            let ri = missing[k as usize];
            let (px0, px1) = (w.x * cw as f32 - PAD as f32, (w.x + w.w) * cw as f32 - PAD as f32);
            // Back to the identity cell: this crop began at `starts[k]`.
            let off = (starts[k as usize] - id0.x0) / (id0.x1 - id0.x0);
            let span = 1.0 - off;
            let pw = cellsz[k as usize].width as f32;
            let (f0, f1) = (off + span * (px0 / pw).clamp(0.0, 1.0), off + span * (px1 / pw).clamp(0.0, 1.0));
            let text = w.text;
            // Keep what the first read had (a tag, the RS); add the rest.
            if per_row[ri].iter().any(|x| x.text == text) {
                continue;
            }
            per_row[ri].push(OcrWord { text, x: id.r0 + f0 * (id.r1 - id.r0), y: SB_ROW_YS[ri] - 0.007, w: (f1 - f0) * (id.r1 - id.r0), h: 0.014, rgb: bgs[ri] });
        }
    }
    ROWS_OK.with(|r| r.set(per_row.first().is_some_and(|w| w.first().is_some_and(|w| w.rgb == Some([255, 255, 255]))) && per_row.iter().filter(|r| !r.is_empty()).count() >= 3));
    Ok(per_row
        .into_iter()
        .filter(|r| !r.is_empty())
        .map(|mut r| {
            r.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap());
            OcrLine::from_words(r)
        })
        .collect())
}

impl Image {
    /// Save as a 24-bit BMP (debugging).
    pub fn save_bmp(&self, path: &std::path::Path) -> std::io::Result<()> {
        let row = (self.width * 3).div_ceil(4) * 4;
        let size = 54 + row * self.height;
        let mut b: Vec<u8> = Vec::with_capacity(size as usize);
        b.extend_from_slice(b"BM");
        b.extend_from_slice(&size.to_le_bytes());
        b.extend_from_slice(&[0, 0, 0, 0, 54, 0, 0, 0, 40, 0, 0, 0]);
        b.extend_from_slice(&(self.width as i32).to_le_bytes());
        b.extend_from_slice(&(-(self.height as i32)).to_le_bytes());
        b.extend_from_slice(&[1, 0, 24, 0, 0, 0, 0, 0]);
        b.extend_from_slice(&(row * self.height).to_le_bytes());
        b.extend_from_slice(&[0u8; 16]);
        for y in 0..self.height {
            let start = b.len();
            for x in 0..self.width {
                let i = ((y * self.width + x) * 4) as usize;
                b.extend_from_slice(&self.bgra[i..i + 3]);
            }
            b.resize(start + row as usize, 0);
        }
        std::fs::write(path, b)
    }
}

/// Tidy a row's identity cell (dark text on white, grey levels in all three
/// channels):
/// * a dark box (your RS on your own white row) is turned the other way up;
/// * light ink is the "#1234" after the name and the club tag in its box:
///   inside a box (two light full-height edges) it's darkened, elsewhere it's
///   wiped, so the name ends cleanly.
/// Returns the club tag boxes found (x ranges in the cell's pixels).
fn clean_ident(img: &mut Image, scale: f32) -> Vec<(usize, usize)> {
    let (w, h) = (img.width as usize, img.height as usize);
    if w < 4 || h < 4 {
        return Vec::new();
    }
    let v = |img: &Image, x: usize, y: usize| img.bgra[(y * w + x) * 4];
    let (b0, b1) = (h / 4, h * 3 / 4);
    let runs = |flags: &[bool]| {
        let mut out = Vec::new();
        let mut x = 0;
        while x < flags.len() {
            if flags[x] {
                let s = x;
                while x < flags.len() && flags[x] {
                    x += 1;
                }
                out.push((s, x));
            } else {
                x += 1;
            }
        }
        out
    };
    // Dark boxes: wide runs of columns dark just above and below the text
    // (the text inside is light).
    let (ya, yb) = (h / 5, h * 4 / 5);
    let dark: Vec<bool> = (0..w).map(|x| v(img, x, ya) < 150 && v(img, x, yb) < 150 && v(img, x, ya + 2) < 150 && v(img, x, yb - 2) < 150).collect();
    // A comma dips below the line: bridge short breaks.
    let mut dark_runs: Vec<(usize, usize)> = Vec::new();
    for (a, b) in runs(&dark) {
        match dark_runs.last_mut() {
            Some(l) if (a - l.1) as f32 <= 5.0 * scale => l.1 = b,
            _ => dark_runs.push((a, b)),
        }
    }
    for (a, b) in dark_runs.into_iter().filter(|(a, b)| (b - a) as f32 >= 12.0 * scale) {
        // Take in the box's soft edges.
        let pad = (2.0 * scale) as usize;
        let (a, b) = (a.saturating_sub(pad), (b + pad).min(w));
        let inside: Vec<bool> = (0..h).map(|y| (a..b).map(|x| v(img, x, y) as u32).sum::<u32>() / ((b - a) as u32) < 170).collect();
        let mut bg: Vec<u8> = Vec::new();
        for y in (0..h).filter(|&y| inside[y]) {
            for x in a..b {
                let i = (y * w + x) * 4;
                let n = 255 - img.bgra[i];
                bg.push(n);
                img.bgra[i] = n;
            }
        }
        bg.sort_unstable();
        let lvl = bg.get(bg.len() / 2).copied().unwrap_or(255).max(64) as f32;
        for y in (0..h).filter(|&y| inside[y]) {
            for x in a..b {
                let i = (y * w + x) * 4;
                img.bgra[i] = ((img.bgra[i] as f32) * 255.0 / lvl).min(255.0) as u8;
            }
        }
        // What's left of the box's outline above and below.
        for y in (0..h).filter(|&y| !inside[y]) {
            for x in a..b {
                img.bgra[(y * w + x) * 4] = 255;
            }
        }
    }
    // Club tag boxes: a grey outline with grey text, so every column across
    // it is grey at its darkest (the outline's top and bottom).
    let colmin: Vec<u8> = (0..w).map(|x| (b0..b1).map(|y| v(img, x, y)).min().unwrap_or(255)).collect();
    let grey: Vec<bool> = colmin.iter().map(|m| (105..190).contains(m)).collect();
    // A row has one tag at most, before the name: the "#1234" after it can
    // look the same.
    let boxes: Vec<(usize, usize)> = runs(&grey).into_iter().filter(|(a, b)| ((b - a) as f32) >= 14.0 * scale && ((b - a) as f32) <= 80.0 * scale).take(1).collect();
    for &(a, b) in &boxes {
        let n = (b - a) as f32;
        // The outline: rows and columns mostly inked across the box.
        let row_line: Vec<bool> = (0..h).map(|y| (a..b).filter(|&x| v(img, x, y) < 200).count() as f32 >= 0.7 * n).collect();
        // Its ends: the columns near either side with a tall line in them.
        let end = (5.0 * scale) as usize;
        let col_line: Vec<bool> = (a..b).map(|x| (x < a + end || x + end >= b) && (0..h).filter(|&y| v(img, x, y) < 215).count() as f32 >= 0.35 * h as f32).collect();
        for y in 0..h {
            for x in a..b {
                let i = (y * w + x) * 4;
                let p = img.bgra[i];
                let n = if row_line[y] || col_line[x - a] { 255 } else { ((p as f32 - 110.0) * 2.5).clamp(0.0, 255.0) as u8 };
                img.bgra[i] = n;
                img.bgra[i + 1] = n;
                img.bgra[i + 2] = n;
            }
        }
    }
    // Light ink with no dark ink near it isn't part of a name's letters
    // (their soft edges are light too).
    let r = (2.0 * scale).ceil() as usize;
    let src: Vec<u8> = (0..w * h).map(|k| img.bgra[k * 4]).collect();
    let near_dark = |x: usize, y: usize| {
        let (x0, x1, y0, y1) = (x.saturating_sub(r), (x + r + 1).min(w), y.saturating_sub(r), (y + r + 1).min(h));
        (y0..y1).any(|yy| (x0..x1).any(|xx| src[yy * w + xx] < 100))
    };
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) * 4;
            let p = img.bgra[i];
            let n = match boxes.iter().any(|(a, b)| x >= *a && x < *b) {
                true => p,
                false if p >= 120 && !near_dark(x, y) => 255,
                false => p,
            };
            img.bgra[i] = n;
            img.bgra[i + 1] = n;
            img.bgra[i + 2] = n;
        }
    }
    boxes
}

impl Image {
    /// The image with a border of `pad` pixels in its corner colour: Windows
    /// OCR misses text that runs up to the edge of a small image.
    pub fn padded(&self, pad: u32) -> Image {
        let (ow, oh) = (self.width + 2 * pad, self.height + 2 * pad);
        let fill = [self.bgra[0], self.bgra[1], self.bgra[2], 255];
        let mut out: Vec<u8> = fill.iter().copied().cycle().take((ow * oh * 4) as usize).collect();
        for y in 0..self.height {
            let src = (y * self.width * 4) as usize;
            let dst = (((y + pad) * ow + pad) * 4) as usize;
            let n = (self.width * 4) as usize;
            out[dst..dst + n].copy_from_slice(&self.bgra[src..src + n]);
        }
        Image { width: ow, height: oh, bgra: out }
    }
}

/// Team text colours' hues (degrees): your team's blue, the enemies' orange,
/// pink and purple. Killfeed names are drawn in these and nothing else.
const TEAM_HUES: [(f32, f32); 4] = [(180.0, 215.0), (18.0, 45.0), (300.0, 335.0), (255.0, 300.0)];

/// How much a pixel looks like team-coloured HUD text, 0..1: a saturated,
/// bright pixel in one of the team hues.
fn team_ink(c: [u8; 3]) -> f32 {
    let (h, s, v) = crate::text::hsv(c);
    if !TEAM_HUES.iter().any(|(a, b)| h >= *a && h <= *b) {
        return 0.0;
    }
    // Tuned on 313 killfeed frames (2026-12-01): lower thresholds bloat the
    // strokes, which Windows OCR reads worse.
    ((s - 0.3) / 0.3).clamp(0.0, 1.0) * ((v - 0.4) / 0.3).clamp(0.0, 1.0)
}

impl Image {
    /// Team-coloured text as dark ink on white, everything else white. The
    /// killfeed is drawn straight over the game, and a busy background (a
    /// crowd, foliage, a bright sky) hides its names from OCR; the names'
    /// colours don't change with the background.
    pub fn team_ink(&self) -> Image {
        let mut out = self.clone();
        for p in out.bgra.chunks_exact_mut(4) {
            let v = 255 - (team_ink([p[2], p[1], p[0]]) * 255.0) as u8;
            p[0] = v;
            p[1] = v;
            p[2] = v;
        }
        out
    }
}

/// The killfeed read from its team-coloured ink, with each word's colour
/// taken from the original crop.
pub fn recognize_killfeed_ink(ocr: &Ocr, img: &Image, rect: [f32; 4], scale: f32) -> Result<Vec<OcrLine>> {
    const PAD: u32 = 16;
    // Floor of the faded background (white = 255).
    const BG: u32 = 200;
    let crop = hud_crop(img, rect, scale, hud_anchor("killfeed"));
    let mut ink = crop.team_ink();
    // The ink over a faded copy of the crop: OCR reads the names, darkened,
    // much better than the ink alone (it keeps the ">" and the word shapes).
    for (p, o) in ink.bgra.chunks_exact_mut(4).zip(crop.bgra.chunks_exact(4)) {
        let g = (o[0] as u32 + o[1] as u32 + o[2] as u32) / 3;
        let v = (p[0] as u32).min(BG + g * (255 - BG) / 255) as u8;
        p[0] = v;
        p[1] = v;
        p[2] = v;
    }
    let ink = ink.padded(PAD);
    let pad = PAD as f32 / scale;
    let prect = [rect[0] - pad / img.width as f32, rect[1] - pad / img.height as f32, 0.0, 0.0];
    let mut lines = ocr.recognize(&ink, prect, scale, img.width, img.height)?;
    let (cw, ch) = (crop.width as f32, crop.height as f32);
    for l in &mut lines {
        for w in &mut l.words {
            let x = (w.x - rect[0]) / rect[2] * cw;
            let y = (w.y - rect[1]) / rect[3] * ch;
            w.rgb = word_colour(&crop, x, y, w.w / rect[2] * cw, w.h / rect[3] * ch);
        }
    }
    Ok(lines)
}

#[cfg(test)]
mod ink_tests {
    use super::team_ink;

    /// Killfeed names in the team colours are ink; the white icons and the
    /// greys and skies behind them are not.
    #[test]
    fn team_colours_are_ink_and_the_rest_is_not() {
        for c in [[21, 146, 191], [211, 117, 28], [211, 62, 157], [140, 70, 200]] {
            assert!(team_ink(c) > 0.9, "{c:?}");
        }
        for c in [[255, 255, 255], [120, 120, 120], [20, 20, 20], [90, 200, 60], [180, 190, 205]] {
            assert!(team_ink(c) < 0.1, "{c:?}");
        }
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;
    use crate::layout::HudLayout;
    use std::sync::Arc;

    /// A frame with a bright block where `rect` (frame fractions) is.
    fn frame(w: u32, h: u32, rect: [f32; 4]) -> Image {
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let (fx, fy) = ((x as f32 + 0.5) / w as f32, (y as f32 + 0.5) / h as f32);
                if fx >= rect[0] && fx < rect[0] + rect[2] && fy >= rect[1] && fy < rect[1] + rect[3] {
                    bgra[((y * w + x) * 4) as usize..][..3].copy_from_slice(&[255, 255, 255]);
                }
            }
        }
        Image { width: w, height: h, bgra }
    }

    fn mean(img: &Image) -> f32 {
        img.bgra.chunks_exact(4).map(|p| p[0] as f32).sum::<f32>() / (img.width * img.height) as f32
    }

    /// The killfeed of an ultrawide frame (pinned to its right edge) and a
    /// scoreboard cell (centred) both read as they would at 16:9 1080p.
    #[test]
    fn ultrawide_regions_read_like_the_reference() {
        let l = HudLayout::default();
        let g = crate::layout::Geometry::new(&l, 3440, 1440);
        let kf = [0.62, 0.014, 0.38, 0.156];
        let cell = [0.45, 0.4, 0.1, 0.05];
        let mut img = frame(3440, 1440, g.rect(kf, Some([1.0, 0.0])));
        let c = g.rect(cell, None);
        let more = frame(3440, 1440, c);
        for (p, q) in img.bgra.iter_mut().zip(&more.bgra) {
            *p = (*p).max(*q);
        }
        let canon = prepare(&Arc::new(img), &l);
        assert_eq!((canon.width, canon.height), (REF_W, REF_H));
        assert!(mean(&canon.crop_scaled(cell, 1.0)) > 240.0);
        let k = hud_crop(&canon, kf, 2.0, hud_anchor("killfeed"));
        // The size a 1080p frame's crop has.
        let plain = Image { width: REF_W, height: REF_H, bgra: vec![0; (REF_W * REF_H * 4) as usize] }.crop_scaled(kf, 2.0);
        assert_eq!((k.width, k.height), (plain.width, plain.height));
        assert!(mean(&k) > 240.0);
        clear_prepared();
    }

    /// The death card is pinned to the screen's right edge: on 21:9 and 32:9
    /// frames (where it lies mostly or wholly outside the menu box) its crop
    /// is cut from there and is the size a 1080p frame's is; at 16:9 the
    /// region isn't read separately at all. Measured card (21:9 footage,
    /// 2580x1080): header bar at x 0.8411..0.9841 of the frame.
    #[test]
    fn the_death_card_is_read_from_the_screen_edge() {
        let card = [0.68, 0.2, 0.32, 0.26];
        let anchor = hud_anchor("card");
        for (w, h) in [(2580u32, 1080u32), (3440, 1440), (3840, 1080)] {
            let l = HudLayout::default();
            let g = crate::layout::Geometry::new(&l, w, h);
            // The card's header bar in reference coordinates (measured).
            let bar = [0.786, 0.2519, 0.1926, 0.03];
            let canon = prepare(&Arc::new(frame(w, h, g.rect(bar, anchor))), &l);
            assert!(hud_moves(&canon, card, anchor), "{w}x{h}");
            let k = hud_crop(&canon, card, 1.5, anchor);
            assert!(mean(&k.crop_scaled([0.0, 0.0, 1.0, 1.0], 1.0)) > 5.0, "{w}x{h}: the card is in its crop");
            // Through the menu mapping it's cut off or missing.
            assert!(mean(&canon.crop_scaled(card, 1.0)) < mean(&k.crop_scaled([0.0, 0.0, 1.0, 1.0], 1.0)), "{w}x{h}");
            clear_prepared();
        }
        for (w, h) in [(1920u32, 1080u32), (2560, 1440)] {
            let l = HudLayout::default();
            let canon = prepare(&Arc::new(frame(w, h, [0.79, 0.25, 0.19, 0.03])), &l);
            assert!(!hud_moves(&canon, card, anchor), "{w}x{h}");
            clear_prepared();
        }
        // The bottom bar: only where the menu box is letterboxed vertically.
        let bar = [0.2, 0.9, 0.6, 0.1];
        for (w, h, moves) in [(3440u32, 1440u32, false), (1920, 1200, true), (1440, 1080, true)] {
            let l = HudLayout::default();
            let canon = prepare(&Arc::new(frame(w, h, [0.0, 0.0, 0.1, 0.1])), &l);
            assert_eq!(hud_moves(&canon, bar, hud_anchor("bar")), moves, "{w}x{h}");
            clear_prepared();
        }
    }

    /// The pinned death card and bar are only read for a few seconds after an
    /// ordinary read saw death-screen text.
    #[test]
    fn the_card_and_bar_wait_for_death_screen_text() {
        let prof = crate::hud::HudProfile::default_profile();
        let line = |t: &str| OcrLine::from_words(vec![OcrWord { text: t.into(), x: 0.0, y: 0.0, w: 0.1, h: 0.02, rgb: None }]);
        let mut g = DeathGate::new();
        assert!(g.allows("full", 1_000) && !g.allows("card", 1_000) && !g.allows("bar", 1_000));
        // Other text, or the card's own read, doesn't open it.
        g.note(&prof, "full", 1_000, &[line("ROUND 1")]);
        g.note(&prof, "card", 1_000, &[line("ELIMINATED BY")]);
        assert!(!g.allows("card", 1_500));
        g.note(&prof, "center", 2_000, &[line("RESPAWN AVAILABLE IN 12")]);
        assert!(g.allows("card", 2_000) && g.allows("bar", 6_000));
        assert!(!g.allows("card", 7_100));
    }

    /// The RS rewards table is only read while its header is on screen.
    #[test]
    fn the_rewards_table_waits_for_its_header() {
        let prof = crate::hud::HudProfile::default_profile();
        let line = |t: &str, x: f32| OcrLine::from_words(t.split(' ').map(|w| OcrWord { text: w.into(), x, y: 0.153, w: 0.03, h: 0.02, rgb: None }).collect());
        let mut g = DeathGate::new();
        assert!(!g.allows("rewards", 1_000));
        // The menu's own rewards text, on the left, isn't it.
        g.note(&prof, "killfeed", 1_000, &[line("VIEW REWARDS", 0.06)]);
        assert!(!g.allows("rewards", 1_000));
        g.note(&prof, "killfeed", 2_000, &[line("RS REWARDS", 0.89)]);
        assert!(g.allows("rewards", 2_000) && !g.allows("rewards", 5_100) && !g.allows("card", 2_000));
    }

    /// A 1440p 16:9 frame is the reference, shrunk.
    #[test]
    fn a_1440p_frame_shrinks_to_the_reference() {
        let r = [0.3, 0.3, 0.2, 0.1];
        let canon = prepare(&Arc::new(frame(2560, 1440, r)), &HudLayout::default());
        assert_eq!((canon.width, canon.height), (REF_W, REF_H));
        assert!(mean(&canon.crop_scaled([0.31, 0.31, 0.18, 0.08], 1.0)) > 250.0);
        assert!(mean(&canon.crop_scaled([0.6, 0.6, 0.2, 0.1], 1.0)) < 1.0);
        clear_prepared();
    }

    /// At a smaller HUD scale the killfeed is smaller, in the corner; read
    /// at the reference size all the same.
    #[test]
    fn a_smaller_hud_reads_at_the_reference_size() {
        let l = HudLayout { hud_scale: 0.8, ..Default::default() };
        let g = crate::layout::Geometry::new(&l, 1920, 1080);
        let kf = [0.62, 0.014, 0.38, 0.156];
        let canon = prepare(&Arc::new(frame(1920, 1080, g.rect(kf, Some([1.0, 0.0])))), &l);
        let k = hud_crop(&canon, kf, 2.0, hud_anchor("killfeed"));
        assert!(mean(&k) > 240.0);
        // Read straight from the frame, the old rect is mostly empty.
        assert!(mean(&canon.crop_scaled(kf, 1.0)) < 200.0);
        clear_prepared();
    }
}

#[cfg(test)]
mod resample_tests {
    use super::Image;

    /// `resample` as it was before its source positions were worked out per
    /// column and row: the result must not change.
    fn reference(img: &Image, rect: [f32; 4], ow: u32, oh: u32, contrast: bool) -> Image {
        let (fw, fh) = (img.width as f32, img.height as f32);
        let (ow, oh) = (ow.max(1), oh.max(1));
        let sx = rect[2] * fw / ow as f32;
        let sy = rect[3] * fh / oh as f32;
        let (x0, y0) = (rect[0] * fw, rect[1] * fh);
        let stride = img.width as usize * 4;
        let (wm, hm) = (img.width as i64 - 1, img.height as i64 - 1);
        let at = |x: i64, y: i64, c: usize| img.bgra[y.clamp(0, hm) as usize * stride + x.clamp(0, wm) as usize * 4 + c] as f32;
        let mut out = vec![0u8; (ow * oh * 4) as usize];
        let (nx, ny) = (sx.floor().max(1.0) as i64, sy.floor().max(1.0) as i64);
        let shrink = sx > 1.5 || sy > 1.5;
        for oy in 0..oh {
            let cy = y0 + (oy as f32 + 0.5) * sy;
            for ox in 0..ow {
                let cx = x0 + (ox as f32 + 0.5) * sx;
                let o = ((oy * ow + ox) * 4) as usize;
                for c in 0..3 {
                    let v = if shrink {
                        let (xa, ya) = ((cx - nx as f32 / 2.0).round() as i64, (cy - ny as f32 / 2.0).round() as i64);
                        let mut sum = 0.0;
                        for y in ya..ya + ny {
                            for x in xa..xa + nx {
                                sum += at(x, y, c);
                            }
                        }
                        sum / (nx * ny) as f32
                    } else {
                        let (px, py) = (cx - 0.5, cy - 0.5);
                        let (xa, ya) = (px.floor(), py.floor());
                        let (fx, fy) = (px - xa, py - ya);
                        let (xa, ya) = (xa as i64, ya as i64);
                        let top = at(xa, ya, c) * (1.0 - fx) + at(xa + 1, ya, c) * fx;
                        let bot = at(xa, ya + 1, c) * (1.0 - fx) + at(xa + 1, ya + 1, c) * fx;
                        top * (1.0 - fy) + bot * fy
                    };
                    let v = if contrast { (v - 128.0) * 1.15 + 128.0 } else { v };
                    out[o + c] = v.clamp(0.0, 255.0) as u8;
                }
                out[o + 3] = 255;
            }
        }
        Image { width: ow, height: oh, bgra: out }
    }

    #[test]
    fn resample_is_bit_identical_to_the_per_pixel_version() {
        let (w, h) = (413u32, 251u32);
        let mut seed = 12345u32;
        let bgra: Vec<u8> = (0..w * h * 4)
            .map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                (seed >> 24) as u8
            })
            .collect();
        let img = Image { width: w, height: h, bgra };
        // Shrinks (1x1 and averaged boxes), enlargements, rects reaching past the frame.
        let cases: [([f32; 4], u32, u32); 6] = [
            ([0.0, 0.0, 1.0, 1.0], 231, 137),
            ([0.0, 0.0, 1.0, 1.0], 100, 60),
            ([0.1, 0.2, 0.5, 0.4], 330, 170),
            ([0.62, 0.014, 0.38, 0.156], 157, 79),
            ([-0.1, -0.05, 1.3, 1.2], 300, 300),
            ([0.5, 0.5, 0.7, 0.7], 80, 80),
        ];
        for (rect, ow, oh) in cases {
            for contrast in [false, true] {
                let a = img.resample(rect, ow, oh, contrast);
                let b = reference(&img, rect, ow, oh, contrast);
                assert!(a.width == b.width && a.height == b.height && a.bgra == b.bgra, "{rect:?} {ow}x{oh} contrast={contrast}");
            }
        }
    }
}

#[cfg(test)]
mod board_block_tests {
    use super::*;

    type Row = &'static [(&'static str, f32, f32, f32, f32)];

    /// Where the measured team labels put that board's left part.
    const BOARD: crate::detector::BoardLayout = crate::detector::BoardLayout { scale: 1.0, offset: 0.0, shift: -0.042, post: false };

    /// A tournament board's full read (real, 32:9 video): the second team's
    /// block, below the "VS", sits lower than the reference rows put it.
    const TOURNAMENT_NAMES: &[Row] = &[
        &[("COMBAT", 0.520, 0.159, 0.031, 0.014)],
        &[("SUPPORT", 0.577, 0.159, 0.034, 0.014)],
        &[("OBJECTIVE", 0.635, 0.159, 0.035, 0.014)],
        &[("PLAYER_ALPHA#0001", 0.161, 0.208, 0.104, 0.014)],
        &[("PLAYER_BRAVO#0002", 0.160, 0.249, 0.092, 0.014)],
        &[("PLAYER_CHARLIE#0003", 0.162, 0.412, 0.084, 0.014)],
        &[("PLAYER_DELTA#0004", 0.160, 0.453, 0.101, 0.014)],
        &[("330H", 0.161, 0.492, 0.020, 0.014), ("PLAYER_ECHO", 0.185, 0.492, 0.067, 0.014)],
        &[("TEJETSETTERS", 0.333, 0.817, 0.371, 0.107)],
    ];

    fn read(rows: &[Row]) -> Vec<OcrLine> {
        rows.iter().map(|r| OcrLine::from_words(r.iter().map(|&(t, x, y, w, h)| OcrWord { text: t.into(), x, y, w, h, rgb: None }).collect())).collect()
    }

    #[test]
    fn second_block_is_found_below_the_vs() {
        let prof = crate::hud::HudProfile::default_profile();
        let dy = measure_block_dy(&prof.def.rules, &read(TOURNAMENT_NAMES), BOARD);
        assert_eq!(dy[0], 0.0);
        assert!((dy[1] - 0.0085).abs() < 0.002, "{dy:?}");
        assert_eq!(dy[2], 0.0);
    }

    #[test]
    fn evenly_spaced_blocks_are_left_alone() {
        let prof = crate::hud::HudProfile::default_profile();
        let rows: Vec<Row> = [0.2145f32, 0.2552, 0.2959, 0.4097, 0.4504, 0.4911]
            .iter()
            .map(|&y| -> Row { Box::leak(Box::new([("PLAYERNAME#1234", 0.16, y - 0.007, 0.1, 0.014)])) })
            .collect();
        let mut all = TOURNAMENT_NAMES[..3].to_vec();
        all.extend(rows);
        assert_eq!(measure_block_dy(&prof.def.rules, &read(&all), BOARD), [0.0; 4]);
    }
}

//! Linux text recognition for `ocr`: the same `Ocr` API as Windows.Media.Ocr
//! (lines of words, each with a box in fractions of the full frame and its text
//! colour), on PaddleOCR (`ocr_paddle`, PP-OCR models on ONNX Runtime). The
//! shared preprocessing in `ocr` was tuned on Windows OCR; what the engine
//! needs differently (resolution, layout, slant) is decided there, per image.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Result;

use super::{Image, word_colour};
use crate::types::{OcrLine, OcrWord};

#[path = "ocr_paddle.rs"]
mod paddle;

/// A word as the engine found it, in pixels of the image it read.
#[derive(Debug, Clone)]
pub(crate) struct RawWord {
    pub text: String,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// Words of one line share this.
    pub line: usize,
    /// 0..100.
    pub conf: f32,
    /// Slant of the image's text (`dy/dx`): `y` follows it.
    pub slope: f32,
}

/// The engine's boxes hug the letters; the Windows engine's are the line's
/// height (ascent to descent), and the detector's size limits ("the bottom bar's
/// text is at least 2.2% tall") were measured on those: the same bar text is 1.7-1.9%
/// tall here against 2.9% there. Boxes are grown to match, about their middle.
const BOX_GROW: f32 = 1.5;

/// The killfeed is read for one thing: names. A line the recognizer is not
/// sure of there is a name caught mid-animation or over a busy background
/// (the pink "Blur" came out as "Bln", "40 FL", "EYLPS" in turn, one elim
/// each), and dropping it costs nothing: the row is read again a moment
/// later. None of the labelled killfeed crops loses a word at this.
const KILLFEED_MIN_CONF: f32 = 70.0;

pub struct Ocr {
    engine: RefCell<paddle::Paddle>,
    /// Words below this confidence are dropped (`FINALS_OCR_MIN_CONF`, for the bake-off).
    min_conf: f32,
}

impl Ocr {
    /// PaddleOCR reads the plain killfeed crop better than the team-ink
    /// version (80% vs 61% of words on the fixtures); team colours come from
    /// `word_colour` on the plain crop either way.
    pub const WANTS_INK_PASS: bool = false;

    /// Starts the engine. Without its models (or with models that are not the
    /// expected files) this is an error: there is no weaker fallback, a bad
    /// reading would make false kills.
    pub fn new() -> Result<Self> {
        let min_conf = std::env::var("FINALS_OCR_MIN_CONF").ok().and_then(|v| v.parse().ok()).unwrap_or(0.0);
        Ok(Self { engine: RefCell::new(paddle::Paddle::new()?), min_conf })
    }

    /// OCR `img`, which is a crop of the full frame at `rect` scaled by `scale`.
    /// Returned coordinates are fractions of the full frame.
    pub fn recognize(&self, img: &Image, rect: [f32; 4], scale: f32, full_w: u32, full_h: u32) -> Result<Vec<OcrLine>> {
        dump_input(img, rect, scale, full_w, full_h);
        if img.width == 0 || img.height == 0 || img.bgra.len() < (img.width * img.height * 4) as usize {
            return Ok(Vec::new());
        }
        let words = self.engine.borrow_mut().read(img, scale, is_whole_frame(img, rect, scale))?;
        let (fw, fh) = (full_w as f32, full_h as f32);
        let (ox, oy) = (rect[0] * fw, rect[1] * fh);
        let mut lines: Vec<(usize, Vec<OcrWord>)> = Vec::new();
        let min_conf = if is_killfeed(rect) { self.min_conf.max(KILLFEED_MIN_CONF) } else { self.min_conf };
        for w in words.into_iter().filter(|w| w.conf >= min_conf) {
            let rgb = word_colour(img, w.x, w.y, w.w, w.h);
            // The killfeed is drawn tilted: its rows rise to the right, so the
            // two halves of one row (killer, victim) sit at different heights
            // and would never group as one. Words are reported on the level,
            // about the middle of the image, as the rest of the pipeline reads
            // rows by height.
            let level = w.y - w.slope * (w.x + w.w / 2.0 - img.width as f32 / 2.0);
            let word = OcrWord {
                text: w.text,
                x: (ox + w.x / scale) / fw,
                y: (oy + (level - w.h * (BOX_GROW - 1.0) / 2.0) / scale) / fh,
                w: (w.w / scale) / fw,
                h: (w.h * BOX_GROW / scale) / fh,
                rgb,
            };
            match lines.last_mut() {
                Some((l, ws)) if *l == w.line => ws.push(word),
                _ => lines.push((w.line, vec![word])),
            }
        }
        Ok(lines.into_iter().map(|(_, ws)| OcrLine::from_words(ws)).collect())
    }
}

/// The killfeed crop (top right of the frame), as `hud_profile.json` places it.
fn is_killfeed(rect: [f32; 4]) -> bool {
    rect[0] >= 0.6 && rect[1] <= 0.03 && rect[3] <= 0.3
}

/// The full-screen read: the prepared frame itself (the reference size), not a
/// crop, the scoreboard mosaic or the overlay strip, which also pass a full rect.
fn is_whole_frame(img: &Image, rect: [f32; 4], scale: f32) -> bool {
    rect == [0.0, 0.0, 1.0, 1.0] && scale == 1.0 && img.width == crate::ocr::REF_W && img.height == crate::ocr::REF_H
}

static DUMP_SEQ: AtomicUsize = AtomicUsize::new(0);

/// `FR_DUMP_OCR=<dir>`: save every image an engine is given (PNG plus the call's
/// rect/scale), numbered in order. For building the OCR fixtures.
fn dump_input(img: &Image, rect: [f32; 4], scale: f32, full_w: u32, full_h: u32) {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    let Some(dir) = DIR.get_or_init(|| std::env::var_os("FR_DUMP_OCR").map(PathBuf::from)) else { return };
    let n = DUMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let rgb: Vec<u8> = img.bgra.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0]]).collect();
    if let Some(buf) = image::RgbImage::from_raw(img.width, img.height, rgb) {
        let _ = buf.save(dir.join(format!("{n:05}.png")));
        let meta = serde_json::json!({ "rect": rect, "scale": scale, "full_w": full_w, "full_h": full_h });
        let _ = std::fs::write(dir.join(format!("{n:05}.json")), meta.to_string());
    }
}

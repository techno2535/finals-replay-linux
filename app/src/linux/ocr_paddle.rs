//! PaddleOCR (PP-OCR) on ONNX Runtime: a DB text detector finds lines, a CTC
//! recognizer reads them. The recognizer's time steps say where each character
//! is, which gives the word boxes the `Ocr` API promises.
//!
//! What keeps it cheap (the app reads several regions a second next to a game):
//! the detector sees the crop at the game's own resolution (the shared
//! preprocessing enlarges crops for Windows OCR; the recognizer still reads
//! the enlarged pixels), and the lines of one image are recognized in batches.
//! Slanted text (the killfeed is drawn in perspective) is straightened: the
//! detector's own blobs give the slant, lines are cut out along it.
//!
//! # Models
//!
//! They ship with the app and are looked up in `$FINALS_OCR_MODELS`, else
//! `/usr/share/finals-replay/ocr-models` (where the distro package puts them,
//! used when it has `det.onnx`), else `<cache dir>/FinalsReplay/ocr-models`. Each file's SHA-256 is checked once
//! when the engine starts. Sources of the files:
//!
//! * `det.onnx`, PP-OCRv4 mobile detector (ch_PP-OCRv4_det_infer.onnx),
//!   <https://huggingface.co/SWHL/RapidOCR/resolve/main/PP-OCRv4/ch_PP-OCRv4_det_infer.onnx>,
//!   SHA-256 `d2a7720d45a54257208b1e13e36a8479894cb74155a5efe29462512d42f49da9`;
//! * `rec.onnx`, PP-OCRv5 English mobile recognizer,
//!   <https://huggingface.co/monkt/paddleocr-onnx/resolve/main/languages/english/rec.onnx>,
//!   SHA-256 `4e16deb22c4da6468bdca539b2cd3c8687825538b67109177c47d359ab994cd7`;
//! * `dict.txt`, its character list (one per line),
//!   <https://huggingface.co/monkt/paddleocr-onnx/resolve/main/languages/english/dict.txt>,
//!   SHA-256 `e025a66d31f327ba0c232e03f407ae8d105e1e709e7ccb3f408aa778c24e70d6`.

use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use ort::session::Session;
use ort::session::builder::GraphOptimizationLevel;
use ort::value::TensorRef;
use sha2::{Digest, Sha256};

use super::RawWord;
use crate::ocr::Image;

const DET_SHA256: &str = "d2a7720d45a54257208b1e13e36a8479894cb74155a5efe29462512d42f49da9";
const REC_SHA256: &str = "4e16deb22c4da6468bdca539b2cd3c8687825538b67109177c47d359ab994cd7";
const DICT_SHA256: &str = "e025a66d31f327ba0c232e03f407ae8d105e1e709e7ccb3f408aa778c24e70d6";

fn oe(e: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("{e}")
}

/// Recognizer input height; its width follows the line's aspect.
const RH: u32 = 48;
/// Longest recognizer input.
const MAX_RW: u32 = 3200;
/// Lines whose widths differ by less than this share a batch (padded to the widest).
const BATCH_RATIO: f32 = 1.3;
const BATCH_MAX: usize = 8;
/// Slants below this are straight text.
const MIN_SLOPE: f32 = 0.05;

pub struct Paddle {
    det: Session,
    /// The same detector without an arena, for reads over `det_pixels` (`FINALS_OCR_LOWMEM`).
    det_big: Option<Session>,
    rec: Session,
    dict: Vec<String>,
    tune: Tune,
    /// Input buffers, kept between reads.
    det_buf: Vec<f32>,
    rec_buf: Vec<f32>,
}

/// Knobs; the environment overrides are read once, for the bake-off.
struct Tune {
    thresh: f32,
    unclip: f32,
    merge: f32,
    /// The detector sees the crop at the game's resolution times this.
    det_scale: f32,
    /// ...and at most this many pixels on the long side.
    det_max: f32,
    batch: usize,
    slant: bool,
    min_slope: f32,
    /// Pixels the detector may look at.
    det_pixels: f32,
    /// ...for a text-dense full-screen read (`dense_lines` or more lines found
    /// with `det_pixels`).
    det_pixels_whole: f32,
    dense_lines: usize,
    min_mean: f32,
    /// Blank time steps between letters that split a word.
    split: f32,
}

/// (x0, y0, x1, y1) in image pixels.
type Box4 = [f32; 4];

/// A text line: the text's own box, and the same grown to read it from. With a
/// slanted image the boxes are in straightened coordinates (`y - slope * x`).
#[derive(Clone, Copy)]
struct TextLine {
    tight: Box4,
    wide: Box4,
}

/// Where the package installs the models.
const SYSTEM_MODELS: &str = "/usr/share/finals-replay/ocr-models";

fn models_dir() -> PathBuf {
    pick_models_dir(std::env::var_os("FINALS_OCR_MODELS").map(PathBuf::from), Path::new(SYSTEM_MODELS), dirs::cache_dir().unwrap_or_else(|| PathBuf::from(".")).join("FinalsReplay").join("ocr-models"))
}

/// The override if set, else the packaged folder if it holds the detector,
/// else the per-user cache folder.
fn pick_models_dir(env: Option<PathBuf>, system: &Path, user: PathBuf) -> PathBuf {
    env.unwrap_or_else(|| if system.join("det.onnx").is_file() { system.to_path_buf() } else { user })
}

fn env_f32(k: &str, d: f32) -> f32 {
    std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A model file's bytes, checked against its published SHA-256.
fn verified(dir: &Path, name: &str, sha256: &str) -> Result<Vec<u8>> {
    let p = dir.join(name);
    let bytes = std::fs::read(&p).map_err(|e| anyhow!("OCR model {} is missing or unreadable ({e}); the app package ships it, or set FINALS_OCR_MODELS to the folder that has det.onnx, rec.onnx and dict.txt", p.display()))?;
    let got = hex(&Sha256::digest(&bytes));
    if got != sha256 {
        return Err(anyhow!("OCR model {} is not the expected file (SHA-256 {got}, expected {sha256})", p.display()));
    }
    Ok(bytes)
}

/// ONNX Runtime allows one environment per process (a second `build()` is an
/// error, even after the first was dropped), so every recogniser shares it
/// (`hud-replay vod --threads N` makes one per reader thread).
fn environment() -> Result<ort::environment::Environment> {
    static ENV: std::sync::Mutex<Option<ort::environment::Environment>> = std::sync::Mutex::new(None);
    let mut g = ENV.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(e) = g.as_ref() {
        return Ok(e.clone());
    }
    let e = ort::init().with_name("finals-replay").build().map_err(oe)?;
    *g = Some(e.clone());
    Ok(e)
}

impl Paddle {
    pub fn new() -> Result<Self> {
        let dir = models_dir();
        let det_bytes = verified(&dir, "det.onnx", DET_SHA256)?;
        let rec_bytes = verified(&dir, "rec.onnx", REC_SHA256)?;
        let dict = String::from_utf8(verified(&dir, "dict.txt", DICT_SHA256)?).map_err(oe)?;
        let dict: Vec<String> = dict.lines().map(|l| l.trim_end_matches('\r').to_string()).collect();
        let env = environment()?;
        let threads = env_f32("FINALS_OCR_THREADS", 1.0).max(1.0) as usize;
        // ONNX Runtime's memory-pattern planner keeps a plan (and its buffers)
        // for every input shape it has seen, and every read here has its own
        // shape: off, it holds ~340 MB less after a few minutes, at no
        // measurable CPU. The arena keeps the largest block it ever needed;
        // the detector's activations on a whole full-size frame run to several
        // hundred MB, so after one such pass the process stays near 1 GB
        // (bounded: it levelled off at 1.0 GB over 35 min of play). Without
        // the arena plain malloc gives that memory back after each pass, which
        // holds the process near 450 MB but costs about 10% more CPU in the
        // reader (fresh pages are mapped and zeroed per pass), so it is opt-in:
        // `FINALS_OCR_LOWMEM=1` gives the full-size reads an arena-less copy
        // of the detector.
        let load = |bytes: &[u8], what: &str, arena: bool| -> Result<Session> {
            Session::builder(&env)
                .map_err(oe)?
                .with_execution_providers([ort::ep::CPU::default().with_arena_allocator(arena).build()])
                .map_err(oe)?
                .with_memory_pattern(false)
                .map_err(oe)?
                .with_optimization_level(GraphOptimizationLevel::All)
                .map_err(oe)?
                .with_intra_threads(threads)
                .map_err(oe)?
                .with_inter_threads(1)
                .map_err(oe)?
                .commit_from_memory(bytes)
                .map_err(|e| anyhow!("OCR {what} model: {e}"))
        };
        Ok(Self {
            det: load(&det_bytes, "detector", true)?,
            det_big: if env_f32("FINALS_OCR_LOWMEM", 0.0) > 0.0 { Some(load(&det_bytes, "detector", false)?) } else { None },
            rec: load(&rec_bytes, "recognizer", true)?,
            dict,
            tune: Tune {
                thresh: env_f32("FINALS_PADDLE_THRESH", 0.3),
                unclip: env_f32("FINALS_PADDLE_UNCLIP", 1.6),
                merge: env_f32("FINALS_PADDLE_MERGE", 1.0),
                det_scale: env_f32("FINALS_PADDLE_DETSCALE", 2.0).clamp(0.2, 4.0),
                det_max: env_f32("FINALS_PADDLE_DETMAX", 2560.0),
                batch: env_f32("FINALS_PADDLE_BATCH", BATCH_MAX as f32) as usize,
                slant: env_f32("FINALS_PADDLE_SLANT", 1.0) > 0.0,
                min_slope: env_f32("FINALS_PADDLE_MINSLOPE", MIN_SLOPE),
                det_pixels: env_f32("FINALS_PADDLE_DETPIX", 300_000.0),
                det_pixels_whole: env_f32("FINALS_PADDLE_DETPIX_WHOLE", 2_400_000.0),
                dense_lines: env_f32("FINALS_PADDLE_DENSE", 14.0) as usize,
                min_mean: env_f32("FINALS_PADDLE_MINMEAN", 0.5),
                split: env_f32("FINALS_PADDLE_SPLIT", 4.0),
            },
            det_buf: Vec::new(),
            rec_buf: Vec::new(),
        })
    }

    /// `img` is a crop that was enlarged by `scale` (1 = the game's pixels).
    ///
    /// `whole` is the full-screen read. It is the one that has to find small
    /// text anywhere (menus, results, the scoreboard), which the detector's
    /// pixel cap hides; but most of the time the screen is the game, and a
    /// full-size pass over it costs several times the cheap reads together.
    /// So it is read capped first, and again at full size only when that finds
    /// a text-dense screen (a HUD alone gives a handful of lines).
    pub fn read(&mut self, img: &Image, scale: f32, whole: bool) -> Result<Vec<RawWord>> {
        let (mut lines, mut slope) = self.detect(img, scale, self.tune.det_pixels)?;
        if whole && lines.len() >= self.tune.dense_lines {
            (lines, slope) = self.detect(img, scale, self.tune.det_pixels_whole)?;
        }
        self.recognize(img, &lines, slope)
    }

    /// Text lines of the image, top to bottom, and the slant of the text (`dy/dx`).
    fn detect(&mut self, img: &Image, scale: f32, pixels: f32) -> Result<(Vec<TextLine>, f32)> {
        let (w, h) = (img.width as usize, img.height as usize);
        // Game resolution, capped; padded to the multiple of 32 the network needs.
        let s = (self.tune.det_scale / scale.max(0.1)).min(self.tune.det_max / w.max(h) as f32).min((pixels / (w * h) as f32).sqrt()).min(1.0);
        let (sw, sh) = (((w as f32 * s).round() as usize).max(1), ((h as f32 * s).round() as usize).max(1));
        let (pw, ph) = (sw.div_ceil(32) * 32, sh.div_ceil(32) * 32);
        let mut data = std::mem::take(&mut self.det_buf);
        data.clear();
        data.resize(3 * pw * ph, 0.0);
        sample(img, [0.0, 0.0], [w as f32 / sw as f32, h as f32 / sh as f32], 0.0, [pw, ph], [sw, sh], |i, [b, g, r]| {
            for (c, v) in [r, g, b].into_iter().enumerate() {
                data[c * pw * ph + i] = v / 127.5 - 1.0;
            }
        });
        let t = TensorRef::from_array_view(([1i64, 3, ph as i64, pw as i64], &data[..])).map_err(oe)?;
        let det = match &mut self.det_big {
            Some(big) if pixels > self.tune.det_pixels => big,
            _ => &mut self.det,
        };
        let outs = det.run(ort::inputs![t]).map_err(oe)?;
        let (shape, prob) = outs[0].try_extract_tensor::<f32>().map_err(oe)?;
        if shape.len() < 2 || prob.len() < pw * ph {
            return Err(anyhow!("OCR detector: unexpected output {shape:?}"));
        }
        let comps = components(prob, pw, ph, self.tune.thresh, self.tune.min_mean, sw, sh);
        drop(outs);
        self.det_buf = data;
        let slope = if self.tune.slant { page_slope(&comps, self.tune.min_slope) } else { 0.0 };
        let mut boxes: Vec<TextLine> = comps.iter().map(|c| c.line(slope, self.tune.unclip)).collect();
        for l in &mut boxes {
            for b in [&mut l.tight, &mut l.wide] {
                for v in b.iter_mut() {
                    *v /= s;
                }
            }
            // Straightened coordinates run from -slope * w to h.
            let (lo, hi) = (slope.min(0.0) * w as f32, h as f32 + slope.max(0.0) * w as f32);
            for b in [&mut l.tight, &mut l.wide] {
                b[0] = b[0].clamp(0.0, w as f32);
                b[2] = b[2].clamp(0.0, w as f32);
                b[1] = b[1].clamp(lo, hi);
                b[3] = b[3].clamp(lo, hi);
            }
        }
        boxes.retain(|l| l.tight[2] - l.tight[0] >= 3.0 && l.tight[3] - l.tight[1] >= 3.0);
        Ok((merge_rows(boxes, self.tune.merge), slope))
    }

    /// Reads the lines (batched by width) and returns their words in line order.
    fn recognize(&mut self, img: &Image, lines: &[TextLine], slope: f32) -> Result<Vec<RawWord>> {
        // (line, recognizer width) of the lines worth reading, narrowest first.
        let mut jobs: Vec<(usize, u32)> = lines
            .iter()
            .enumerate()
            .filter_map(|(i, l)| {
                let (bw, bh) = (l.wide[2] - l.wide[0], l.wide[3] - l.wide[1]);
                (bw >= 2.0 && bh >= 2.0).then(|| (i, ((RH as f32 * bw / bh).ceil() as u32).clamp(32, MAX_RW)))
            })
            .collect();
        jobs.sort_by_key(|j| j.1);
        let mut out = Vec::new();
        let mut i = 0;
        while i < jobs.len() {
            let mut j = i + 1;
            while j < jobs.len() && j - i < self.tune.batch && jobs[j].1 as f32 <= jobs[i].1 as f32 * BATCH_RATIO {
                j += 1;
            }
            self.run_batch(img, lines, &jobs[i..j], slope, &mut out)?;
            i = j;
        }
        out.sort_by(|a: &RawWord, b: &RawWord| (a.line, a.x).partial_cmp(&(b.line, b.x)).unwrap_or(std::cmp::Ordering::Equal));
        Ok(out)
    }

    fn run_batch(&mut self, img: &Image, lines: &[TextLine], batch: &[(usize, u32)], slope: f32, out: &mut Vec<RawWord>) -> Result<()> {
        let maxw = batch.iter().map(|j| j.1).max().unwrap_or(32) as usize;
        let n = RH as usize * maxw;
        let mut data = std::mem::take(&mut self.rec_buf);
        data.clear();
        // Padding is zero: mid-grey after normalising.
        data.resize(3 * n * batch.len(), 0.0);
        for (k, &(li, rw)) in batch.iter().enumerate() {
            let [x0, y0, x1, y1] = lines[li].wide;
            let base = 3 * n * k;
            // BGR, as the model was trained on.
            sample(img, [x0, y0], [(x1 - x0) / rw as f32, (y1 - y0) / RH as f32], slope, [rw as usize, RH as usize], [rw as usize, RH as usize], |i, px| {
                let (y, x) = (i / rw as usize, i % rw as usize);
                for (c, v) in px.into_iter().enumerate() {
                    data[base + c * n + y * maxw + x] = v / 127.5 - 1.0;
                }
            });
        }
        let t = TensorRef::from_array_view(([batch.len() as i64, 3, RH as i64, maxw as i64], &data[..])).map_err(oe)?;
        let outs = self.rec.run(ort::inputs![t]).map_err(oe)?;
        let (shape, logits) = outs[0].try_extract_tensor::<f32>().map_err(oe)?;
        if shape.len() != 3 || shape[0] as usize != batch.len() {
            return Err(anyhow!("OCR recognizer: unexpected output {shape:?}"));
        }
        let (steps, classes) = (shape[1] as usize, shape[2] as usize);
        let ctc = Ctc { dict: &self.dict, split: self.tune.split, slope };
        for (k, &(li, rw)) in batch.iter().enumerate() {
            let line = &lines[li];
            // Input pixels per time step; the steps past the line's own width are padding.
            let px = maxw as f32 / steps as f32;
            let real = ((rw as f32 / px).ceil() as usize).min(steps);
            let rows = &logits[k * steps * classes..(k * steps + real) * classes];
            ctc.words(rows, real, classes, line, li, out);
        }
        drop(outs);
        self.rec_buf = data;
        Ok(())
    }
}

/// Greedy CTC decode of one line into words.
struct Ctc<'a> {
    dict: &'a [String],
    /// Blank time steps between letters that split a word.
    split: f32,
    /// Slant of the image's text, to put boxes back in image coordinates.
    slope: f32,
}

impl Ctc<'_> {
    fn words(&self, rows: &[f32], steps: usize, classes: usize, l: &TextLine, line: usize, out: &mut Vec<RawWord>) {
        // (class, first step, last step, probability) per character.
        let mut chars: Vec<(usize, usize, usize, f32)> = Vec::new();
        let mut prev = 0usize;
        let (mut sum, mut cnt) = (0f32, 0f32);
        for t in 0..steps {
            let row = &rows[t * classes..(t + 1) * classes];
            let (best, p) = row.iter().enumerate().fold((0, f32::MIN), |a, (i, v)| if *v > a.1 { (i, *v) } else { a });
            if best != 0 {
                match chars.last_mut() {
                    Some(c) if best == prev && c.2 + 1 == t => c.2 = t,
                    _ => chars.push((best, t, t, p)),
                }
                sum += p;
                cnt += 1.0;
            }
            prev = best;
        }
        if chars.is_empty() {
            return;
        }
        let conf = if cnt > 0.0 { 100.0 * sum / cnt } else { 0.0 };
        let [x0, _, x1, _] = l.wide;
        let bw = x1 - x0;
        let step = bw / steps as f32;
        // Class 0 is the blank; the last class is the space.
        let glyph = |i: usize| -> &str { self.dict.get(i - 1).map(String::as_str).unwrap_or(" ") };
        // Words split at spaces, each from its first to its last character.
        let mut cleaned: Vec<(String, usize, usize)> = Vec::new();
        let mut cur: Option<(String, usize, usize)> = None;
        for (cls, t0, t1, _) in &chars {
            let g = glyph(*cls);
            if g.trim().is_empty() {
                cleaned.extend(cur.take());
                continue;
            }
            // A wide blank between letters is a word break the recognizer did not
            // write (a club tag's box touching the name beside it).
            if cur.as_ref().is_some_and(|c| (*t0 as f32 - c.2 as f32) > self.split) {
                cleaned.extend(cur.take());
            }
            match cur.as_mut() {
                Some(c) => {
                    c.0.push_str(g);
                    c.2 = *t1;
                }
                None => cur = Some((g.to_string(), *t0, *t1)),
            }
        }
        cleaned.extend(cur);
        let (ty0, th) = (l.tight[1], l.tight[3] - l.tight[1]);
        for (text, t0, t1) in cleaned {
            // A character's peak can fall anywhere in its span: give each edge
            // a step and a half.
            let a = ((t0 as f32 + 0.5) * step - 1.5 * step).max(0.0);
            let z = (((t1 as f32 + 0.5) * step) + 1.5 * step).min(bw);
            let (wx, ww) = (x0 + a, (z - a).max(1.0));
            let cx = wx + ww / 2.0;
            // Back from straightened to image coordinates.
            let y = ty0 + self.slope * cx;
            out.push(RawWord { text, x: wx, y, w: ww, h: th, line, conf, slope: self.slope });
        }
    }
}

/// Calls `put(index, [b, g, r])` for each pixel of an `ow` x `oh` raster whose
/// top-left is (`x0`, `y0`) of the (straightened) image, `step` source pixels
/// per raster pixel, rows following the text's `shear`. Averaged when shrinking,
/// bilinear otherwise. Only the first `fill` x `fh` pixels are read; the rest
/// of the raster repeats the last row and column.
fn sample(img: &Image, origin: [f32; 2], step: [f32; 2], shear: f32, raster: [usize; 2], fill: [usize; 2], mut put: impl FnMut(usize, [f32; 3])) {
    let (w, h) = (img.width as i64, img.height as i64);
    let stride = img.width as usize * 4;
    let src = &img.bgra;
    let at = |x: i64, y: i64, c: usize| src[y.clamp(0, h - 1) as usize * stride + x.clamp(0, w - 1) as usize * 4 + c] as f32;
    let (nx, ny) = (step[0].floor().max(1.0) as i64, step[1].floor().max(1.0) as i64);
    let shrink = step[0] > 1.5 || step[1] > 1.5;
    for oy in 0..raster[1] {
        let ry = oy.min(fill[1] - 1);
        for ox in 0..raster[0] {
            let rx = ox.min(fill[0] - 1);
            let cx = origin[0] + (rx as f32 + 0.5) * step[0];
            let cy = origin[1] + (ry as f32 + 0.5) * step[1] + shear * cx;
            let mut px = [0f32; 3];
            if shrink {
                let (xa, ya) = ((cx - nx as f32 / 2.0).round() as i64, (cy - ny as f32 / 2.0).round() as i64);
                for (c, v) in px.iter_mut().enumerate() {
                    let mut sum = 0.0;
                    for y in ya..ya + ny {
                        for x in xa..xa + nx {
                            sum += at(x, y, c);
                        }
                    }
                    *v = sum / (nx * ny) as f32;
                }
            } else {
                let (fx, fy) = (cx - 0.5, cy - 0.5);
                let (xf, yf) = (fx.floor(), fy.floor());
                let (tx, ty) = (fx - xf, fy - yf);
                let (xa, ya) = (xf as i64, yf as i64);
                for (c, v) in px.iter_mut().enumerate() {
                    let top = at(xa, ya, c) * (1.0 - tx) + at(xa + 1, ya, c) * tx;
                    let bot = at(xa, ya + 1, c) * (1.0 - tx) + at(xa + 1, ya + 1, c) * tx;
                    *v = top * (1.0 - ty) + bot * ty;
                }
            }
            put(oy * raster[0] + ox, px);
        }
    }
}

/// A connected region of the probability map above the threshold.
struct Comp {
    /// Pixel (x, y) of each member, in the map's pixels.
    pts: Vec<(u16, u16)>,
}

impl Comp {
    /// The text's slant, `dy/dx`, by least squares over its pixels.
    fn slope(&self) -> Option<f32> {
        let n = self.pts.len() as f64;
        let (mut sx, mut sy, mut sxx, mut sxy) = (0f64, 0f64, 0f64, 0f64);
        for &(x, y) in &self.pts {
            let (x, y) = (x as f64, y as f64);
            sx += x;
            sy += y;
            sxx += x * x;
            sxy += x * y;
        }
        let var = n * sxx - sx * sx;
        (var > 1.0).then(|| ((n * sxy - sx * sy) / var) as f32)
    }

    /// The region as DB's "unclip" gives it: the text kernel grown by
    /// area * ratio / perimeter, measured along `slope`.
    fn line(&self, slope: f32, unclip: f32) -> TextLine {
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for &(x, y) in &self.pts {
            let (cx, cy) = (x as f32 + 0.5, y as f32 + 0.5);
            let sy = cy - slope * cx;
            x0 = x0.min(cx - 0.5);
            x1 = x1.max(cx + 0.5);
            y0 = y0.min(sy - 0.5);
            y1 = y1.max(sy + 0.5);
        }
        let (bw, bh) = (x1 - x0, y1 - y0);
        let d = bw * bh * unclip / (2.0 * (bw + bh));
        TextLine { tight: [x0, y0, x1, y1], wide: [x0 - d, y0 - d, x1 + d, y1 + d] }
    }
}

/// The slant shared by the image's text: the median over its long regions,
/// or 0 when that is too small to matter.
fn page_slope(comps: &[Comp], min_slope: f32) -> f32 {
    let mut s: Vec<f32> = comps
        .iter()
        .filter(|c| c.pts.len() >= 40)
        .filter_map(|c| {
            let (x0, x1) = c.pts.iter().fold((u16::MAX, 0), |a, p| (a.0.min(p.0), a.1.max(p.0)));
            let (y0, y1) = c.pts.iter().fold((u16::MAX, 0), |a, p| (a.0.min(p.1), a.1.max(p.1)));
            // Long enough to tell a slant from the shape of its letters.
            (x1 - x0 >= 3 * (y1 - y0 + 1)).then(|| c.slope()).flatten()
        })
        .collect();
    if s.is_empty() {
        return 0.0;
    }
    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let m = s[s.len() / 2];
    if m.abs() < min_slope { 0.0 } else { m.clamp(-0.5, 0.5) }
}

/// Connected regions of the map above `thresh` (the unpadded `w` x `h` part).
fn components(prob: &[f32], pw: usize, ph: usize, thresh: f32, min_mean: f32, w: usize, h: usize) -> Vec<Comp> {
    let mut seen = vec![false; pw * ph];
    let mut out = Vec::new();
    let mut stack = Vec::new();
    for sy in 0..h.min(ph) {
        for sx in 0..w.min(pw) {
            let i = sy * pw + sx;
            if seen[i] || prob[i] <= thresh {
                continue;
            }
            let mut pts = Vec::new();
            let mut sum = 0f32;
            seen[i] = true;
            stack.push((sx, sy));
            while let Some((x, y)) = stack.pop() {
                sum += prob[y * pw + x];
                pts.push((x as u16, y as u16));
                for (nx, ny) in [(x.wrapping_sub(1), y), (x + 1, y), (x, y.wrapping_sub(1)), (x, y + 1)] {
                    if nx < w && ny < h {
                        let j = ny * pw + nx;
                        if !seen[j] && prob[j] > thresh {
                            seen[j] = true;
                            stack.push((nx, ny));
                        }
                    }
                }
            }
            if pts.len() >= 6 && sum / pts.len() as f32 >= min_mean {
                out.push(Comp { pts });
            }
        }
    }
    out
}

/// Joins boxes that sit on one row with a gap of at most `gap` line heights
/// (one text line the detector split at a wide space), then orders them top to bottom.
fn merge_rows(mut boxes: Vec<TextLine>, gap: f32) -> Vec<TextLine> {
    let cmp = |a: &f32, b: &f32| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal);
    boxes.sort_by(|a, b| cmp(&a.tight[0], &b.tight[0]));
    let union = |r: Box4, b: Box4| [r[0].min(b[0]), r[1].min(b[1]), r[2].max(b[2]), r[3].max(b[3])];
    let mut rows: Vec<TextLine> = Vec::new();
    for b in boxes {
        let hb = b.tight[3] - b.tight[1];
        let hit = rows.iter_mut().find(|r| {
            let overlap = (r.tight[3].min(b.tight[3]) - r.tight[1].max(b.tight[1])) / (r.tight[3] - r.tight[1]).min(hb).max(1.0);
            overlap > 0.5 && b.tight[0] - r.tight[2] <= gap * hb
        });
        match hit {
            Some(r) => *r = TextLine { tight: union(r.tight, b.tight), wide: union(r.wide, b.wide) },
            None => rows.push(b),
        }
    }
    rows.sort_by(|a, b| cmp(&(a.tight[1] + a.tight[3]), &(b.tight[1] + b.tight[3])));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A map with a bar of text-like probability, rising to the right by `slope`.
    fn bar(w: usize, h: usize, slope: f32) -> Vec<f32> {
        let mut m = vec![0f32; w * h];
        for x in 10..w - 10 {
            let cy = 40.0 + slope * x as f32;
            for y in (cy as usize - 4)..(cy as usize + 4) {
                m[y * w + x] = 0.9;
            }
        }
        m
    }

    #[test]
    fn slant_is_measured_from_the_detector_map() {
        let (w, h) = (256, 96);
        let comps = components(&bar(w, h, -0.1), w, h, 0.3, 0.5, w, h);
        assert_eq!(comps.len(), 1);
        let s = page_slope(&comps, MIN_SLOPE);
        assert!((s + 0.1).abs() < 0.01, "{s}");
        // The straightened box is a thin bar again, not a parallelogram's bounding box.
        let l = comps[0].line(s, 0.0);
        assert!(l.tight[3] - l.tight[1] < 12.0, "{:?}", l.tight);
    }

    #[test]
    fn straight_text_is_left_alone() {
        let (w, h) = (256, 96);
        let comps = components(&bar(w, h, -0.02), w, h, 0.3, 0.5, w, h);
        assert_eq!(page_slope(&comps, MIN_SLOPE), 0.0);
    }

    #[test]
    fn rows_join_across_a_small_gap_only() {
        let b = |x0: f32, x1: f32| TextLine { tight: [x0, 0.0, x1, 10.0], wide: [x0, 0.0, x1, 10.0] };
        assert_eq!(merge_rows(vec![b(0.0, 20.0), b(25.0, 50.0)], 1.0).len(), 1);
        assert_eq!(merge_rows(vec![b(0.0, 20.0), b(60.0, 80.0)], 1.0).len(), 2);
    }

    #[test]
    fn models_come_from_the_override_then_the_package_then_the_user_cache() {
        let sys = std::env::temp_dir().join(format!("frl-ocr-sys-{}", std::process::id()));
        std::fs::create_dir_all(&sys).unwrap();
        let user = PathBuf::from("/user/cache");
        assert_eq!(pick_models_dir(None, &sys, user.clone()), user);
        std::fs::write(sys.join("det.onnx"), b"x").unwrap();
        assert_eq!(pick_models_dir(None, &sys, user.clone()), sys);
        assert_eq!(pick_models_dir(Some("/env".into()), &sys, user), PathBuf::from("/env"));
        std::fs::remove_dir_all(&sys).unwrap();
    }

    #[test]
    fn a_missing_or_wrong_model_is_a_clear_error() {
        let dir = std::env::temp_dir().join(format!("frl-ocr-models-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let e = verified(&dir, "det.onnx", DET_SHA256).unwrap_err().to_string();
        assert!(e.contains("det.onnx") && e.contains("FINALS_OCR_MODELS"), "{e}");
        std::fs::write(dir.join("det.onnx"), b"not a model").unwrap();
        let e = verified(&dir, "det.onnx", DET_SHA256).unwrap_err().to_string();
        assert!(e.contains("not the expected file"), "{e}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_wide_blank_between_letters_splits_the_word() {
        // classes: 0 blank, 1 'a', 2 'b'; steps: a . . . . . b
        let dict = vec!["a".to_string(), "b".to_string()];
        let mut rows = vec![0f32; 7 * 3];
        for t in 0..7 {
            let class = match t {
                0 => 1,
                6 => 2,
                _ => 0,
            };
            rows[t * 3 + class] = 0.9;
        }
        let l = TextLine { tight: [0.0, 0.0, 70.0, 10.0], wide: [0.0, 0.0, 70.0, 10.0] };
        let mut out = Vec::new();
        Ctc { dict: &dict, split: 4.0, slope: 0.0 }.words(&rows, 7, 3, &l, 0, &mut out);
        assert_eq!(out.iter().map(|w| w.text.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        out.clear();
        Ctc { dict: &dict, split: 1e9, slope: 0.0 }.words(&rows, 7, 3, &l, 0, &mut out);
        assert_eq!(out.iter().map(|w| w.text.as_str()).collect::<Vec<_>>(), ["ab"]);
    }
}

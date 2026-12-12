//! Post-game alignment of the player's deaths to the footage.
//!
//! While playing, OCR runs every second or two (less when the game is busy),
//! so a death is logged whenever the death screen or killfeed row was first
//! *read*, which can be several seconds late. The death screen's red banner
//! along the bottom of the screen ("RESPAWN AVAILABLE IN" / "TEAM RESPAWNING
//! IN") appears the moment you're eliminated, so after the game we decode the
//! footage just before each logged death and move the death to the first frame
//! that shows the banner. It's only pixels, no OCR, and only a few seconds
//! of video per death.

use crate::session::{ChunkRef, EventKind, EventStatus, Session};
#[cfg(windows)]
use anyhow::{Context, anyhow};
use anyhow::Result;
#[cfg(windows)]
use std::path::Path;
use std::path::PathBuf;
#[cfg(windows)]
use windows::Win32::Media::MediaFoundation::*;
#[cfg(windows)]
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
#[cfg(windows)]
use windows::core::{GUID, HSTRING};

/// How far before the logged time to look for the banner's first frame.
const LOOK_BACK_MS: i64 = 12_000;
/// How far after the logged time the banner may first show (a killfeed row
/// can be read just before the screen changes).
const LOOK_AHEAD_MS: i64 = 3_000;
/// Gaps shorter than this inside the banner (it blinks out for ~0.5 s as the
/// killer card slides in) don't end it.
const GAP_TOLERANCE_MS: i64 = 1_000;

/// Bump when the alignment rules change, so older reports are re-aligned.
pub const ALIGN_VERSION: u32 = 1;

/// Does this frame show the red death banner along the bottom? Checked on
/// two rows, avoiding the "Space Watch Replay" box on the left and the
/// countdown text in the middle. The scoreboard darkens it but keeps the hue,
/// so this goes by the colour's balance rather than its brightness.
/// `rgb(x, y)` reads a pixel.
pub fn has_death_banner(width: usize, height: usize, rgb: impl Fn(usize, usize) -> Option<(f32, f32, f32)>) -> bool {
    banner_fraction(width, height, rgb) >= 0.85
}

/// Share of the sampled bottom pixels that are banner red.
pub fn banner_fraction(width: usize, height: usize, rgb: impl Fn(usize, usize) -> Option<(f32, f32, f32)>) -> f32 {
    banner_fraction_in(&crate::layout::HudLayout::default(), width, height, rgb)
}

/// `banner_fraction` on a frame of the game's layout: the banner is HUD,
/// pinned along the bottom (places are of the 16:9 reference).
pub fn banner_fraction_in(layout: &crate::layout::HudLayout, width: usize, height: usize, rgb: impl Fn(usize, usize) -> Option<(f32, f32, f32)>) -> f32 {
    let g = crate::layout::Geometry::new(&crate::layout::for_frame(*layout, width as u32, height as u32), width as u32, height as u32);
    let at = |fx: f32, fy: f32| g.point([fx, fy], Some([0.5, 1.0]));
    let mut red = 0usize;
    let mut total = 0usize;
    for fy in [0.955f32, 0.975] {
        let y = ((height as f32 * at(0.5, fy)[1]) as usize).min(height.saturating_sub(1));
        for (a, b) in [(0.20f32, 0.31f32), (0.68, 0.96)] {
            let (x0, x1) = ((width as f32 * at(a, fy)[0]).max(0.0) as usize, ((width as f32 * at(b, fy)[0]) as usize).min(width));
            for x in (x0..x1).step_by(4) {
                let Some((r, g, b)) = rgb(x, y) else { continue };
                total += 1;
                if r > 60.0 && r > g * 2.2 && r > b * 1.7 {
                    red += 1;
                }
            }
        }
    }
    if total == 0 { 0.0 } else { red as f32 / total as f32 }
}

/// One decoded NV12 frame, read pixel by pixel.
pub(crate) struct FrameView<'a> {
    pub w: usize,
    pub h: usize,
    data: &'a [u8],
    pitch: usize,
    uv: usize,
}

impl FrameView<'_> {
    pub fn rgb(&self, x: usize, y: usize) -> Option<(f32, f32, f32)> {
        let yy = *self.data.get(y * self.pitch + x)? as f32;
        let o = self.uv + (y / 2) * self.pitch + (x / 2) * 2;
        let (u, v) = (*self.data.get(o)? as f32 - 128.0, *self.data.get(o + 1)? as f32 - 128.0);
        Some((yy + 1.402 * v, yy - 0.344 * u - 0.714 * v, yy + 1.772 * u))
    }

    /// The whole frame as BGRA (for saving a still).
    pub fn to_bgra(&self) -> Vec<u8> {
        let mut out = vec![255u8; self.w * self.h * 4];
        for y in 0..self.h {
            for x in 0..self.w {
                let (r, g, b) = self.rgb(x, y).unwrap_or_default();
                let o = (y * self.w + x) * 4;
                out[o] = b.clamp(0.0, 255.0) as u8;
                out[o + 1] = g.clamp(0.0, 255.0) as u8;
                out[o + 2] = r.clamp(0.0, 255.0) as u8;
            }
        }
        out
    }
}

#[cfg(windows)]
/// A decoded footage file, read frame by frame in the decoder's own NV12
/// (no colour conversion: only a few pixels per frame are looked at).
pub(crate) struct Reader {
    r: IMFSourceReader,
    pub w: usize,
    pub h: usize,
    /// Bytes per row of the luma plane.
    pitch: usize,
}

#[cfg(windows)]
const STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

#[cfg(windows)]
fn mf_start() -> Result<()> {
    use std::sync::OnceLock;
    static STARTED: OnceLock<bool> = OnceLock::new();
    let ok = *STARTED.get_or_init(|| unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).is_ok()
    });
    if ok { Ok(()) } else { Err(anyhow!("Media Foundation unavailable")) }
}

impl Reader {
    #[cfg(windows)]
    pub fn open(path: &Path) -> Result<Self> {
        mf_start()?;
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 1)?;
            let attrs = attrs.ok_or_else(|| anyhow!("no attributes"))?;
            let r = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &attrs).with_context(|| format!("open {}", path.display()))?;
            r.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            r.SetStreamSelection(STREAM, true)?;
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            r.SetCurrentMediaType(STREAM, None, &t)?;
            let cur = r.GetCurrentMediaType(STREAM)?;
            let size = cur.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let (w, h) = ((size >> 32) as usize, (size & 0xffff_ffff) as usize);
            let pitch = cur.GetUINT32(&MF_MT_DEFAULT_STRIDE).map(|s| (s as i32).unsigned_abs() as usize).unwrap_or(w).max(w);
            Ok(Self { r, w, h, pitch })
        }
    }

    #[cfg(windows)]
    pub fn seek(&self, pos_ms: i64) -> Result<()> {
        unsafe {
            let v = PROPVARIANT::from(pos_ms.max(0) * 10_000);
            self.r.SetCurrentPosition(&GUID::zeroed(), &v)?;
        }
        Ok(())
    }

    /// Next frame: (time in the file in ms, banner shown), or None at the end.
    fn next(&self) -> Result<Option<(i64, bool)>> {
        self.next_with(|f| {
            let frac = banner_fraction_in(&crate::layout::current(), f.w, f.h, |x, y| f.rgb(x, y));
            if std::env::var("FR_ALIGN_DEBUG").is_ok() {
                eprintln!("F {:.2}", frac);
            }
            frac >= 0.85
        })
        .map(|o| o.map(|(t, v)| (t, v.unwrap_or(false))))
    }

    #[cfg(windows)]
    /// Next frame: (time in the file in ms, what `look` made of it; None for
    /// an empty sample), or None at the end of the file.
    pub fn next_with<R>(&self, look: impl FnOnce(&FrameView) -> R) -> Result<Option<(i64, Option<R>)>> {
        unsafe {
            let mut flags = 0u32;
            let mut ts = 0i64;
            let mut sample: Option<IMFSample> = None;
            self.r.ReadSample(STREAM, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))?;
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                return Ok(None);
            }
            let Some(sample) = sample else { return Ok(Some((ts / 10_000, None))) };
            let buf = sample.ConvertToContiguousBuffer()?;
            let mut ptr = std::ptr::null_mut();
            let mut len = 0u32;
            buf.Lock(&mut ptr, None, Some(&mut len))?;
            let data = std::slice::from_raw_parts(ptr, len as usize);
            let pitch = self.pitch;
            // The chroma plane follows the luma plane, whose height may be
            // padded (1080 -> 1088): work it out from the buffer's size.
            let rows = (len as usize * 2 / 3) / pitch;
            let uv = rows.max(self.h) * pitch;
            let view = FrameView { w: self.w, h: self.h, data, pitch, uv };
            let r = look(&view);
            let _ = buf.Unlock();
            Ok(Some((ts / 10_000, Some(r))))
        }
    }
}

/// The platform's decoder: `Reader` with `open`, `seek` and `next_with` (the
/// Windows one is Media Foundation).
#[cfg(target_os = "linux")]
#[path = "linux/align.rs"]
mod platform;
#[cfg(target_os = "linux")]
pub(crate) use platform::Reader;

/// The banner over [from, to] (absolute ms), one entry per decoded frame.
fn banner_series(chunks: &[(ChunkRef, PathBuf)], from: i64, to: i64) -> Vec<(i64, bool)> {
    let mut out = Vec::new();
    for (c, path) in chunks.iter().filter(|(c, _)| c.end_ms >= from && c.start_ms <= to) {
        let reader = match Reader::open(path) {
            Ok(r) => r,
            Err(e) => {
                log::warn!("align: {e:#}");
                continue;
            }
        };
        if reader.seek(from - c.start_ms - 1_000).is_err() {
            continue;
        }
        let mut frames = 0;
        while let Ok(Some((rel, shown))) = reader.next() {
            let abs = c.start_ms + rel;
            frames += 1;
            if abs > to || frames > 5_000 {
                break;
            }
            if abs >= from {
                out.push((abs, shown));
            }
        }
    }
    out.sort_by_key(|f| f.0);
    out
}

/// Where the banner that's up at (or just after) `t` began.
fn banner_start(series: &[(i64, bool)], t: i64) -> Option<i64> {
    let anchor = series.iter().position(|&(ft, shown)| shown && ft >= t - 500 && ft <= t + LOOK_AHEAD_MS)?;
    let mut start = anchor;
    for j in (0..anchor).rev() {
        let (ft, shown) = series[j];
        if shown {
            start = j;
        } else if series[start].0 - ft > GAP_TOLERANCE_MS {
            break;
        }
    }
    // Up from the window's first frame: the banner began before it (the same
    // death screen as an earlier death, read again late), so there is no
    // start to find. Moving to the window's edge would be a made-up time.
    if start == 0 {
        return None;
    }
    Some(series[start].0)
}

/// Align the player's deaths to the footage. Returns how many moved.
/// `chunk_path` maps a chunk's file name to its path on disk.
pub fn align_deaths(s: &mut Session, chunk_path: impl Fn(&str) -> PathBuf, stop: &dyn Fn() -> bool) -> Result<usize> {
    let chunks: Vec<(ChunkRef, PathBuf)> = s.chunks.iter().map(|c| (c.clone(), chunk_path(&c.file))).filter(|(_, p)| p.exists()).collect();
    if chunks.is_empty() {
        return Ok(0);
    }
    let mut moved = 0;
    for m in s.matches.iter_mut() {
        let deaths: Vec<usize> = (0..m.events.len())
            .filter(|&i| {
                let e = &m.events[i];
                e.kind == EventKind::Death && !e.user_locked && !matches!(e.status, EventStatus::Inferred | EventStatus::Removed | EventStatus::Duplicate | EventStatus::Misread)
            })
            .collect();
        for (n, &i) in deaths.iter().enumerate() {
            if stop() {
                anyhow::bail!("stopped: a game started");
            }
            let t = m.events[i].t_ms;
            // Never past the previous death (its banner is a different death).
            let prev = if n > 0 { m.events[deaths[n - 1]].t_ms + 1_000 } else { i64::MIN };
            let from = (t - LOOK_BACK_MS).max(prev).max(m.started_ms - 2_000);
            let series = banner_series(&chunks, from, t + LOOK_AHEAD_MS);
            if let Some(start) = banner_start(&series, t) {
                if start != t && start >= from {
                    log::info!("align: death at {} moved {:+} ms", t, start - t);
                    m.events[i].t_ms = start;
                    moved += 1;
                }
            }
        }
        m.events.sort_by_key(|e| e.t_ms);
    }
    Ok(moved)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(w: usize, h: usize, bottom: [u8; 3]) -> Vec<u8> {
        let mut v = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let o = (y * w + x) * 4;
                let c = if y as f32 > h as f32 * 0.93 { bottom } else { [90, 90, 90] };
                v[o..o + 3].copy_from_slice(&[c[2], c[1], c[0]]);
            }
        }
        v
    }

    #[test]
    fn banner_detected_bright_and_dimmed() {
        let (w, h) = (320, 180);
        for (rgb, want) in [([220, 40, 60], true), ([95, 18, 28], true), ([90, 90, 90], false), ([230, 140, 40], false)] {
            let f = frame(w, h, rgb);
            let px = |x: usize, y: usize| f.get((y * w + x) * 4..(y * w + x) * 4 + 3).map(|p| (p[2] as f32, p[1] as f32, p[0] as f32));
            assert_eq!(has_death_banner(w, h, px), want, "{rgb:?}");
        }
    }

    #[test]
    fn banner_start_walks_back_over_small_gaps_only() {
        let mut s: Vec<(i64, bool)> = (0..100).map(|i| (i * 100, false)).collect();
        for f in s.iter_mut().filter(|f| f.0 >= 2_000 && f.0 < 4_000) {
            f.1 = true; // first death
        }
        for f in s.iter_mut().filter(|f| f.0 >= 6_000) {
            f.1 = f.0 != 7_000; // second death, one flicker
        }
        assert_eq!(banner_start(&s, 9_000), Some(6_000));
        assert_eq!(banner_start(&s, 3_500), Some(2_000));
        assert_eq!(banner_start(&s, 5_000), Some(6_000));
    }

    #[test]
    fn banner_already_up_at_the_window_start_has_no_start() {
        // A countdown that began before the window (the death was read late,
        // seen again 21 s on): its start isn't in view, so nothing moves.
        let s: Vec<(i64, bool)> = (0..100).map(|i| (i * 100, i >= 0)).collect();
        assert_eq!(banner_start(&s, 5_000), None);
        // The same banner starting a moment into the window does have one.
        let s: Vec<(i64, bool)> = (0..100).map(|i| (i * 100, i >= 3)).collect();
        assert_eq!(banner_start(&s, 5_000), Some(300));
    }
}

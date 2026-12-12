//! Frames from a video file (a stream VOD, a clip) for offline analysis:
//! Media Foundation decodes to NV12, and only the frames that will be read
//! are turned into BGRA, at the pace the live reader samples the game.

#[cfg(windows)]
use std::path::Path;

#[cfg(windows)]
use anyhow::{Context, Result, anyhow};
#[cfg(windows)]
use windows::Win32::Media::MediaFoundation::*;
#[cfg(windows)]
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
#[cfg(windows)]
use windows::core::{HSTRING, Interface};

#[cfg(windows)]
use crate::ocr::Image;

#[cfg(windows)]
const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

/// Picks frames at a steady pace from a stream whose frame times are
/// uneven (variable frame rate, dropped frames): the first frame at or after
/// each tick, never two for the same tick.
pub struct Sampler {
    next: i64,
    every: i64,
}

impl Sampler {
    pub fn new(from_ms: i64, every_ms: i64) -> Self {
        Self { next: from_ms, every: every_ms.max(1) }
    }

    pub fn take(&mut self, t_ms: i64) -> bool {
        if t_ms < self.next {
            return false;
        }
        // After a gap (a seek, missing frames), the pace restarts from this
        // frame rather than catching up.
        self.next = if t_ms - self.next >= self.every { t_ms + self.every } else { self.next + self.every };
        true
    }
}

/// NV12 (a Y plane, then interleaved U/V at half size) to BGRA, limited
/// range. `bt709` for HD video, BT.601 otherwise.
pub fn nv12_to_bgra(y: &[u8], uv: &[u8], width: usize, height: usize, pitch: usize, bt709: bool) -> Vec<u8> {
    // Fixed-point (x1024) YCbCr -> RGB coefficients.
    let (rv, gu, gv, bu) = if bt709 { (1836, 218, 546, 2163) } else { (1634, 401, 832, 2066) };
    let mut out = vec![0u8; width * height * 4];
    let clamp = |v: i32| (v >> 10).clamp(0, 255) as u8;
    for row in 0..height {
        let yr = &y[row * pitch..row * pitch + width];
        let uvr = &uv[(row / 2) * pitch..(row / 2) * pitch + (width & !1)];
        let o = &mut out[row * width * 4..(row + 1) * width * 4];
        for x in 0..width {
            let c = 1192 * (yr[x] as i32 - 16) + 512;
            let i = (x & !1).min(uvr.len().saturating_sub(2));
            let (u, v) = (uvr[i] as i32 - 128, uvr[i + 1] as i32 - 128);
            o[x * 4] = clamp(c + bu * u);
            o[x * 4 + 1] = clamp(c - gu * u - gv * v);
            o[x * 4 + 2] = clamp(c + rv * v);
            o[x * 4 + 3] = 255;
        }
    }
    out
}

#[cfg(windows)]
pub struct VideoReader {
    reader: IMFSourceReader,
    width: u32,
    /// Rows in the decoded buffer (often padded to a multiple of 16).
    coded_height: u32,
    /// Rows that are picture.
    height: u32,
    pub duration_ms: Option<i64>,
}

#[cfg(windows)]
impl VideoReader {
    pub fn open(path: &Path) -> Result<Self> {
        crate::health::mf_start()?;
        unsafe {
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 1)?;
            let attrs = attrs.ok_or_else(|| anyhow!("no attributes"))?;
            // Converts to NV12 when the decoder outputs something else.
            attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
            let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &attrs).with_context(|| format!("open {}", path.display()))?;
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            reader.SetStreamSelection(VIDEO, true)?;
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            reader.SetCurrentMediaType(VIDEO, None, &t).context("the video can't be decoded")?;
            let duration_ms = reader
                .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
                .ok()
                .and_then(|v| u64::try_from(&v).ok())
                .map(|hns| (hns / 10_000) as i64);
            let mut r = Self { reader, width: 0, coded_height: 0, height: 0, duration_ms };
            r.read_size()?;
            Ok(r)
        }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn read_size(&mut self) -> Result<()> {
        unsafe {
            let t = self.reader.GetCurrentMediaType(VIDEO)?;
            let fs = t.GetUINT64(&MF_MT_FRAME_SIZE)?;
            self.width = (fs >> 32) as u32;
            self.coded_height = fs as u32;
            self.height = self.coded_height;
            let mut ap = MFVideoArea::default();
            let bytes = std::slice::from_raw_parts_mut(&mut ap as *mut _ as *mut u8, std::mem::size_of::<MFVideoArea>());
            if t.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None).is_ok() && ap.Area.cy > 0 {
                self.height = (ap.Area.cy as u32).min(self.coded_height);
            }
        }
        Ok(())
    }

    pub fn seek(&mut self, ms: i64) -> Result<()> {
        let pos = PROPVARIANT::from(ms * 10_000);
        unsafe { self.reader.SetCurrentPosition(&windows::core::GUID::zeroed(), &pos)? };
        Ok(())
    }

    /// Calls `f` with each sampled frame (time in ms from the start of the
    /// video) until the video ends, `to_ms` passes or `f` returns false.
    pub fn sample(&mut self, from_ms: i64, to_ms: i64, every_ms: i64, f: &mut dyn FnMut(i64, Image) -> Result<bool>) -> Result<()> {
        if from_ms > 0 {
            self.seek(from_ms)?;
        }
        let mut pace = Sampler::new(from_ms, every_ms);
        loop {
            let mut flags = 0u32;
            let mut ts = 0i64;
            let mut sample: Option<IMFSample> = None;
            unsafe { self.reader.ReadSample(VIDEO, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))? };
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                return Ok(());
            }
            if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
                self.read_size()?;
            }
            let Some(s) = sample else { continue };
            let t = ts / 10_000;
            if t > to_ms {
                return Ok(());
            }
            if !pace.take(t) {
                continue;
            }
            let img = self.to_image(&s)?;
            if !f(t, img)? {
                return Ok(());
            }
        }
    }

    fn to_image(&self, s: &IMFSample) -> Result<Image> {
        let (w, h, ch) = (self.width as usize, self.height as usize, self.coded_height as usize);
        let bt709 = h >= 720;
        unsafe {
            let buf = s.GetBufferByIndex(0)?;
            if let Ok(b2) = buf.cast::<IMF2DBuffer>() {
                let mut p = std::ptr::null_mut();
                let mut pitch = 0i32;
                b2.Lock2D(&mut p, &mut pitch)?;
                let pitch = pitch.unsigned_abs() as usize;
                let y = std::slice::from_raw_parts(p, pitch * ch);
                let uv = std::slice::from_raw_parts(p.add(pitch * ch), pitch * ch.div_ceil(2));
                let bgra = nv12_to_bgra(y, uv, w, h, pitch, bt709);
                b2.Unlock2D()?;
                return Ok(Image { width: w as u32, height: h as u32, bgra });
            }
            let mut p = std::ptr::null_mut();
            let mut len = 0u32;
            buf.Lock(&mut p, None, Some(&mut len))?;
            let all = std::slice::from_raw_parts(p, len as usize);
            let pitch = w;
            let need = pitch * ch + pitch * ch.div_ceil(2);
            let res = if all.len() >= need {
                Ok(nv12_to_bgra(&all[..pitch * ch], &all[pitch * ch..need], w, h, pitch, bt709))
            } else {
                Err(anyhow!("short video frame ({} of {need} bytes)", all.len()))
            };
            buf.Unlock()?;
            Ok(Image { width: w as u32, height: h as u32, bgra: res? })
        }
    }
}

/// The platform's decoder: `VideoReader` (the Windows one is Media Foundation).
#[cfg(target_os = "linux")]
#[path = "linux/video.rs"]
mod platform;
#[cfg(target_os = "linux")]
pub use platform::VideoReader;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_at_a_steady_pace() {
        let mut s = Sampler::new(0, 340);
        // 60 fps frames: one per 340 ms tick.
        let taken: Vec<i64> = (0..120).map(|i| i * 1000 / 60).filter(|&t| s.take(t)).collect();
        assert_eq!(taken, vec![0, 350, 683, 1033, 1366, 1700]);
        // A gap: the next frame is taken, then the pace resumes from there.
        assert!(s.take(5000));
        assert!(!s.take(5100));
        assert!(s.take(5100 + 340));
        // From a seek point.
        let mut s = Sampler::new(60_000, 340);
        assert!(!s.take(59_990));
        assert!(s.take(60_004));
    }

    #[test]
    fn converts_nv12_colours() {
        // 2x2 frames of one colour each, pitch wider than the picture.
        let px = |yv: u8, u: u8, v: u8, bt709: bool| {
            let y = [yv, yv, 0, 0, yv, yv, 0, 0];
            let uv = [u, v, 0, 0];
            nv12_to_bgra(&y, &uv, 2, 2, 4, bt709)[..4].to_vec()
        };
        assert_eq!(px(16, 128, 128, true), vec![0, 0, 0, 255]);
        assert_eq!(px(235, 128, 128, true), vec![255, 255, 255, 255]);
        // BT.709 pure red is Y 63, Cb 102, Cr 240.
        let red = px(63, 102, 240, true);
        assert!(red[2] > 245 && red[1] < 10 && red[0] < 10, "{red:?}");
        // BT.601 pure red is Y 81, Cb 90, Cr 240.
        let red = px(81, 90, 240, false);
        assert!(red[2] > 245 && red[1] < 10 && red[0] < 10, "{red:?}");
    }
}

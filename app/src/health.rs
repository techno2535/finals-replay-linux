//! Footage health check over finished chunks.
//!
//! Reads every sample's timestamp straight from the MP4 through an
//! `IMFSourceReader` on the compressed streams (no decoding, so a two-minute
//! chunk takes a fraction of a second) and reports dropped / duplicate /
//! out-of-order frames, timestamp gaps, the keyframe interval and how far the
//! audio track ends from the video track.
//!
//! Note: the Standard engine papers over a dropped capture frame by sending
//! the previous frame again at the new timestamp, so those repeats are only
//! visible in the capture stats (`duplicated`), not here.

use std::path::{Path, PathBuf};

#[cfg(windows)]
use anyhow::{Context, anyhow};
use anyhow::Result;
use serde::Serialize;
#[cfg(windows)]
use windows::Win32::Media::MediaFoundation::*;
#[cfg(windows)]
use windows::core::HSTRING;

#[derive(Debug, Clone, Serialize, Default)]
pub struct ChunkHealth {
    pub file: String,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub video_frames: usize,
    pub video_s: f64,
    pub audio_s: Option<f64>,
    /// Audio end minus video end, in ms (positive: audio runs longer).
    pub av_drift_ms: Option<f64>,
    /// Samples whose time is below an earlier sample's (decode order). Non-zero
    /// means B-frames (reordering) or a broken writer.
    pub out_of_order: usize,
    /// Samples sharing a timestamp with another.
    pub duplicates: usize,
    /// Gaps between consecutive frames longer than 1.5 frame intervals.
    pub gaps: usize,
    pub max_gap_ms: f64,
    /// Frames missing according to the gaps (sum of gap/interval - 1).
    pub dropped_est: usize,
    pub keyframes: usize,
    pub keyframe_interval_avg_s: f64,
    pub keyframe_interval_max_s: f64,
    /// Video frames vs. duration x fps (1.0 = every slot filled).
    pub fill: f64,
    pub error: Option<String>,
}

impl ChunkHealth {
    pub fn ok(&self) -> bool {
        self.error.is_none() && self.out_of_order == 0 && self.duplicates == 0 && self.gaps == 0 && self.av_drift_ms.is_none_or(|d| d.abs() < 250.0)
    }
}

#[cfg(windows)]
pub(crate) fn mf_start() -> Result<()> {
    use std::sync::OnceLock;
    static STARTED: OnceLock<bool> = OnceLock::new();
    let ok = *STARTED.get_or_init(|| unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).is_ok()
    });
    if ok { Ok(()) } else { Err(anyhow!("Media Foundation unavailable")) }
}

#[cfg(windows)]
const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
#[cfg(windows)]
const AUDIO: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;

#[cfg_attr(not(windows), allow(dead_code))]
struct Sample {
    ts: i64,
    dur: i64,
    key: bool,
}

#[cfg(windows)]
/// Every sample of one stream: (time, duration, keyframe), in file order.
unsafe fn read_stream(r: &IMFSourceReader, stream: u32) -> Result<Vec<Sample>> {
    let mut out = Vec::new();
    unsafe {
        loop {
            let mut flags = 0u32;
            let mut ts = 0i64;
            let mut sample: Option<IMFSample> = None;
            r.ReadSample(stream, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))?;
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
            let Some(s) = sample else { continue };
            let dur = s.GetSampleDuration().unwrap_or(0);
            let key = s.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            out.push(Sample { ts, dur, key });
        }
    }
    Ok(out)
}

pub fn check_file(path: &Path) -> ChunkHealth {
    let mut h = ChunkHealth { file: path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default(), ..Default::default() };
    if let Err(e) = check_into(path, &mut h) {
        h.error = Some(format!("{e:#}"));
    }
    h
}

#[cfg(windows)]
fn check_into(path: &Path, h: &mut ChunkHealth) -> Result<()> {
    mf_start()?;
    unsafe {
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.ok_or_else(|| anyhow!("no attributes"))?;
        let r = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &attrs).with_context(|| format!("open {}", path.display()))?;
        r.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        r.SetStreamSelection(VIDEO, true)?;
        let vt = r.GetNativeMediaType(VIDEO, 0)?;
        let size = vt.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
        h.width = (size >> 32) as u32;
        h.height = (size & 0xffff_ffff) as u32;
        let fr = vt.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(30 << 32 | 1);
        h.fps = (fr >> 32) as f32 / ((fr & 0xffff_ffff) as f32).max(1.0);
        let video = read_stream(&r, VIDEO)?;
        let has_audio = r.SetStreamSelection(AUDIO, true).is_ok();
        let audio = if has_audio {
            r.SetStreamSelection(VIDEO, false)?;
            let v = windows::Win32::System::Com::StructuredStorage::PROPVARIANT::from(0i64);
            r.SetCurrentPosition(&windows::core::GUID::zeroed(), &v)?;
            read_stream(&r, AUDIO).ok()
        } else {
            None
        };
        analyse(h, &video, audio.as_deref());
    }
    Ok(())
}

/// The platform's container reader: `check_into` fills in `h` from the file
/// (the Windows one reads the MP4's samples through Media Foundation).
#[cfg(target_os = "linux")]
#[path = "linux/health.rs"]
mod platform;
#[cfg(target_os = "linux")]
use platform::check_into;

#[cfg_attr(not(windows), allow(dead_code))]
fn analyse(h: &mut ChunkHealth, video: &[Sample], audio: Option<&[Sample]>) {
    let interval = 10_000_000.0 / h.fps.max(1.0) as f64;
    h.video_frames = video.len();
    let mut max_seen = i64::MIN;
    for s in video {
        if s.ts < max_seen {
            h.out_of_order += 1;
        }
        max_seen = max_seen.max(s.ts);
    }
    let mut ts: Vec<i64> = video.iter().map(|s| s.ts).collect();
    ts.sort_unstable();
    for w in ts.windows(2) {
        let d = (w[1] - w[0]) as f64;
        if d <= 0.0 {
            h.duplicates += 1;
        } else if d > interval * 1.5 {
            h.gaps += 1;
            h.dropped_est += ((d / interval).round() as usize).saturating_sub(1);
        }
        h.max_gap_ms = h.max_gap_ms.max(d / 10_000.0);
    }
    let v_start = ts.first().copied().unwrap_or(0);
    let v_end = video.iter().map(|s| s.ts + s.dur.max(interval as i64)).max().unwrap_or(0);
    h.video_s = (v_end - v_start) as f64 / 1e7;
    h.fill = if h.video_s > 0.0 { h.video_frames as f64 / (h.video_s * h.fps as f64) } else { 0.0 };
    let keys: Vec<i64> = {
        let mut k: Vec<i64> = video.iter().filter(|s| s.key).map(|s| s.ts).collect();
        k.sort_unstable();
        k
    };
    h.keyframes = keys.len();
    if keys.len() >= 2 {
        let gaps: Vec<f64> = keys.windows(2).map(|w| (w[1] - w[0]) as f64 / 1e7).collect();
        h.keyframe_interval_avg_s = gaps.iter().sum::<f64>() / gaps.len() as f64;
        h.keyframe_interval_max_s = gaps.iter().cloned().fold(0.0, f64::max);
    } else {
        h.keyframe_interval_max_s = h.video_s;
        h.keyframe_interval_avg_s = h.video_s;
    }
    if let Some(a) = audio.filter(|a| !a.is_empty()) {
        let a_start = a.iter().map(|s| s.ts).min().unwrap_or(0);
        let a_end = a.iter().map(|s| s.ts + s.dur).max().unwrap_or(0);
        h.audio_s = Some((a_end - a_start) as f64 / 1e7);
        h.av_drift_ms = Some((a_end - v_end) as f64 / 10_000.0);
    }
}

/// A single file, or every .mp4 in a directory (sorted by name = time).
pub fn check_path(p: &Path) -> Result<Vec<ChunkHealth>> {
    let files: Vec<PathBuf> = if p.is_dir() {
        let mut v: Vec<PathBuf> = std::fs::read_dir(p)?.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("mp4"))).collect();
        v.sort();
        v
    } else {
        vec![p.to_path_buf()]
    };
    Ok(files.iter().map(|f| check_file(f)).collect())
}

pub fn format_table(r: &[ChunkHealth]) -> String {
    let mut s = String::from("file                              size       fps  frames   video_s  fill   ooo  dup  gaps  max_gap_ms  drop~  key_avg_s key_max_s  av_drift_ms  ok\n");
    for h in r {
        if let Some(e) = &h.error {
            s += &format!("{:<33} ERROR {e}\n", h.file);
            continue;
        }
        s += &format!(
            "{:<33} {:>4}x{:<5} {:>4.0} {:>7} {:>9.2} {:>5.3} {:>5} {:>4} {:>5} {:>11.1} {:>6} {:>10.2} {:>9.2} {:>12} {}\n",
            h.file, h.width, h.height, h.fps, h.video_frames, h.video_s, h.fill, h.out_of_order, h.duplicates, h.gaps, h.max_gap_ms, h.dropped_est,
            h.keyframe_interval_avg_s, h.keyframe_interval_max_s, h.av_drift_ms.map(|d| format!("{d:.0}")).unwrap_or("-".into()), if h.ok() { "yes" } else { "NO" }
        );
    }
    let good: Vec<&ChunkHealth> = r.iter().filter(|h| h.error.is_none()).collect();
    if !good.is_empty() {
        let n = good.len() as f64;
        let frames: usize = good.iter().map(|h| h.video_frames).sum();
        let gaps: usize = good.iter().map(|h| h.gaps).sum();
        let drop: usize = good.iter().map(|h| h.dropped_est).sum();
        let ooo: usize = good.iter().map(|h| h.out_of_order).sum();
        let dup: usize = good.iter().map(|h| h.duplicates).sum();
        let drift: Vec<f64> = good.iter().filter_map(|h| h.av_drift_ms).collect();
        let max_drift = drift.iter().cloned().fold(0.0f64, |a, b| a.max(b.abs()));
        let fill = good.iter().map(|h| h.fill).sum::<f64>() / n;
        s += &format!(
            "\nTOTAL {} chunks ({} errors): {frames} frames, fill {fill:.4}, {gaps} gaps (~{drop} frames missing, {:.3}%), {ooo} out-of-order, {dup} duplicate ts, max |A/V drift| {max_drift:.0} ms, {} chunks flagged\n",
            good.len(),
            r.len() - good.len(),
            drop as f64 / (frames + drop).max(1) as f64 * 100.0,
            good.iter().filter(|h| !h.ok()).count()
        );
    }
    s
}

// ---------------------------------------------------------------- picture check
// Some GPU encoders produce files whose frames never decode, or decode as
// solid green (empty NV12). The timing checks above can't see that, so a
// finished chunk can also be decoded in software and looked at.

/// Share of a BGRA frame's pixels that are the green of an empty NV12 frame
/// (no blue or red, mid green), sampled on a grid.
pub fn green_share(bgra: &[u8], width: usize, height: usize) -> f32 {
    let (mut green, mut n) = (0u32, 0u32);
    for y in (0..height).step_by(8) {
        for x in (0..width).step_by(8) {
            let i = (y * width + x) * 4;
            let Some(p) = bgra.get(i..i + 3) else { continue };
            n += 1;
            if p[0] < 24 && p[2] < 24 && (90..=180).contains(&p[1]) {
                green += 1;
            }
        }
    }
    if n == 0 { 0.0 } else { green as f32 / n as f32 }
}

/// Judges decoded sample frames (BGRA with their size): Err says what's
/// wrong. Black frames are fine (loading screens, fades); no frames, or
/// every frame solid green, are not.
pub fn picture_verdict(frames: &[(Vec<u8>, usize, usize)]) -> Result<(), String> {
    if frames.is_empty() {
        return Err("no frame could be decoded".into());
    }
    if frames.iter().all(|(f, w, h)| green_share(f, *w, *h) > 0.8) {
        return Err("the picture is solid green".into());
    }
    Ok(())
}

/// Decodes a few frames spread through `path` and checks them.
pub fn check_picture(path: &Path) -> Result<(), String> {
    crate::platform::init_thread_com();
    let mut r = crate::video::VideoReader::open(path).map_err(|e| format!("the file doesn't open for playback ({e:#})"))?;
    let (w, h) = r.size();
    let points: Vec<i64> = match r.duration_ms {
        Some(d) if d > 3_000 => vec![d / 10, d / 2, d * 9 / 10],
        _ => vec![0],
    };
    let mut frames = Vec::new();
    for at in points {
        let mut got = None;
        r.sample(at, at + 3_000, i64::MAX / 4, &mut |_, img| {
            got = Some(img.bgra);
            Ok(false)
        })
        .map_err(|e| format!("frames don't decode ({e:#})"))?;
        if let Some(f) = got {
            frames.push((f, w as usize, h as usize));
        }
    }
    picture_verdict(&frames)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(ts: &[i64]) -> Vec<Sample> {
        ts.iter().enumerate().map(|(i, &t)| Sample { ts: t, dur: 333_333, key: i % 60 == 0 }).collect()
    }

    #[test]
    fn detects_gaps_dups_and_reordering() {
        let mut h = ChunkHealth { fps: 30.0, ..Default::default() };
        let f = 333_333i64;
        // 0,1,2, (3 missing), 4, 4 (dup), 6, 5 (out of order)
        analyse(&mut h, &v(&[0, f, 2 * f, 4 * f, 4 * f, 6 * f, 5 * f]), None);
        assert_eq!(h.duplicates, 1);
        assert_eq!(h.out_of_order, 1);
        assert_eq!(h.gaps, 1);
        assert_eq!(h.dropped_est, 1);
    }

    #[test]
    fn clean_stream_is_ok() {
        let mut h = ChunkHealth { fps: 30.0, ..Default::default() };
        let ts: Vec<i64> = (0..300).map(|i| i * 333_333).collect();
        let a = vec![Sample { ts: 0, dur: 100_000_000, key: true }];
        analyse(&mut h, &v(&ts), Some(&a));
        assert!(h.ok(), "{h:?}");
        assert_eq!(h.keyframes, 5);
        assert!((h.keyframe_interval_avg_s - 2.0).abs() < 0.01);
    }

    fn frame(w: usize, h: usize, px: [u8; 4]) -> (Vec<u8>, usize, usize) {
        (px.iter().copied().cycle().take(w * h * 4).collect(), w, h)
    }

    /// Solid green (empty NV12) or nothing decoded fails; black screens and
    /// real pictures pass, and one good frame is enough.
    #[test]
    fn spots_unplayable_pictures() {
        let green = frame(64, 64, [0, 135, 0, 255]);
        let black = frame(64, 64, [0, 0, 0, 255]);
        let game = frame(64, 64, [60, 90, 140, 255]);
        assert!(picture_verdict(&[]).is_err());
        assert!(picture_verdict(&[green.clone(), green.clone()]).is_err());
        assert!(picture_verdict(&[black.clone(), black]).is_ok());
        assert!(picture_verdict(&[green.clone(), game.clone()]).is_ok());
        assert!(picture_verdict(&[game]).is_ok());
        // Green grass in a real frame isn't empty NV12: it has red and blue.
        assert!(picture_verdict(&[frame(64, 64, [40, 150, 60, 255])]).is_ok());
    }

    #[cfg(windows)]
    /// Writes a short H.264 MP4 whose every frame is one NV12 value.
    fn write_nv12_mp4(path: &Path, y: u8, uv: u8) {
        let (w, h, fps) = (320u32, 240u32, 30u32);
        mf_start().unwrap();
        unsafe {
            let wr = MFCreateSinkWriterFromURL(&HSTRING::from(path.as_os_str()), None, None).unwrap();
            let t = |sub: &windows::core::GUID| {
                let t = MFCreateMediaType().unwrap();
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).unwrap();
                t.SetGUID(&MF_MT_SUBTYPE, sub).unwrap();
                t.SetUINT64(&MF_MT_FRAME_SIZE, (w as u64) << 32 | h as u64).unwrap();
                t.SetUINT64(&MF_MT_FRAME_RATE, (fps as u64) << 32 | 1).unwrap();
                t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1 << 32 | 1).unwrap();
                t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).unwrap();
                t
            };
            let out = t(&MFVideoFormat_H264);
            out.SetUINT32(&MF_MT_AVG_BITRATE, 1_000_000).unwrap();
            let s = wr.AddStream(&out).unwrap();
            wr.SetInputMediaType(s, &t(&MFVideoFormat_NV12), None).unwrap();
            wr.BeginWriting().unwrap();
            let size = (w * h * 3 / 2) as usize;
            for i in 0..(fps * 5) as i64 {
                let buf = MFCreateMemoryBuffer(size as u32).unwrap();
                let mut p = std::ptr::null_mut();
                buf.Lock(&mut p, None, None).unwrap();
                std::ptr::write_bytes(p, y, (w * h) as usize);
                std::ptr::write_bytes(p.add((w * h) as usize), uv, size - (w * h) as usize);
                buf.Unlock().unwrap();
                buf.SetCurrentLength(size as u32).unwrap();
                let smp = MFCreateSample().unwrap();
                smp.AddBuffer(&buf).unwrap();
                smp.SetSampleTime(i * 10_000_000 / fps as i64).unwrap();
                smp.SetSampleDuration(10_000_000 / fps as i64).unwrap();
                wr.WriteSample(s, &smp).unwrap();
            }
            wr.Finalize().unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    /// The same file as Windows' writer makes: 5 s at 30 fps, every frame one
    /// NV12 value, written by GStreamer's x264/VA encoder and `mp4mux`.
    fn write_nv12_mp4(path: &Path, y: u8, uv: u8) {
        use crate::testmedia::{self, Spec};
        testmedia::write(path, &Spec { audio: false, fill: Box::new(move |_| (y, uv)), ..Spec::default() }).unwrap();
    }

    #[cfg(any(windows, target_os = "linux"))]
    /// End to end through a real file: an all-zero NV12 encode (what a
    /// broken GPU path produces) is caught; an ordinary grey one passes.
    #[test]
    fn checks_real_files() {
        #[cfg(target_os = "linux")]
        if !crate::testmedia::available() {
            eprintln!("skipped: no H.264 encoder");
            return;
        }
        let dir = std::env::temp_dir().join(format!("fr-picture-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (green, grey) = (dir.join("green.mp4"), dir.join("grey.mp4"));
        write_nv12_mp4(&green, 0, 0);
        write_nv12_mp4(&grey, 128, 128);
        assert_eq!(check_picture(&green), Err("the picture is solid green".to_string()));
        assert_eq!(check_picture(&grey), Ok(()));
        // A file Windows wrote correctly: headers in avcC, frames length-prefixed.
        let info = crate::mp4info::inspect(&grey);
        assert!(info.error.is_none(), "{info:?}");
        assert_eq!((info.codec.as_deref(), info.width, info.height), (Some("avc1"), 320, 240));
        assert!(info.sps >= 1 && info.pps >= 1, "{info:?}");
        assert_eq!(info.samples, 150);
        assert!(info.first_nals.contains(&5) && !info.first_annexb, "{info:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! Linux side of `video`: frames from a video file through GStreamer (see
//! `footage` for the pipeline). Like upstream, the decoder works in NV12 and
//! only the frames that are taken are converted to BGRA.

use std::path::Path;

use anyhow::Result;

use super::{Sampler, nv12_to_bgra};
use crate::footage::Decoder;
use crate::ocr::Image;

pub struct VideoReader {
    dec: Decoder,
    pub duration_ms: Option<i64>,
}

impl VideoReader {
    pub fn open(path: &Path) -> Result<Self> {
        let dec = Decoder::open(path)?;
        // From the container's own index: GStreamer can't tell the length of a
        // fragmented file (its moov has no duration).
        let duration_ms = crate::mp4index::read(path).ok().and_then(|i| i.duration_ms());
        Ok(Self { dec, duration_ms })
    }

    /// The picture's size in pixels (width, height).
    pub fn size(&self) -> (u32, u32) {
        (self.dec.width, self.dec.height)
    }

    /// The next frame to be read is the first one at or after `ms`.
    pub fn seek(&mut self, ms: i64) -> Result<()> {
        self.dec.seek(ms)
    }

    /// Calls `f` with each sampled frame (time in ms from the start of the
    /// video) until the video ends, `to_ms` passes or `f` returns false.
    pub fn sample(&mut self, from_ms: i64, to_ms: i64, every_ms: i64, f: &mut dyn FnMut(i64, Image) -> Result<bool>) -> Result<()> {
        if from_ms > 0 {
            self.seek(from_ms)?;
        }
        let mut pace = Sampler::new(from_ms, every_ms);
        while let Some(s) = self.dec.next()? {
            let Some(t) = Decoder::ms(&s) else { continue };
            if t > to_ms {
                return Ok(());
            }
            if !pace.take(t) {
                continue;
            }
            let img = Decoder::with_nv12(&s, |p| Image {
                width: p.width as u32,
                height: p.height as u32,
                bgra: nv12_to_bgra(p.y, p.uv, p.width, p.height, p.stride, p.height >= 720),
            })?;
            if !f(t, img)? {
                return Ok(());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testmedia::{self, Spec};

    /// Frame `i`'s luma in the test footage, and the grey it decodes to.
    fn grey(i: i64) -> f32 {
        1.164 * (((20 + (i * 3) % 200) as f32) - 16.0)
    }

    fn footage(name: &str, fragmented: bool) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
        if !testmedia::available() {
            eprintln!("skipped: no H.264/AAC encoder");
            return None;
        }
        let d = testmedia::dir(name);
        let p = d.join("a.mp4");
        testmedia::write(&p, &Spec { fragment_ms: fragmented.then_some(1000), ..Spec::default() }).unwrap();
        Some((d, p))
    }

    fn reads_sampled_frames_and_seeks_exactly(fragmented: bool) {
        let Some((d, p)) = footage(if fragmented { "vr-frag" } else { "vr-plain" }, fragmented) else { return };
        let mut r = VideoReader::open(&p).unwrap();
        assert_eq!(r.size(), (320, 240));
        let ms = r.duration_ms.unwrap();
        assert!((4990..=5060).contains(&ms), "{ms}");

        // One frame per 340 ms from the start, in order, with the right picture.
        let mut got = Vec::new();
        r.sample(0, i64::MAX, 340, &mut |t, img| {
            assert_eq!((img.width, img.height, img.bgra.len()), (320, 240, 320 * 240 * 4));
            got.push((t, img.bgra[(120 * 320 + 160) * 4 + 1]));
            Ok(true)
        })
        .unwrap();
        assert_eq!(got[0].0, 0);
        assert!(got.len() >= 14 && got.len() <= 15, "{}", got.len());
        for w in got.windows(2) {
            assert!((320..400).contains(&(w[1].0 - w[0].0)), "{got:?}");
        }
        for (t, g) in &got {
            let want = grey((*t as f32 * 0.03).round() as i64);
            assert!((*g as f32 - want).abs() < 14.0, "at {t} ms: grey {g}, wanted {want}");
        }

        // Seeking lands on the first frame at or after the target, every time,
        // forwards and back.
        for target in [2000i64, 333, 4100, 1000, 2017, 0] {
            let mut first = None;
            r.sample(target.max(1), target + 400, 1, &mut |t, _| {
                first = Some(t);
                Ok(false)
            })
            .unwrap();
            let t = first.unwrap();
            assert!(t >= target.max(1) && t - target.max(1) <= 34, "seek to {target}: landed on {t}");
        }
        // `seek` alone: the next frame read is at or after it.
        r.seek(2500).unwrap();
        let mut t = 0;
        r.sample(0, i64::MAX, 1, &mut |ft, _| {
            t = ft;
            Ok(false)
        })
        .unwrap();
        assert!((2500..=2534).contains(&t), "{t}");
        // `to_ms` ends the sampling.
        let mut n = 0;
        r.sample(1000, 2000, 1, &mut |_, _| {
            n += 1;
            Ok(true)
        })
        .unwrap();
        assert!((29..=31).contains(&n), "{n}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn reads_and_seeks_a_plain_file() {
        reads_sampled_frames_and_seeks_exactly(false);
    }

    #[test]
    fn reads_and_seeks_a_fragmented_file() {
        reads_sampled_frames_and_seeks_exactly(true);
    }

    #[test]
    fn software_and_gpu_decoders_agree() {
        let Some((d, p)) = footage("vr-both", true) else { return };
        crate::gst::init().unwrap();
        let times = |hw| -> Option<Vec<(i64, u8)>> {
            let dec = Decoder::start(&p, hw).ok()?;
            let mut v = Vec::new();
            while let Some(s) = dec.next().unwrap() {
                let g = Decoder::with_nv12(&s, |n| n.y[120 * n.stride + 160]).unwrap();
                v.push((Decoder::ms(&s).unwrap(), g));
            }
            Some(v)
        };
        let sw = times(false).unwrap();
        assert_eq!(sw.len(), 150);
        if let Some(hw) = times(true) {
            assert_eq!(hw.iter().map(|f| f.0).collect::<Vec<_>>(), sw.iter().map(|f| f.0).collect::<Vec<_>>());
            for (a, b) in hw.iter().zip(&sw) {
                assert!((a.1 as i32 - b.1 as i32).abs() < 10, "{a:?} {b:?}");
            }
        } else {
            eprintln!("no working VA-API decoder here");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_file_that_isnt_video_is_an_error_not_a_hang() {
        let d = testmedia::dir("vr-bad");
        std::fs::write(d.join("x.mp4"), b"not an mp4 at all, just text").unwrap();
        assert!(VideoReader::open(&d.join("x.mp4")).is_err());
        assert!(VideoReader::open(&d.join("missing.mp4")).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
